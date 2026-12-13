//! Native one-shot named-pipe transport for BrokerLink.
use crate::{
    broker_link::{BrokerLink, DeadlineConnection, OwnerEvidence, PeerEvidence, PipeBackend, PipeError},
    broker_wire::{ExchangeError, effect_plan::EffectPlan, text_review::LiveTextPlan},
    windows_broker_identity::{local_owner_evidence, pipe_peer_evidence, process_elevated},
};
use std::{
    cell::UnsafeCell,
    ffi::OsString,
    fs::OpenOptions,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle}},
    path::{Path, PathBuf},
    ptr::{NonNull, null, null_mut},
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT,
        FILETIME, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE, WAIT_OBJECT_0, WIN32_ERROR,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FILE_WRITE_DATA, FileIdInfo, GetFileInformationByHandleEx, OPEN_EXISTING, ReadFile,
        SECURITY_IMPERSONATION, SECURITY_SQOS_PRESENT, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW},
        Threading::{CreateEventW, GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, WaitForSingleObject},
    },
};

// Non-connecting presence check. Busy or timed out still names a present pipe.
pub(crate) fn broker_pipe_present(name: &str) -> std::io::Result<bool> {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: the NUL-terminated UTF-16 buffer lives through this bounded query.
    if unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_FILE_NOT_FOUND) => Ok(false),
        Some(ERROR_PIPE_BUSY | ERROR_SEM_TIMEOUT) => Ok(true),
        _ => Err(error),
    }
}

const CHUNK: usize = 65_536;
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const REFUSED: PipeError = PipeError::Unavailable;

pub(crate) struct Gate(AtomicU8);
pub(crate) static PIPE_GATE: Gate = Gate(AtomicU8::new(0));

pub(crate) struct Lease<'a> { gate: &'a Gate }

impl Gate {
    #[cfg(test)]
    pub(crate) const fn for_test() -> Self { Self(AtomicU8::new(0)) }

    pub(crate) fn acquire(&self) -> Result<Lease<'_>, PipeError> {
        self.0.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).map_err(|_| REFUSED)?;
        Ok(Lease { gate: self })
    }

    fn quarantine(&self) {
        self.0.store(2, Ordering::Release);
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let _ = self.gate.0.compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

struct InFlight<'a, T> {
    data: Option<NonNull<T>>,
    pending: bool,
    gate: &'a Gate,
}

impl<'a, T> InFlight<'a, T> {
    fn new(data: T, gate: &'a Gate) -> Self {
        let allocation = Box::into_raw(Box::new(data));
        Self { data: NonNull::new(allocation), pending: false, gate }
    }

    fn data(&self) -> &T {
        // SAFETY: this guard owns the allocation and only take_completed
        // or Drop may retire it. The kernel-mutated fields use UnsafeCell.
        unsafe { self.data.expect("operation bundle").as_ref() }
    }

    fn take_completed(&mut self) -> Option<Box<T>> {
        if self.pending {
            return None;
        }
        let allocation = self.data.take()?;
        // SAFETY: ownership originated in Box::into_raw. Completion is
        // confirmed (or I/O was never issued) and the slot is now empty.
        Some(unsafe { Box::from_raw(allocation.as_ptr()) })
    }
}

impl<T> Drop for InFlight<'_, T> {
    fn drop(&mut self) {
        if self.pending {
            // The exact allocation stays live, without reconstructing a
            // unique Rust reference while the kernel might still use it.
            self.gate.quarantine();
        } else {
            drop(self.take_completed());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Completion {
    Done(usize),
    Failed,
    Pending,
}

trait Overlapped {
    fn now(&self) -> Instant;
    fn issue(&mut self) -> Completion;
    fn wait(&mut self, deadline: Instant) -> Completion;
    fn cancel(&mut self);
}

fn drive(operation: &mut impl Overlapped, deadline: Instant) -> Result<usize, PipeError> {
    if operation.now() >= deadline {
        return Err(REFUSED);
    }
    let completion = match operation.issue() {
        Completion::Pending => operation.wait(deadline),
        terminal => terminal,
    };
    match completion {
        Completion::Done(count) if operation.now() < deadline => Ok(count),
        Completion::Done(_) | Completion::Failed => Err(REFUSED),
        Completion::Pending => {
            operation.cancel();
            let grace = operation.now() + CANCEL_GRACE;
            if operation.wait(grace) == Completion::Pending {
                Err(PipeError::CancellationPending)
            } else {
                Err(REFUSED)
            }
        }
    }
}

pub(crate) fn wait_millis(deadline: Instant) -> Option<u32> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    if remaining.is_zero() {
        None
    } else {
        Some((remaining.as_millis() + 1).min(u128::from(u32::MAX - 1)) as u32)
    }
}

fn transferred(
    result: Result<usize, WIN32_ERROR>, completion_signal: bool,
) -> Completion {
    match result {
        Ok(count) => Completion::Done(count),
        Err(ERROR_IO_PENDING | ERROR_IO_INCOMPLETE) => Completion::Pending,
        Err(ERROR_OPERATION_ABORTED) => Completion::Failed,
        Err(_) if completion_signal => Completion::Failed,
        Err(_) => Completion::Pending,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OperationKind {
    Read,
    Write,
    #[cfg(test)]
    Connect,
}

struct NativeOperation {
    handle: OwnedHandle,
    event: OwnedHandle,
    overlapped: UnsafeCell<OVERLAPPED>,
    buffer: Box<[UnsafeCell<u8>]>,
    kind: OperationKind,
}

impl InFlight<'_, NativeOperation> {
    fn native_result(&self) -> Result<usize, WIN32_ERROR> {
        let operation = self.data();
        let mut count = 0u32;
        // SAFETY: this exact bundle issued the operation; all members remain live.
        if unsafe { GetOverlappedResult(
            operation.handle.as_raw_handle(), operation.overlapped.get(), &mut count, 0,
        ) } != 0 {
            Ok(count as usize)
        } else {
            Err(last_error())
        }
    }

    fn result(&mut self, completion_signal: bool) -> Completion {
        let completion = transferred(self.native_result(), completion_signal);
        self.pending = completion == Completion::Pending;
        completion
    }
}

impl Overlapped for InFlight<'_, NativeOperation> {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn issue(&mut self) -> Completion {
        // Set this before issuing the call so unwinding also retains the bundle.
        self.pending = true;
        let op = self.data();
        let count = op.buffer.len() as u32;
        let handle = op.handle.as_raw_handle();
        // SAFETY: this boxed operation owns its handle, event, fixed buffer
        // and OVERLAPPED for as long as the kernel may reference them.
        let kind = op.kind;
        let started = unsafe {
            match kind {
                OperationKind::Write => {
                    WriteFile(handle, op.buffer.as_ptr().cast(), count, null_mut(), op.overlapped.get())
                }
                OperationKind::Read => {
                    ReadFile(handle, op.buffer.as_ptr().cast::<u8>().cast_mut(), count, null_mut(), op.overlapped.get())
                }
                #[cfg(test)]
                OperationKind::Connect => {
                    windows_sys::Win32::System::Pipes::ConnectNamedPipe(handle, op.overlapped.get())
                }
            }
        };
        if started != 0 {
            return self.result(true);
        }
        let error = last_error();
        if error == ERROR_IO_PENDING {
            return Completion::Pending;
        }
        self.pending = false;
        #[cfg(test)]
        if kind == OperationKind::Connect && error == windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED {
            return Completion::Done(0);
        }
        Completion::Failed
    }

    fn wait(&mut self, deadline: Instant) -> Completion {
        let signaled = wait_millis(deadline).is_some_and(|millis| {
            // SAFETY: the operation owns this unique completion event.
            unsafe { WaitForSingleObject(self.data().event.as_raw_handle(), millis) == WAIT_OBJECT_0 }
        });
        self.result(signaled)
    }

    fn cancel(&mut self) {
        let op = self.data();
        // SAFETY: this targets only the exact pending operation. The return
        // value is deliberately not used as a completion indication.
        unsafe { CancelIoEx(op.handle.as_raw_handle(), op.overlapped.get()); }
    }
}

pub(crate) fn last_error() -> WIN32_ERROR {
    // SAFETY: called immediately after the relevant Win32 failure.
    unsafe { GetLastError() }
}

pub(crate) fn owned(handle: HANDLE) -> Result<OwnedHandle, WIN32_ERROR> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(last_error());
    }
    // SAFETY: the caller transferred a valid newly owned Win32 handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Unique while the launcher holds the child process handle. PID alone is reusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedBroker {
    pub pid: u32,
    pub created: u64,
}

impl ExpectedBroker {
    pub(crate) fn inspect(pid: u32, process: &impl AsRawHandle) -> Result<Self, PipeError> {
        let (mut created, mut exit, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(),
            FILETIME::default(), FILETIME::default());
        let mut code = 0;
        // SAFETY: a retained process handle and distinct, writable output records.
        if pid == 0 || unsafe {
            GetProcessTimes(process.as_raw_handle(), &mut created, &mut exit, &mut kernel, &mut user)
        } == 0 || unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0
            || code != STILL_ACTIVE as u32 {
            return Err(REFUSED);
        }
        let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        if created == 0 { return Err(REFUSED); }
        Ok(Self { pid, created })
    }

    fn check(self, observed: Self, owner: &OwnerEvidence, peer: &PeerEvidence) -> Result<(), PipeError> {
        if self != observed || self.pid == 0 || self.created == 0 || !owner.eligible()
            || owner.sid != peer.owner_sid || owner.session != peer.server_session
        {
            return Err(REFUSED);
        }
        Ok(())
    }
}

pub struct WindowsPipeBackend {
    child: Option<ExpectedBroker>,
}

pub struct WindowsPipeConnection {
    pub(crate) handle: Option<OwnedHandle>,
    pub(crate) lease: Lease<'static>,
}

impl WindowsPipeBackend {
    /// Pin the current Windows Owner without opening a pipe.
    pub fn pin(reply_wait: Duration) -> Result<BrokerLink<Self>, PipeError> {
        BrokerLink::pin(Self { child: None }, reply_wait)
    }

    /// No request bytes: confirm the actual pipe peer before exposing a unified route.
    pub(crate) fn probe_child(child: ExpectedBroker, deadline: Instant) -> Result<(), PipeError> {
        if process_elevated()? { return Err(REFUSED); }
        let mut backend = Self { child: Some(child) };
        let owner = backend.current_owner(deadline)?;
        if !owner.eligible() { return Err(REFUSED); }
        let _connection = backend.connect(&owner.pipe_name(), deadline)?;
        if backend.current_owner(deadline)? != owner { return Err(REFUSED); }
        Ok(())
    }

    pub fn pin_child(child: ExpectedBroker, reply_wait: Duration) -> Result<BrokerLink<Self>, PipeError> {
        Self::probe_child(child, Instant::now() + Duration::from_secs(1))?;
        BrokerLink::pin(Self { child: Some(child) }, reply_wait)
    }

    pub(crate) fn open(name: &[u16]) -> Result<OwnedHandle, WIN32_ERROR> {
        // SAFETY: name is NUL-terminated; remaining arguments mirror the
        // narrow Python client access and SQOS on an existing local pipe.
        let handle = unsafe {
            CreateFileW(name.as_ptr(), GENERIC_READ | FILE_WRITE_DATA, 0, null(), OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IMPERSONATION, null_mut())
        };
        owned(handle)
    }
}

impl BrokerLink<WindowsPipeBackend> {
    /// Submit a typed command plan on the pinned local connection once.
    pub fn submit_command_if(
        &mut self, plan: &EffectPlan<'_>, admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer_submission(plan, verify_local_broker, admit)
    }

    /// Submit a checked disposable text plan once on the pinned local connection.
    pub fn submit_text_if(
        &mut self, plan: &LiveTextPlan, admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer_text_submission(plan, verify_local_broker, admit)
    }
}

pub(crate) fn verify_local_broker(connection: &mut WindowsPipeConnection, deadline: Instant) -> Result<(), PipeError> {
    let current = std::env::current_exe().map_err(|_| REFUSED)?;
    let dir = current.parent().ok_or(REFUSED)?;
    connection.verify_server_executable(&dir.join("sora-commander-broker.exe"), deadline)
}

impl PipeBackend for WindowsPipeBackend {
    type Connection = WindowsPipeConnection;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn current_owner(&mut self, deadline: Instant) -> Result<OwnerEvidence, PipeError> {
        wait_millis(deadline).ok_or(REFUSED)?;
        let owner = local_owner_evidence()?;
        wait_millis(deadline).ok_or(REFUSED)?;
        Ok(owner)
    }

    fn connect(&mut self, name: &str, deadline: Instant) -> Result<Self::Connection, PipeError> {
        let current = self.current_owner(deadline)?;
        if !current.eligible() || current.pipe_name() != name {
            return Err(REFUSED);
        }
        let lease = PIPE_GATE.acquire()?;
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let handle = match Self::open(&wide) {
            Ok(handle) => handle,
            Err(ERROR_PIPE_BUSY) => {
                let allowed = wait_millis(deadline).ok_or(REFUSED)?;
                // SAFETY: the fixed local name is NUL-terminated.
                if unsafe { WaitNamedPipeW(wide.as_ptr(), allowed) } == 0 {
                    return Err(REFUSED);
                }
                wait_millis(deadline).ok_or(REFUSED)?;
                Self::open(&wide).map_err(|_| REFUSED)?
            }
            Err(_) => return Err(REFUSED),
        };
        wait_millis(deadline).ok_or(REFUSED)?;
        let mut connection = WindowsPipeConnection { handle: Some(handle), lease };
        if let Some(child) = self.child {
            let mut pid = 0;
            let pipe = connection.handle.as_ref().ok_or(REFUSED)?;
            // SAFETY: observe the peer on this exact connection, not by process name.
            if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0
                || pid != child.pid || pid == 0 { return Err(REFUSED); }
            // SAFETY: query-only noninheritable handle to the observed process.
            let process = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
                .map_err(|_| REFUSED)?;
            child.check(ExpectedBroker::inspect(pid, &process)?, &current, &connection.peer(deadline)?)?;
            verify_local_broker(&mut connection, deadline)?;
        }
        Ok(connection)
    }
}

#[cfg(test)]
#[test]
fn unified_broker_requires_exact_creation_time_pid_owner_and_session() {
    let child = ExpectedBroker { pid: 71, created: 88 };
    let owner = OwnerEvidence { sid: "S-1-5-21-777".into(), session: 7,
        authentication_id: (1, 0), active: true, unlocked: true };
    let mut peer = PeerEvidence { owner_sid: owner.sid.clone(), server_session: owner.session };
    assert!(child.check(child, &owner, &peer).is_ok());
    assert!(child.check(ExpectedBroker { pid: 72, ..child }, &owner, &peer).is_err());
    assert!(child.check(ExpectedBroker { created: 89, ..child }, &owner, &peer).is_err());
    peer.server_session += 1;
    assert!(child.check(child, &owner, &peer).is_err());
    peer.server_session = owner.session;
    peer.owner_sid.push('9');
    assert!(child.check(child, &owner, &peer).is_err());
}

impl WindowsPipeConnection {
    pub(crate) fn verify_server_executable(&self, expected: &Path, deadline: Instant) -> Result<(), PipeError> {
        wait_millis(deadline).ok_or(REFUSED)?;
        let handle = self.handle.as_ref().ok_or(REFUSED)?;
        let mut pid = 0;
        // SAFETY: the connected pipe is owned and pid is writable.
        if unsafe { GetNamedPipeServerProcessId(handle.as_raw_handle(), &mut pid) } == 0 || pid == 0 {
            return Err(REFUSED);
        }
        verify_image_identity(expected, || {
            // SAFETY: query-only rights and noninheritable ownership, with a nonzero PID.
            owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }).map_err(|_| REFUSED)
        }, process_image, |path| {
            OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_READ)
                .open(path).map_err(|_| REFUSED)
        }, |file| file_identity(file.as_raw_handle()))?;
        wait_millis(deadline).ok_or(REFUSED)?;
        Ok(())
    }

    fn operate(
        &mut self, buffer: Box<[UnsafeCell<u8>]>, destination: Option<&mut [u8]>, deadline: Instant,
    ) -> Result<usize, PipeError> {
        if !(1..=CHUNK).contains(&buffer.len()) || wait_millis(deadline).is_none() {
            return Err(REFUSED);
        }
        // SAFETY: unique nonsignaled manual-reset event, transferred on success.
        let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) }).map_err(|_| REFUSED)?;
        let overlapped = OVERLAPPED { hEvent: event.as_raw_handle(), ..OVERLAPPED::default() };
        let handle = self.handle.take().ok_or(REFUSED)?;
        let mut operation = InFlight::new(NativeOperation {
            handle, event, overlapped: UnsafeCell::new(overlapped), buffer,
            kind: if destination.is_none() { OperationKind::Write } else { OperationKind::Read },
        }, self.lease.gate);
        let result = drive(&mut operation, deadline);
        if operation.pending {
            return Err(PipeError::CancellationPending);
        }
        let completed = operation.take_completed().ok_or(REFUSED)?;
        let NativeOperation { handle, mut buffer, .. } = *completed;
        self.handle = Some(handle);
        let count = result?;
        if !(1..=buffer.len()).contains(&count) {
            return Err(REFUSED);
        }
        if let Some(destination) = destination {
            for (target, source) in destination[..count].iter_mut().zip(&mut buffer[..count]) {
                *target = *source.get_mut();
            }
        }
        Ok(count)
    }
}

fn process_image(process: &OwnedHandle) -> Result<PathBuf, PipeError> {
    let mut wide = vec![0u16; 32_768];
    let mut len = wide.len() as u32;
    // SAFETY: the process handle is live, and wide and len match the buffer contract.
    let result = unsafe { QueryFullProcessImageNameW(process.as_raw_handle(), 0, wide.as_mut_ptr(), &mut len) };
    if result == 0 || len == 0 || len as usize >= wide.len() {
        return Err(REFUSED);
    }
    Ok(PathBuf::from(OsString::from_wide(&wide[..len as usize])))
}

type FileIdentity = (u64, [u8; 16]);

fn verify_image_identity<P, F>(
    expected: &Path,
    open_process: impl FnOnce() -> Result<P, PipeError>,
    query_image: impl FnOnce(&P) -> Result<PathBuf, PipeError>,
    open_file: impl Fn(&Path) -> Result<F, PipeError>,
    identity: impl Fn(&F) -> Result<FileIdentity, PipeError>,
) -> Result<(), PipeError> {
    let process = open_process()?;
    let image = query_image(&process)?;
    let expected = open_file(expected)?;
    let actual = open_file(&image)?;
    if identity(&expected)? != identity(&actual)? {
        return Err(REFUSED);
    }
    Ok(())
}

fn file_identity(handle: HANDLE) -> Result<FileIdentity, PipeError> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the caller holds the opened file and the output matches FileIdInfo.
    let result = unsafe {
        GetFileInformationByHandleEx(handle, FileIdInfo, (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32)
    };
    if result == 0 { return Err(REFUSED) }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

impl DeadlineConnection for WindowsPipeConnection {
    fn peer(&mut self, deadline: Instant) -> Result<PeerEvidence, PipeError> {
        wait_millis(deadline).ok_or(REFUSED)?;
        let evidence = pipe_peer_evidence(self.handle.as_ref().ok_or(REFUSED)?.as_handle())?;
        wait_millis(deadline).ok_or(REFUSED)?;
        Ok(evidence)
    }

    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<usize, PipeError> {
        if !(1..=CHUNK).contains(&bytes.len()) {
            return Err(REFUSED);
        }
        self.operate(bytes.iter().copied().map(UnsafeCell::new).collect(), None, deadline)
    }

    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<usize, PipeError> {
        if !(1..=CHUNK).contains(&bytes.len()) {
            return Err(REFUSED);
        }
        self.operate((0..bytes.len()).map(|_| UnsafeCell::new(0)).collect(), Some(bytes), deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::{Cell, RefCell}, collections::VecDeque, rc::Rc};

    #[test]
    fn executable_binding_uses_open_file_ids_and_fails_closed_at_each_step() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Step { OpenProcess, QueryImage, OpenExpected, OpenImage, ExpectedId, ImageId }
        use Step::*;
        struct File<'a> {
            step: Step,
            identity: FileIdentity,
            open_count: &'a Cell<usize>,
        }
        impl Drop for File<'_> {
            fn drop(&mut self) { self.open_count.set(self.open_count.get() - 1); }
        }

        const STEPS: [Step; 6] = [OpenProcess, QueryImage, OpenExpected, OpenImage, ExpectedId, ImageId];
        let expected_id = (42, [1; 16]);
        for (failure, image_id, same_name, matches) in [
            (None, expected_id, false, true),
            (None, (43, expected_id.1), false, false),
            (None, (42, [2; 16]), true, false),
        ].into_iter().chain(STEPS.map(|step| (Some(step), expected_id, false, false))) {
            let calls = RefCell::new(Vec::new());
            let record = |step| {
                calls.borrow_mut().push(step);
                if failure == Some(step) { Err(REFUSED) } else { Ok(()) }
            };
            let expected_path = Path::new("expected.exe");
            let image = if same_name { expected_path } else { Path::new("running.exe") };
            let open_count = Cell::new(0);
            let result = verify_image_identity(expected_path, || {
                record(OpenProcess)?;
                Ok(42)
            }, |process| {
                assert_eq!(*process, 42);
                record(QueryImage)?;
                Ok(image.to_owned())
            }, |path| {
                let (opened, id_step, name, id) = if open_count.get() == 0 {
                    (OpenExpected, ExpectedId, expected_path, expected_id)
                } else {
                    (OpenImage, ImageId, image, image_id)
                };
                assert_eq!(path, name);
                record(opened)?;
                open_count.set(open_count.get() + 1);
                Ok(File { step: id_step, identity: id, open_count: &open_count })
            }, |file| {
                assert_eq!(open_count.get(), 2);
                record(file.step)?;
                Ok(file.identity)
            });
            assert_eq!(result, if matches { Ok(()) } else { Err(REFUSED) }, "{failure:?}");
            assert_eq!(open_count.get(), 0);
            let attempted = failure.map_or(STEPS.len(), |step| STEPS.iter().position(|&s| s == step).unwrap() + 1);
            assert_eq!(*calls.borrow(), STEPS[..attempted]);
        }
    }

    struct FakeIo {
        clock: Instant,
        initial: Completion,
        waits: VecDeque<(Duration, Completion)>,
        log: Vec<&'static str>,
    }

    impl Overlapped for FakeIo {
        fn now(&self) -> Instant { self.clock }
        fn issue(&mut self) -> Completion {
            self.log.push("issue");
            self.initial
        }
        fn wait(&mut self, deadline: Instant) -> Completion {
            self.log.push("wait");
            let (after, result) = self.waits.pop_front().unwrap();
            self.clock += after;
            assert!(self.clock <= deadline);
            result
        }
        fn cancel(&mut self) { self.log.push("cancel"); }
    }

    #[test]
    fn handles_immediate_pending_and_expired_before_issue() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        let mut io = FakeIo { clock: start, initial: Completion::Done(2), waits: VecDeque::new(), log: Vec::new() };
        assert_eq!(drive(&mut io, deadline), Ok(2));
        assert_eq!(io.log, ["issue"]);
        io.initial = Completion::Pending;
        io.waits.push_back((Duration::from_millis(5), Completion::Done(3)));
        io.log.clear();
        assert_eq!(drive(&mut io, deadline), Ok(3));
        assert_eq!(io.log, ["issue", "wait"]);
        io.clock = deadline;
        io.log.clear();
        assert_eq!(drive(&mut io, deadline), Err(REFUSED));
        assert!(io.log.is_empty());
    }

    #[test]
    fn keeps_late_completed_and_unconfirmed_cancellation_distinct() {
        let elapsed = Duration::from_secs(1);
        for completed in [Completion::Done(2), Completion::Failed, Completion::Pending] {
            let start = Instant::now();
            let mut io = FakeIo {
                clock: start, initial: Completion::Pending,
                waits: VecDeque::from([(elapsed, Completion::Pending), (CANCEL_GRACE, completed)]),
                log: Vec::new(),
            };
            let expected = if completed == Completion::Pending { PipeError::CancellationPending } else { REFUSED };
            assert_eq!(drive(&mut io, start + elapsed), Err(expected));
            assert_eq!(io.log, ["issue", "wait", "cancel", "wait"]);
        }
    }

    #[test]
    fn unknown_windows_completion_codes_cannot_release_unsignaled_storage() {
        assert_eq!(transferred(Err(ERROR_IO_INCOMPLETE), true), Completion::Pending);
        assert_eq!(transferred(Err(ERROR_OPERATION_ABORTED), false), Completion::Failed);
        assert_eq!(transferred(Err(123), false), Completion::Pending);
        assert_eq!(transferred(Err(123), true), Completion::Failed);
    }

    #[test]
    fn retains_pending_storage_and_blocks_new_native_connections() {
        struct DropMarker(Rc<Cell<u32>>);
        impl Drop for DropMarker {
            fn drop(&mut self) { self.0.set(self.0.get() + 1); }
        }
        let gate = Gate(AtomicU8::new(0));
        let tracked = Rc::new(Cell::new(0));
        let lease = gate.acquire().unwrap();
        assert!(gate.acquire().is_err());
        drop(InFlight::new(DropMarker(tracked.clone()), &gate));
        assert_eq!(tracked.get(), 1);
        let mut waiting = InFlight::new(DropMarker(tracked.clone()), &gate);
        waiting.pending = true;
        assert!(waiting.take_completed().is_none());
        drop(waiting);
        drop(lease);
        assert_eq!(tracked.get(), 1);
        assert!(gate.acquire().is_err());
    }
}

#[cfg(test)]
mod kernel_tests {
    use super::*;
    use std::time::SystemTime;
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
        System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT},
    };

    const TIMEOUT: Duration = Duration::from_secs(3);

    fn operation(
        handle: OwnedHandle, kind: OperationKind, capacity: usize, gate: &'static Gate,
    ) -> InFlight<'static, NativeOperation> {
        // SAFETY: the same event configuration as the native client.
        let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) }).unwrap_or_else(|error| {
            panic!("CreateEventW fixture failed (Win32 error {error})")
        });
        let overlapped = OVERLAPPED { hEvent: event.as_raw_handle(), ..OVERLAPPED::default() };
        InFlight::new(NativeOperation {
            handle, event, overlapped: UnsafeCell::new(overlapped), kind,
            buffer: (0..capacity).map(|_| UnsafeCell::new(0)).collect(),
        }, gate)
    }

    fn fixture(
        test_name: &str, server_gate: &'static Gate, client_gate: &'static Gate,
    ) -> (WindowsPipeConnection, WindowsPipeConnection) {
        let server_lease = server_gate.acquire().unwrap();
        let client_lease = client_gate.acquire().unwrap();
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"\\.\pipe\SoraCommanderRust-IoFixture-{test_name}-{}-{now}", std::process::id());
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        // SAFETY: one unique local first instance, remote clients rejected,
        // and default process security attributes, with no ACL changes.
        let server = owned(unsafe {
            CreateNamedPipeW(wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS | PIPE_TYPE_BYTE | PIPE_WAIT, 1, 4096, 4096, 0, null())
        }).unwrap_or_else(|error| panic!("CreateNamedPipeW fixture failed (Win32 error {error})"));
        let client = WindowsPipeBackend::open(&wide)
            .unwrap_or_else(|error| panic!("CreateFileW fixture failed (Win32 error {error})"));
        // Only the synthetic path can reach this test-only constructor.
        let mut pending = operation(server, OperationKind::Connect, 0, server_gate);
        assert_eq!(drive(&mut pending, Instant::now() + TIMEOUT), Ok(0), "fixture connection");
        let NativeOperation { handle: server, .. } = *pending.take_completed().unwrap();
        (
            WindowsPipeConnection { handle: Some(server), lease: server_lease },
            WindowsPipeConnection { handle: Some(client), lease: client_lease },
        )
    }

    fn fragment(sender: &mut WindowsPipeConnection, receiver: &mut WindowsPipeConnection, bytes: &[u8]) {
        let deadline = Instant::now() + TIMEOUT;
        let sent = sender.write(bytes, deadline).expect("fixture native write");
        assert_eq!(sent, bytes.len());
        let mut buffer = [0xa5; 32];
        let read = receiver.read(&mut buffer, deadline).expect("fixture native read");
        assert_eq!(read, bytes.len());
        assert_eq!(&buffer[..read], bytes);
        assert!(buffer[read..].iter().all(|&byte| byte == 0xa5));
    }

    #[test]
    #[ignore = "requires an isolated Windows kernel pipe; run explicitly with the default permission profile"]
    fn kernel_pipe_roundtrip_and_confirmed_cancel() {
        static SERVER: Gate = Gate(AtomicU8::new(0));
        static CLIENT: Gate = Gate(AtomicU8::new(0));
        let (mut server, mut client) = fixture("roundtrip", &SERVER, &CLIENT);
        for part in [b"request-".as_slice(), b"part2"] {
            fragment(&mut client, &mut server, part);
        }
        for part in [b"reply-".as_slice(), b"part2"] {
            fragment(&mut server, &mut client, part);
        }

        let client_handle = client.handle.take().unwrap();
        let mut waiting = operation(client_handle, OperationKind::Read, 16, &CLIENT);
        assert_eq!(waiting.issue(), Completion::Pending, "empty pipe must have a pending read");
        assert_eq!(waiting.wait(Instant::now() + Duration::from_millis(50)), Completion::Pending);
        waiting.cancel();
        assert_eq!(waiting.wait(Instant::now() + CANCEL_GRACE), Completion::Failed);
        assert_eq!(waiting.native_result(), Err(ERROR_OPERATION_ABORTED));
        let NativeOperation { handle, .. } = *waiting.take_completed().unwrap();
        client.handle = Some(handle);

        fragment(&mut server, &mut client, b"fresh after cancel");
    }

    struct FixtureConnection(WindowsPipeConnection);

    const FIXTURE_SID: &str = "S-1-5-21-100-200-300-1001";
    const FIXTURE_SESSION: u32 = 7;

    impl DeadlineConnection for FixtureConnection {
        fn peer(&mut self, _deadline: Instant) -> Result<PeerEvidence, PipeError> {
            // Peer identity comparisons are tested by broker_link's fakes.
            // This kernel fixture exercises only framed transport and I/O.
            Ok(PeerEvidence { owner_sid: FIXTURE_SID.into(), server_session: FIXTURE_SESSION })
        }

        fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<usize, PipeError> {
            self.0.write(bytes, deadline)
        }

        fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<usize, PipeError> {
            self.0.read(bytes, deadline)
        }
    }

    struct FixtureBackend(Option<FixtureConnection>);

    impl PipeBackend for FixtureBackend {
        type Connection = FixtureConnection;

        fn now(&self) -> Instant { Instant::now() }

        fn current_owner(&mut self, _deadline: Instant) -> Result<OwnerEvidence, PipeError> {
            Ok(OwnerEvidence {
                sid: FIXTURE_SID.into(), session: FIXTURE_SESSION, authentication_id: (1, 0),
                active: true, unlocked: true,
            })
        }

        fn connect(&mut self, name: &str, deadline: Instant) -> Result<Self::Connection, PipeError> {
            let owner = self.current_owner(deadline)?;
            assert_eq!(name, owner.pipe_name());
            self.0.take().ok_or(REFUSED)
        }
    }

    fn unhex(value: &str) -> Vec<u8> {
        (0..value.len()).step_by(2)
            .map(|offset| u8::from_str_radix(&value[offset..offset + 2], 16).unwrap())
            .collect()
    }

    #[test]
    #[ignore = "requires an isolated Windows kernel pipe; run explicitly with the default permission profile"]
    fn kernel_pipe_python_frames_and_broker_link() {
        use crate::broker_wire::{Observation, PreparedCall, ReadCall};
        static SERVER: Gate = Gate(AtomicU8::new(0));
        static CLIENT: Gate = Gate(AtomicU8::new(0));
        let data: Vec<serde_json::Value> = serde_json::from_str(
            include_str!("../tests/broker_wire_vectors.json"),
        ).unwrap();
        let vector = data.iter().find(|row| row["case"] == "unknown").unwrap();
        let expected = unhex(vector["request"].as_str().unwrap());
        let response = unhex(vector["reply"].as_str().unwrap());

        let (mut server, client) = fixture("python-frames", &SERVER, &CLIENT);
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + TIMEOUT;
            let mut seen = vec![0; expected.len()];
            let mut received = 0;
            while received < seen.len() {
                let end = (received + 11).min(seen.len());
                received += server.read(&mut seen[received..end], deadline).expect("fixture server read");
            }
            assert_eq!(seen, expected, "request differed from Python bytes");
            let mut sent = 0;
            while sent < response.len() {
                let end = (sent + 7).min(response.len());
                sent += server.write(&response[sent..end], deadline).expect("fixture server write");
            }
        });
        let mut link = BrokerLink::pin(FixtureBackend(Some(FixtureConnection(client))), TIMEOUT).unwrap();
        let call = PreparedCall::new("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ReadCall::RequestStatus("11111111111111111111111111111111")).unwrap();
        let result = link.observe(call);
        worker.join().unwrap();
        assert_eq!(result, Observation::Reply(vector["expected"].as_object().unwrap().clone()));
    }
}
