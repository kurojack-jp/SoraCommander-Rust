//! Test-only B2. This module is reachable through receipt_ab only in lib tests.
use super::{check, own, frame, Frame, QUERY_LIMIT};
use std::{
    cell::UnsafeCell,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{Arc, atomic::{AtomicU8, AtomicU64, Ordering::SeqCst}, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, LocalFree, ERROR_BROKEN_PIPE, ERROR_MORE_DATA,
        ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
        WAIT_OBJECT_0},
    Security::{Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG}, SECURITY_ATTRIBUTES, TOKEN_QUERY},
    Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED,
        FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE},
        Threading::{CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
            WaitForSingleObject},
    },
};

const IDLE: u8 = 0;
const BUSY: u8 = 1;
const CLOSED: u8 = 2;
const POLL: Duration = Duration::from_millis(4);
type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;
type Work = (Frame, mpsc::SyncSender<Option<Frame>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
enum Answer { Verified, Busy, TimedOut, Closed, Invalid, InvariantFull }

struct Gate {
    state: AtomicU8,
    next: AtomicU64,
    epoch: u64,
    clock: Clock,
}
impl Gate {
    fn new(epoch: u64, clock: Clock) -> Self {
        Self { state: AtomicU8::new(IDLE), next: AtomicU64::new(0), epoch, clock }
    }
    fn reserve(&self) -> Result<(u64, Instant), Answer> {
        let cutoff = (self.clock)() + QUERY_LIMIT;
        self.state.compare_exchange(IDLE, BUSY, SeqCst, SeqCst)
            .map_err(|s| if s == CLOSED { Answer::Closed } else { Answer::Busy })?;
        match self.next.try_update(SeqCst, SeqCst, |n| n.checked_add(1)) {
            Ok(n) => Ok((n, cutoff)),
            Err(_) => Err(self.finish(Answer::Invalid)),
        }
    }
    fn close(&self) { self.state.store(CLOSED, SeqCst); }
    fn closed(&self) -> bool { self.state.load(SeqCst) == CLOSED }
    fn finish(&self, value: Answer) -> Answer {
        let target = if value == Answer::Verified { IDLE } else { CLOSED };
        // This CAS, not merely receiving a message, orders acceptance versus stop.
        if self.state.compare_exchange(BUSY, target, SeqCst, SeqCst).is_ok() {
            value
        } else { Answer::Closed }
    }
    fn accept(&self, serial: u64, cutoff: Instant, answer: Option<Frame>) -> Answer {
        if (self.clock)() >= cutoff { return self.finish(Answer::TimedOut); }
        match answer {
            Some(bytes) if bytes == frame(self.epoch, serial, 1) => self.finish(Answer::Verified),
            Some(_) => self.finish(Answer::Invalid),
            None => self.finish(Answer::Closed),
        }
    }
}

struct Pending { serial: u64, cutoff: Instant, rx: mpsc::Receiver<Option<Frame>> }
struct Query { gate: Arc<Gate>, tx: mpsc::SyncSender<Work>, outcomes: [AtomicU64; 6] }
impl Query {
    fn channel(clock: Clock) -> (Self, mpsc::Receiver<Work>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (Self { gate: Arc::new(Gate::new(42, clock)), tx, outcomes: Default::default() }, rx)
    }
    fn record(&self, answer: Answer) -> Answer {
        let _ = self.outcomes[answer as usize].try_update(SeqCst, SeqCst, |n| Some(n.saturating_add(1)));
        answer
    }
    fn submit(&self) -> Result<Pending, Answer> {
        self.submit_inner().map_err(|answer| self.record(answer))
    }
    fn submit_inner(&self) -> Result<Pending, Answer> {
        let (serial, cutoff) = self.gate.reserve()?;
        let (reply, rx) = mpsc::sync_channel(1);
        if self.gate.closed() { return Err(Answer::Closed); }
        if (self.gate.clock)() >= cutoff { return Err(self.gate.finish(Answer::TimedOut)); }
        match self.tx.try_send((frame(self.gate.epoch, serial, 0), reply)) {
            Ok(()) => Ok(Pending { serial, cutoff, rx }),
            Err(mpsc::TrySendError::Full(_)) => Err(self.gate.finish(Answer::InvariantFull)),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(self.gate.finish(Answer::Closed)),
        }
    }
    fn wait(&self, p: Pending) -> Answer { self.record(self.wait_inner(p)) }
    fn wait_inner(&self, p: Pending) -> Answer {
        loop {
            if self.gate.closed() { return Answer::Closed; }
            let remaining = p.cutoff.saturating_duration_since((self.gate.clock)());
            if remaining.is_zero() { return self.gate.finish(Answer::TimedOut); }
            match p.rx.recv_timeout(remaining.min(POLL)) {
                Ok(answer) => return self.gate.accept(p.serial, p.cutoff, answer),
                Err(mpsc::RecvTimeoutError::Disconnected) => return self.gate.finish(Answer::Closed),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}
impl Drop for Query {
    fn drop(&mut self) { self.gate.close(); }
}

struct Descriptor(*mut core::ffi::c_void);
impl Drop for Descriptor {
    fn drop(&mut self) { unsafe { LocalFree(self.0) }; }
}
fn descriptor() -> io::Result<Descriptor> {
    let mut t = null_mut();
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) })?;
    let token = own(t)?;
    let sid = crate::windows_broker_identity::token_user(token.as_raw_handle())
        .map_err(|_| io::Error::other("fixture SID unavailable"))?;
    let sddl: Vec<_> = format!("D:P(A;;GA;;;{sid})").encode_utf16().chain([0]).collect();
    let mut sd = null_mut();
    check(unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) })?;
    if sd.is_null() { return Err(io::Error::other("fixture descriptor missing")); }
    Ok(Descriptor(sd))
}

struct Operation {
    pipe: Arc<OwnedHandle>,
    event: OwnedHandle,
    ov: UnsafeCell<OVERLAPPED>,
    bytes: Box<[UnsafeCell<u8>]>,
}
struct Flight {
    op: Option<Box<Operation>>,
    pending: bool,
}
impl Flight {
    fn new(pipe: Arc<OwnedHandle>, bytes: Box<[u8]>) -> io::Result<Self> {
        let event = own(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let ov = OVERLAPPED { hEvent: event.as_raw_handle(), ..Default::default() };
        Ok(Self { op: Some(Box::new(Operation { pipe, event, ov: UnsafeCell::new(ov), bytes: bytes.iter().copied().map(UnsafeCell::new).collect() })), pending: false })
    }
    fn op(&self) -> &Operation { self.op.as_ref().unwrap() }
    fn cancel(&mut self) {
        let op = self.op();
        // SAFETY: this is the exact still-live request. Ignore the return
        // value for ownership: even ERROR_NOT_FOUND does not prove completion.
        unsafe { CancelIoEx(op.pipe.as_raw_handle(), op.ov.get()) };
    }
    fn completion(&mut self) -> Option<io::Result<usize>> {
        let op = self.op();
        if unsafe { WaitForSingleObject(op.event.as_raw_handle(), 0) } != WAIT_OBJECT_0 { return None; }
        let mut count = 0;
        // SAFETY: the event, handle and OVERLAPPED belong only to this trapped request.
        if unsafe { GetOverlappedResult(op.pipe.as_raw_handle(), op.ov.get(), &mut count, 0) } != 0 {
            self.pending = false;
            Some(Ok(count as usize))
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|v| v as u32) {
                Some(ERROR_OPERATION_ABORTED | ERROR_BROKEN_PIPE | ERROR_MORE_DATA | ERROR_PIPE_NOT_CONNECTED) => {
                    self.pending = false;
                    Some(Err(e))
                }
                // Incomplete or an unexpected failure of result retrieval: retain ownership.
                _ => None,
            }
        }
    }
}
impl Flight {
    fn take_if_settled(&mut self) -> Option<Box<Operation>> {
        if self.pending { None } else { self.op.take() }
    }
}
impl Drop for Flight {
    fn drop(&mut self) {
        drop(self.take_if_settled());
        if self.pending {
            // On unwind, keep the one allocation, handle, event and buffer together.
            // The normal worker stays alive to reap completion. Never free uncertain I/O.
            if let Some(x) = self.op.take() { let _ = Box::leak(x); }
        }
    }
}


fn wait_pending<S, T>(
    state: &mut S, closed: impl Fn() -> bool,
    mut cancel: impl FnMut(&mut S), mut completion: impl FnMut(&mut S) -> Option<T>,
    mut pause: impl FnMut(&mut S),
) -> T {
    let mut cancelled = false;
    loop {
        if closed() && !cancelled { cancel(state); cancelled = true; }
        if let Some(outcome) = completion(state) { return outcome; }
        pause(state);
    }
}

fn named_pair(inbound: bool) -> io::Result<(Arc<OwnedHandle>, OwnedHandle)> {
    let mut nonce = [0u8; 16];
    if unsafe { BCryptGenRandom(null_mut(), nonce.as_mut_ptr(), 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG) } != 0 {
        return Err(io::Error::other("fixture randomness unavailable"));
    }
    let hex: String = nonce.iter().map(|v| format!("{v:02x}")).collect();
    let name: Vec<u16> = format!(r"\\.\pipe\sora-b2-fixture-{hex}").encode_utf16().chain([0]).collect();
    let sd = descriptor()?;
    let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0, bInheritHandle: 0 };
    let mode = if inbound { PIPE_ACCESS_INBOUND } else { PIPE_ACCESS_OUTBOUND };
    // SAFETY: non-inheritable one-instance server and well-formed private ACL/name.
    let server = Arc::new(own(unsafe { CreateNamedPipeW(name.as_ptr(),
        mode | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
        PIPE_REJECT_REMOTE_CLIENTS | PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE,
        1, 128, 128, 0, &sa) })?);
    // The launching side opens the only peer before handing its handle to a fixture.
    let peer = own(unsafe { CreateFileW(name.as_ptr(), if inbound { GENERIC_WRITE } else { GENERIC_READ },
        0, null(), OPEN_EXISTING, SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, null_mut()) })?;
    let mut setup = Flight::new(server.clone(), Box::new([]))?;
    let op = setup.op();
    // The peer is already connected: ERROR_PIPE_CONNECTED is the normal outcome here.
    if unsafe { ConnectNamedPipe(op.pipe.as_raw_handle(), op.ov.get()) } == 0 {
        let e = io::Error::last_os_error();
        match e.raw_os_error().map(|v| v as u32) {
            Some(ERROR_PIPE_CONNECTED) => {}
            Some(ERROR_IO_PENDING) => {
                setup.pending = true;
                setup.cancel();
                let event = setup.op().event.as_raw_handle();
                let _ = unsafe { WaitForSingleObject(event, 100) };
                let _ = setup.completion();
                return Err(io::Error::other("fixture connection unexpectedly pending"));
            }
            _ => return Err(e),
        }
    }
    let mut pid = 0;
    check(unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid) })?;
    if pid != unsafe { GetCurrentProcessId() } { return Err(io::Error::other("fixture peer differs")); }
    Ok((server, peer))
}

#[derive(Debug, PartialEq, Eq)]
enum Transfer { Data(Vec<u8>), Rejected, Stopped }
fn transfer(pipe: Arc<OwnedHandle>, data: Box<[u8]>, write: bool, gate: &Gate,
            pending_proof: impl FnOnce()) -> io::Result<Transfer> {
    if gate.closed() { return Ok(Transfer::Stopped); }
    let mut f = Flight::new(pipe, data)?;
    if gate.closed() { return Ok(Transfer::Stopped); }
    let op = f.op();
    let len = op.bytes.len() as u32;
    // SAFETY: pointers stay valid and are never reused or freed until confirmed completion.
    let ok = unsafe {
        if write { WriteFile(op.pipe.as_raw_handle(), op.bytes.as_ptr().cast(), len, null_mut(), op.ov.get()) }
        else { ReadFile(op.pipe.as_raw_handle(), UnsafeCell::raw_get(op.bytes.as_ptr()), len, null_mut(), op.ov.get()) }
    };
    let settled = if ok != 0 {
        f.pending = true;
        f.completion().unwrap_or_else(|| Err(io::Error::other("synchronous completion not confirmed")))
    } else {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) { return Err(e); }
        f.pending = true;
        pending_proof();
        wait_pending(&mut f, || gate.closed(), Flight::cancel, Flight::completion, |flight| {
            let event = flight.op().event.as_raw_handle();
            if unsafe { WaitForSingleObject(event, POLL.as_millis() as u32) } != windows_sys::Win32::Foundation::WAIT_TIMEOUT {
                // Avoid spinning if retrieval remains unconfirmed or the wait fails.
                thread::sleep(POLL);
            }
        })
    };
    if gate.closed() { return Ok(Transfer::Stopped); }
    match settled {
        Ok(n) if n == len as usize => Ok(Transfer::Data(f.op().bytes.iter().map(|v| unsafe { *v.get() }).collect())),
        Ok(_) => Ok(Transfer::Rejected), // One message, exact length only.
        Err(e) => Err(e),
    }
}


fn launch_fixture_worker(
    tx_pipe: Arc<OwnedHandle>, rx_pipe: Arc<OwnedHandle>, clock: Clock,
    reading: mpsc::Sender<()>,
) -> io::Result<(Query, mpsc::Receiver<()>)> {
    let (query, inbox) = Query::channel(clock);
    let gate = query.gate.clone();
    let (done, ended) = mpsc::channel();
    // No join handle is held by Query or by a stop path.
    thread::Builder::new().name("receipt-b2-fixture-io".into()).spawn(move || {
        while !gate.closed() {
            let (frame, reply) = match inbox.recv_timeout(POLL) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match transfer(tx_pipe.clone(), Box::new(frame), true, &gate, || {}) {
                Ok(Transfer::Data(_)) => {}
                _ => { let _ = reply.try_send(None); gate.close(); break; }
            }
            let response = match transfer(rx_pipe.clone(), Box::new([0; std::mem::size_of::<Frame>()]),
                false, &gate, || { let _ = reading.send(()); }) {
                Ok(Transfer::Data(data)) => data.try_into().ok(),
                _ => None,
            };
            if gate.closed() { break; }
            if response.is_none() {
                let _ = reply.try_send(None);
                gate.close();
                break;
            }
            // Arrival is not acceptance: the caller still arbitrates deadline versus stop.
            let _ = reply.try_send(response);
        }
        drop((inbox, tx_pipe, rx_pipe));
        let _ = done.send(());
    })?;
    Ok((query, ended))
}

#[cfg(test)]
mod checks {
    use super::*;
    use std::{fs::File, io::{Read, Write}, sync::atomic::AtomicU64};
    const FIXTURE_WAIT: Duration = Duration::from_secs(5);

    fn fake_clock() -> (Clock, Arc<AtomicU64>) {
        let base = Instant::now();
        let ms = Arc::new(AtomicU64::new(0));
        let t = ms.clone();
        (Arc::new(move || base + Duration::from_millis(t.load(SeqCst))), ms)
    }

    #[test]
    fn b2_deadline_edges_and_busy_without_worker_waiting() {
        let (clock, ms) = fake_clock();
        let (query, inbox) = Query::channel(clock);
        let first = query.submit().unwrap();
        assert!(matches!(query.submit(), Err(Answer::Busy)));
        let (_, reply) = inbox.try_recv().unwrap();
        reply.send(Some(frame(42, 0, 1))).unwrap();
        ms.store(99, SeqCst);
        assert_eq!(query.wait(first), Answer::Verified);
        let second = query.submit().unwrap();
        let (_, late) = inbox.try_recv().unwrap();
        late.send(Some(frame(42, 1, 1))).unwrap();
        ms.store(199, SeqCst);
        assert_eq!(query.wait(second), Answer::TimedOut);
        assert!(matches!(query.submit(), Err(Answer::Closed)));
        for answer in [Answer::Verified, Answer::Busy, Answer::TimedOut, Answer::Closed] {
            assert_eq!(query.outcomes[answer as usize].load(SeqCst), 1);
        }
    }

    #[test]
    fn b2_stop_orders_acceptance_and_stale_response_closes() {
        for bad in [frame(41, 0, 1), frame(42, 1, 1), frame(42, 0, 0)] {
            let (query, inbox) = Query::channel(fake_clock().0);
            let p = query.submit().unwrap();
            let (_, tx) = inbox.try_recv().unwrap();
            tx.send(Some(bad)).unwrap();
            assert_eq!(query.wait(p), Answer::Invalid);
            assert!(matches!(query.submit(), Err(Answer::Closed)));
        }
        let (query, inbox) = Query::channel(fake_clock().0);
        let p = query.submit().unwrap();
        let (_, tx) = inbox.try_recv().unwrap();
        query.gate.close();
        tx.send(Some(frame(42, 0, 1))).unwrap();
        assert_eq!(query.wait(p), Answer::Closed);
        assert!(matches!(query.submit(), Err(Answer::Closed)));
    }

    #[test]
    fn b2_disconnect_and_invariant_full_are_not_busy() {
        let (query, inbox) = Query::channel(fake_clock().0);
        drop(inbox);
        assert!(matches!(query.submit(), Err(Answer::Closed)));
        let (query, _inbox) = Query::channel(fake_clock().0);
        let (tx, _) = mpsc::sync_channel(1);
        query.tx.try_send((frame(0, 0, 0), tx)).unwrap();
        assert!(matches!(query.submit(), Err(Answer::InvariantFull)));
        assert!(matches!(query.submit(), Err(Answer::Closed)));
    }

    #[test]
    fn b2_cancel_pending_read_without_waiting_on_stop() {
        let (out, _peer_r) = named_pair(false).unwrap();
        let (inp, _peer_w) = named_pair(true).unwrap();
        let weak = Arc::downgrade(&inp);
        let (tx, event) = mpsc::channel();
        let (clock, ms) = fake_clock();
        let (query, done) = launch_fixture_worker(out, inp, clock, tx).unwrap();
        let p = query.submit().unwrap();
        event.recv_timeout(FIXTURE_WAIT).expect("read must have returned ERROR_IO_PENDING");
        assert!(weak.upgrade().is_some());
        assert!(matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)));
        ms.store(100, SeqCst);
        assert_eq!(query.wait(p), Answer::TimedOut);
        assert!(matches!(query.submit(), Err(Answer::Closed)));
        done.recv_timeout(FIXTURE_WAIT).expect("cancelled read was not reaped");
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn b2_cancel_pending_write_with_unreading_peer() {
        let (out, _peer) = named_pair(false).unwrap();
        let weak = Arc::downgrade(&out);
        let gate = Arc::new(Gate::new(0, fake_clock().0));
        let worker_gate = gate.clone();
        let (issued, pending) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let r = transfer(out, vec![0; 65_536].into_boxed_slice(), true, &worker_gate,
                || issued.send(()).unwrap());
            let _ = done.send(r);
        });
        pending.recv_timeout(FIXTURE_WAIT).expect("write must have returned ERROR_IO_PENDING");
        gate.close();
        assert_eq!(finished.recv_timeout(FIXTURE_WAIT).unwrap().unwrap(), Transfer::Stopped);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn b2_delivers_exact_frame_then_stops() {
        let (out, peer_r) = named_pair(false).unwrap();
        let (inp, peer_w) = named_pair(true).unwrap();
        let (tx, _event) = mpsc::channel();
        let (q, done) = launch_fixture_worker(out, inp, fake_clock().0, tx).unwrap();
        let p = q.submit().unwrap();
        let (peer_tx, peer_done) = mpsc::channel();
        thread::spawn(move || {
            let mut request = [0; std::mem::size_of::<Frame>()];
            File::from(peer_r).read_exact(&mut request).unwrap();
            assert_eq!(request, frame(42, 0, 0));
            File::from(peer_w).write_all(&frame(42, 0, 1)).unwrap();
            peer_tx.send(()).unwrap();
        });
        peer_done.recv_timeout(FIXTURE_WAIT).unwrap();
        let answer = p.rx.recv_timeout(FIXTURE_WAIT).unwrap();
        assert_eq!(q.gate.accept(p.serial, p.cutoff, answer), Answer::Verified);
        q.gate.close();
        done.recv_timeout(FIXTURE_WAIT).unwrap();
    }

    #[test]
    fn b2_drop_cannot_free_uncertain_operation() {
        let (pipe, _peer) = named_pair(true).unwrap();
        let weak = Arc::downgrade(&pipe);
        let mut flight = Flight::new(pipe, Box::new([0; 8])).unwrap();
        // Fake uncertain kernel state, with no API actually using these pointers.
        flight.pending = true;
        assert!(flight.take_if_settled().is_none());
        assert!(weak.upgrade().is_some());
        // No I/O was issued by this fake; allow ordinary destruction now.
        flight.pending = false;
        drop(flight);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn b2_retains_after_cancel_request_and_late_success_cannot_publish() {
        #[derive(Default)]
        struct Fake { cancel_calls: u8, polls: u8, pauses: u8 }
        for cancel_result in [Ok(()), Err(windows_sys::Win32::Foundation::ERROR_NOT_FOUND)] {
            let (q, rx) = Query::channel(fake_clock().0);
            let pending = q.submit().unwrap();
            let (_frame, reply) = rx.try_recv().unwrap();
            let gate = q.gate.clone();
            let (retained, observed) = mpsc::channel();
            let (resume, parked) = mpsc::channel();
            let (done, ended) = mpsc::channel();
            q.gate.close();
            thread::spawn(move || {
                let mut f = Fake::default();
                let late = wait_pending(&mut f, || gate.closed(), |s| {
                    s.cancel_calls += 1;
                    let _ = cancel_result; // neither value permits freeing the operation
                }, |s| {
                    s.polls += 1;
                    (s.polls == 3).then(|| frame(42, 0, 1))
                }, |s| {
                    s.pauses += 1;
                    if s.pauses == 1 {
                        retained.send(()).unwrap();
                        parked.recv_timeout(FIXTURE_WAIT).unwrap();
                    }
                });
                assert_eq!((f.cancel_calls, f.pauses), (1, 2));
                assert_eq!(late, frame(42, 0, 1));
                if !gate.closed() { let _ = reply.try_send(Some(late)); }
                done.send(()).unwrap();
            });
            observed.recv_timeout(FIXTURE_WAIT).unwrap();
            assert_eq!(q.wait(pending), Answer::Closed);
            assert!(matches!(ended.try_recv(), Err(mpsc::TryRecvError::Empty)));
            resume.send(()).unwrap();
            ended.recv_timeout(FIXTURE_WAIT).unwrap();
            assert!(matches!(q.submit(), Err(Answer::Closed)));
        }
    }

    #[test]
    fn b2_native_short_and_oversize_messages_are_rejected() {
        for (size, overflow) in [(1, false), (65, true)] {
            let (input, peer) = named_pair(true).unwrap();
            File::from(peer).write_all(&vec![7; size]).unwrap();
            let g = Gate::new(0, fake_clock().0);
            let actual = transfer(input, Box::new([0; 16]), false, &g, || {});
            if overflow {
                assert_eq!(actual.unwrap_err().raw_os_error(), Some(ERROR_MORE_DATA as i32));
            } else {
                assert_eq!(actual.unwrap(), Transfer::Rejected);
            }
        }
    }

    #[test]
    fn b2_w1_peer_handles_pass_only_by_explicit_list() {
        let (input, input_child) = named_pair(false).unwrap();
        let (output, output_child) = named_pair(true).unwrap();
        let (stdin_r, stdin_w) = super::super::pipe().unwrap();
        let (stdout_r, stdout_w) = super::super::pipe().unwrap();
        let (diag_r, diag_w) = super::super::pipe().unwrap();
        let decoy = super::super::copy_inheritable(&stdin_w).unwrap();
        let originals = [stdin_r, stdout_w, diag_w, output_child, input_child];
        for item in &originals {
            let mut flags = 0;
            check(unsafe { super::super::GetHandleInformation(item.as_raw_handle(), &mut flags) }).unwrap();
            assert_eq!(flags & super::super::HANDLE_FLAG_INHERIT, 0);
        }
        let copies = originals.iter().map(super::super::copy_inheritable).collect::<io::Result<Vec<_>>>().unwrap();
        let handles: Vec<_> = copies.iter().map(AsRawHandle::as_raw_handle).collect();
        let child = super::super::launch_fake(&handles, decoy.as_raw_handle()).unwrap();
        drop((copies, originals, decoy));
        let gate = Arc::new(Gate::new(0, fake_clock().0));
        let worker_gate = gate.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let r = (|| -> io::Result<Transfer> {
                if transfer(input, Box::new([17]), true, &worker_gate, || {})? != Transfer::Data(vec![17]) {
                    return Err(io::Error::other("fixture request not delivered"));
                }
                transfer(output, Box::new([0]), false, &worker_gate, || {})
            })();
            let _ = tx.send(r);
        });
        let result = rx.recv_timeout(FIXTURE_WAIT);
        gate.close();
        assert_eq!(result.unwrap().unwrap(), Transfer::Data(vec![29]));
        drop(stdin_w);
        assert_eq!(child.finished().unwrap(), 0);
        let _ = super::super::read_finished(stdout_r).unwrap();
        let _ = super::super::read_finished(diag_r).unwrap();
    }
}
