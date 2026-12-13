//! Four pipe workers share one service. On a native I/O failure they stop
//! serving and preserve the first failure for health inspection.

use super::{body_len, decode_request, identity::{verify_client, hold_window_action_client}};
use super::io::{CHUNK, IoError, Transfer, transfer};
use super::session_events::{ReviewBinding, SessionError, SessionHealth, SessionListener, SessionWatch};
use crate::{
    broker_link::OwnerEvidence,
    broker_service::BrokerService,
    windows_broker_identity::{local_owner_evidence, query_session},
    windows_broker_pipe::{last_error, owned},
};
use std::{
    mem::size_of,
    os::windows::io::{AsRawHandle, OwnedHandle},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr::null_mut,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_NOT_CONNECTED, LocalFree},
    Security::{
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX},
    System::Pipes::{CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT},
};

const READ_REQUEST: Duration = Duration::from_secs(5);
const WRITE_REPLY: Duration = Duration::from_secs(30);
const WAIT_FOR_CLIENT_CLOSE: Duration = Duration::from_secs(2);
const PIPE_INSTANCES: u32 = 4;

/// Fixed operation codes and numeric Win32 errors carry no endpoint or payload data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerError {
    OwnerRefused,
    SessionListener(SessionError),
    ServiceUnavailable,
    ServiceShutdownUnconfirmed,
    SecurityDescriptor(u32),
    SecurityDescriptorMissing,
    CreatePipe(u32),
    SpawnWorker(Option<i32>),
    WorkerPanicked,
    PipeIo(u32),
    CancellationPending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerHealth {
    Running,
    Stopped,
    /// The failure code retains the native error where one was returned.
    Failed(ServerError),
}

impl ServerHealth {
    #[cfg(test)]
    fn worker_exit(result: Result<(), ServerError>) -> Self {
        match result {
            Ok(()) => Self::Stopped,
            Err(error) => Self::Failed(error),
        }
    }

    fn with_listener(self, listener: SessionHealth) -> Self {
        match (self, listener) {
            (Self::Failed(_), _) => self,
            (_, SessionHealth::Failed(error)) => Self::Failed(ServerError::SessionListener(error)),
            _ => self,
        }
    }
}

#[must_use]
pub struct BrokerServer {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<Result<(), ServerError>>>,
    worker_health: Arc<Mutex<ServerHealth>>,
    listener: SessionListener,
    service: Arc<BrokerService>,
}

impl BrokerServer {
    /// Pin the local Owner, start its listener and reserve the pipe name.
    pub fn start(service: impl FnOnce(SessionWatch) -> Result<BrokerService, ServerError>) -> Result<Self, ServerError> {
        let owner = local_owner_evidence().map_err(|_| ServerError::OwnerRefused)?;
        if !owner.eligible() {
            return Err(ServerError::OwnerRefused);
        }
        let name = owner.pipe_name();
        Self::start_workers(&name, owner, READ_REQUEST, service, #[cfg(test)] None)
    }

    /// Reserve an explicit local Broker pipe with the Owner pinned at startup.
    pub fn start_named(
        owner: OwnerEvidence, name: &str,
        service: impl FnOnce(SessionWatch) -> Result<BrokerService, ServerError>,
    ) -> Result<Self, ServerError> {
        if !owner.eligible() || local_owner_evidence().ok().as_ref() != Some(&owner) {
            return Err(ServerError::OwnerRefused);
        }
        if name != owner.pipe_name() && !valid_pipe_name(name) {
            return Err(ServerError::CreatePipe(windows_sys::Win32::Foundation::ERROR_INVALID_NAME));
        }
        Self::start_workers(name, owner, READ_REQUEST, service, #[cfg(test)] None)
    }

    fn start_workers(
        name: &str, owner: OwnerEvidence, read_request: Duration,
        build: impl FnOnce(SessionWatch) -> Result<BrokerService, ServerError>,
        #[cfg(test)] counters: Option<Arc<kernel_tests::Counters>>,
    ) -> Result<Self, ServerError> {
        if !owner.eligible() {
            return Err(ServerError::OwnerRefused);
        }
        let listener = SessionListener::start(owner.session).map_err(ServerError::SessionListener)?;
        let pipes: Vec<_> = (0..PIPE_INSTANCES).map(|index| create_pipe(name, &owner, index == 0)).collect::<Result<_, _>>()?;
        let service = Arc::new(build(listener.watch().clone())?);
        let mut server = Self {
            stop: Arc::new(AtomicBool::new(false)), workers: Vec::with_capacity(pipes.len()),
            worker_health: Arc::new(Mutex::new(ServerHealth::Running)), listener, service,
        };
        for pipe in pipes {
            let pipe = Arc::new(pipe);
            let stop = Arc::clone(&server.stop);
            let health = Arc::clone(&server.worker_health);
            let service = Arc::clone(&server.service);
            let watch = server.listener.watch().clone();
            let owner = owner.clone();
            #[cfg(test)]
            let counters = counters.clone();
            let worker = thread::Builder::new().name("sora-broker-pipe".into()).spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    serve(&pipe, &owner, &stop, &watch, read_request, &service, #[cfg(test)] counters.as_deref())
                })).unwrap_or(Err(ServerError::WorkerPanicked));
                if let Err(error) = result {
                    let mut health = health.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if !matches!(*health, ServerHealth::Failed(_)) {
                        *health = ServerHealth::Failed(error);
                    }
                    drop(health);
                    stop.store(true, Ordering::Release);
                    service.retire_reviews();
                }
                result
            }).map_err(|error| ServerError::SpawnWorker(error.raw_os_error()))?;
            server.workers.push(worker);
        }
        Ok(server)
    }

    pub fn health(&self) -> ServerHealth {
        self.pipe_health().with_listener(self.listener.watch().health())
    }

    pub fn session_watch(&self) -> SessionWatch {
        self.listener.watch().clone()
    }

    fn pipe_health(&self) -> ServerHealth {
        self.worker_health.lock().map(|health| *health).unwrap_or(ServerHealth::Failed(ServerError::WorkerPanicked))
    }

    /// Stop the pipe worker, then the listener. Retain health for inspection.
    pub fn shutdown(&mut self) -> Result<(), ServerError> {
        self.drain()
    }

    fn drain(&mut self) -> Result<(), ServerError> {
        self.stop.store(true, Ordering::Release);
        let jobs = self.service.shutdown().map_err(|_| ServerError::ServiceShutdownUnconfirmed);
        let panicked = self.workers.drain(..).fold(false, |panicked, worker| worker.join().is_err() || panicked);
        let pipe = {
            let mut health = self.worker_health.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if panicked && !matches!(*health, ServerHealth::Failed(_)) {
                *health = ServerHealth::Failed(ServerError::WorkerPanicked);
            }
            match *health {
                ServerHealth::Failed(error) => Err(error),
                _ => { *health = ServerHealth::Stopped; Ok(()) }
            }
        };
        let listener = self.listener.shutdown().map_err(ServerError::SessionListener);
        pipe.and(listener).and(jobs)
    }
}

/// Python `valid_broker_pipe_name` at `8cfe8d40` (`owner_broker_pipe.py:117`):
/// the fixed prefix, then `[A-Za-z0-9-]{1,96}` (ASCII) and nothing else.
pub(crate) fn valid_pipe_name(name: &str) -> bool {
    name.strip_prefix(r"\\.\pipe\SoraCommanderNext-").is_some_and(|tail| {
        (1..=96).contains(&tail.len()) && tail.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

impl Drop for BrokerServer {
    fn drop(&mut self) {
        let _ = self.drain();
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the Windows security API allocated this descriptor for LocalFree.
        unsafe { LocalFree(self.0); }
    }
}

fn create_pipe(name: &str, owner: &OwnerEvidence, first: bool) -> Result<OwnedHandle, ServerError> {
    if !owner.eligible() {
        return Err(ServerError::OwnerRefused);
    }
    let sid = &owner.sid;
    let sddl = format!("O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;SY)");
    let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: the NUL-terminated SDDL and writable descriptor output remain live for the call.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1,
                                                            &mut descriptor, null_mut())
    } == 0 {
        return Err(ServerError::SecurityDescriptor(last_error()));
    }
    if descriptor.is_null() {
        return Err(ServerError::SecurityDescriptorMissing);
    }
    let descriptor = Descriptor(descriptor);
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let first_flag = if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    // SAFETY: the terminated local name and non-inheritable attributes outlive pipe creation.
    let handle = unsafe {
        CreateNamedPipeW(name.as_ptr(), first_flag | FILE_FLAG_OVERLAPPED | PIPE_ACCESS_DUPLEX,
                        PIPE_REJECT_REMOTE_CLIENTS | PIPE_TYPE_BYTE | PIPE_WAIT, PIPE_INSTANCES, CHUNK as u32, CHUNK as u32,
                        0, &attrs)
    };
    owned(handle).map_err(ServerError::CreatePipe)
}

fn serve(
    pipe: &Arc<OwnedHandle>, owner: &OwnerEvidence, stop: &AtomicBool, watch: &SessionWatch, read_request: Duration,
    service: &BrokerService,
    #[cfg(test)] counters: Option<&kernel_tests::Counters>,
) -> Result<(), ServerError> {
    while !stop.load(Ordering::Acquire) {
        let result = match transfer(pipe, stop, None, Transfer::Connect, #[cfg(test)] None) {
            Ok(_) => serve_one(pipe, owner, stop, watch, read_request, service, #[cfg(test)] counters),
            Err(error) => Err(error),
        };
        match result {
            Err(IoError::CancellationPending) => return Err(ServerError::CancellationPending),
            Err(IoError::Native(error)) => return Err(ServerError::PipeIo(error)),
            Err(IoError::Stopped) => return Ok(()),
            Ok(()) | Err(IoError::Closed | IoError::Deadline) => {}
        }
        // SAFETY: only this worker owns the connected instance and no I/O remains pending.
        if unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) } == 0 {
            let error = last_error();
            if error != ERROR_PIPE_NOT_CONNECTED {
                return Err(ServerError::PipeIo(error));
            }
        }
    }
    Ok(())
}

fn read_exact(
    pipe: &Arc<OwnedHandle>, stop: &AtomicBool, deadline: Instant, mut bytes: &mut [u8],
    #[cfg(test)] counters: Option<&kernel_tests::Counters>,
) -> Result<(), IoError> {
    while !bytes.is_empty() {
        let end = bytes.len().min(CHUNK);
        let count = transfer(pipe, stop, Some(deadline), Transfer::Read(&mut bytes[..end]),
            #[cfg(test)] counters.map(|counters| &counters.pending_body_reads))?;
        bytes = &mut bytes[count..];
    }
    Ok(())
}

fn serve_one(
    pipe: &Arc<OwnedHandle>, owner: &OwnerEvidence, stop: &AtomicBool, watch: &SessionWatch, read_request: Duration,
    service: &BrokerService,
    #[cfg(test)] counters: Option<&kernel_tests::Counters>,
) -> Result<(), IoError> {
    if watch.health() != SessionHealth::Ready {
        return Ok(());
    }
    let deadline = Instant::now() + read_request;
    let mut header = [0; 4];
    read_exact(pipe, stop, deadline, &mut header, #[cfg(test)] counters)?;
    let Some(size) = body_len(header) else { return Ok(()) };
    let mut frame = vec![0; 4 + size];
    frame[..4].copy_from_slice(&header);
    #[cfg(test)]
    if let Some(counters) = counters {
        counters.body_reads.fetch_add(1, Ordering::Release);
    }
    read_exact(pipe, stop, deadline, &mut frame[4..], #[cfg(test)] counters)?;
    let Some(request) = decode_request(&frame) else { return Ok(()) };
    let Some(exchange) = watch.snapshot().and_then(ReviewBinding::new) else { return Ok(()) };
    let Some(_client) = verify_client(pipe.as_raw_handle(), owner) else { return Ok(()) };
    let host=(request.action==crate::broker_wire::window_action::WindowAction::Request.name())
        .then(|| hold_window_action_client(pipe.as_raw_handle())).flatten();
    if stop.load(Ordering::Acquire) {
        return Err(IoError::Stopped);
    }
    if !exchange.still_valid() {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(counters) = counters {
        counters.dispatches.fetch_add(1, Ordering::Release);
    }
    let reply = service.dispatch_with_host(request, host);
    if !reply_is_current(&exchange, || matches!(query_session(owner.session), Ok((true, true)))) {
        return Ok(());
    }
    let deadline = Instant::now() + WRITE_REPLY;
    let mut remaining = reply.as_slice();
    while !remaining.is_empty() {
        if !exchange.still_valid() {
            return Ok(());
        }
        let end = remaining.len().min(CHUNK);
        let count = transfer(pipe, stop, Some(deadline), Transfer::Write(&remaining[..end]), #[cfg(test)] None)?;
        remaining = &remaining[count..];
    }
    // Disconnect discards unread replies. Give the client a bounded time to
    // consume the reply and close. Any extra input is discarded with the pipe.
    read_exact(pipe, stop, Instant::now() + WAIT_FOR_CLIENT_CLOSE, &mut [0], #[cfg(test)] counters)
}

fn reply_is_current(exchange: &ReviewBinding, owner_present: impl FnOnce() -> bool) -> bool {
    exchange.still_valid() && owner_present() && exchange.still_valid()
}

#[cfg(test)]
#[path = "kernel_tests.rs"]
mod kernel_tests;
