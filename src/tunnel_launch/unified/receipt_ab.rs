//! Test-only Windows launch and bounded private-query fixtures. Never referenced by Native.
use super::*;
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    mem::{size_of, size_of_val},
    os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
    ptr::{null, null_mut},
    sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}},
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, HANDLE_FLAG_INHERIT,
        GetHandleInformation, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
        ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED},
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Pipes::{CreatePipe, PeekNamedPipe},
        Threading::{CreateProcessW, CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
            GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
            STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject},
    },
};

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}
fn own(h: HANDLE) -> io::Result<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
    // This is called only for new, uniquely owned handles.
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut input, mut output) = (null_mut(), null_mut());
    // Null SECURITY_ATTRIBUTES makes both original ends non-inheritable.
    check(unsafe { CreatePipe(&mut input, &mut output, null(), 0) })?;
    Ok((own(input)?, own(output)?))
}
fn copy_inheritable(handle: &OwnedHandle) -> io::Result<OwnedHandle> {
    let mut copy = null_mut();
    let parent = unsafe { GetCurrentProcess() };
    check(unsafe {
        DuplicateHandle(parent, handle.as_raw_handle(), parent, &mut copy, 0, 1, DUPLICATE_SAME_ACCESS)
    })?;
    own(copy)
}
fn seal(handle: HANDLE) -> io::Result<()> {
    let mut flags = 0;
    check(unsafe { GetHandleInformation(handle, &mut flags) })?;
    if flags & HANDLE_FLAG_INHERIT == 0 { return Err(io::Error::other("missing inherited endpoint")); }
    check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) })?;
    check(unsafe { GetHandleInformation(handle, &mut flags) })?;
    if flags & HANDLE_FLAG_INHERIT != 0 { return Err(io::Error::other("endpoint still inheritable")); }
    Ok(())
}

#[repr(align(16))]
struct Aligned([u8;16]);
struct Attrs {
    raw: LPPROC_THREAD_ATTRIBUTE_LIST,
    _memory: Vec<Aligned>,
}
impl Attrs {
    fn new(handles: &[HANDLE]) -> io::Result<Self> {
        if !matches!(handles.len(), 3 | 5) || handles.iter().enumerate().any(|(i,h)|
            h.is_null() || *h == INVALID_HANDLE_VALUE || handles[..i].contains(h)) {
            return Err(io::Error::other("invalid fixture handle list"));
        }
        let mut size = 0;
        let probe = unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        if probe != 0 || size == 0 { return Err(io::Error::last_os_error()); }
        let mut memory: Vec<_> = (0..size.div_ceil(size_of::<Aligned>())).map(|_| Aligned([0;16])).collect();
        let raw = memory[0].0.as_mut_ptr().cast();
        check(unsafe { InitializeProcThreadAttributeList(raw, 1, 0, &mut size) })?;
        let this = Self { raw, _memory:memory };
        // In launch_fake, handles remains live through CreateProcess and drop of this list.
        check(unsafe { UpdateProcThreadAttribute(raw, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(), size_of_val(handles), null_mut(), null()) })?;
        Ok(this)
    }
}
impl Drop for Attrs {
    fn drop(&mut self) { unsafe { DeleteProcThreadAttributeList(self.raw) }; }
}

struct FakeProcess(OwnedHandle);
impl FakeProcess {
    fn finished(&self) -> io::Result<u32> {
        if unsafe { WaitForSingleObject(self.0.as_raw_handle(), 5_000) } != WAIT_OBJECT_0 {
            return Err(io::Error::other("fake Broker did not exit"));
        }
        let mut code = 0;
        check(unsafe { GetExitCodeProcess(self.0.as_raw_handle(), &mut code) })?;
        Ok(code)
    }
}
impl Drop for FakeProcess {
    fn drop(&mut self) {
        // Only this known synthetic test executable, never a PID lookup.
        let raw = self.0.as_raw_handle();
        if unsafe { WaitForSingleObject(raw, 0) } != WAIT_OBJECT_0 {
            unsafe { TerminateProcess(raw, 1); WaitForSingleObject(raw, 1_000); }
        }
    }
}

fn launch_fake(handles: &[HANDLE], sentinel: HANDLE) -> io::Result<FakeProcess> {
    let exe = std::env::current_exe()?;
    let test_path = module_path!().split_once("::").unwrap().1;
    let exe_wide: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    let mut line: Vec<_> = OsStr::new(&format!("\"{}\" --exact {test_path}::receipt_ab_fake_broker_child --ignored --nocapture --test-threads=1",
        exe.display())).encode_wide().chain([0]).collect();
    let root = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?;
    let mut vars = vec![format!("SORA_RECEIPT_AB_SENTINEL={}", sentinel as usize),
        "SORA_RECEIPT_AB_CHILD=explicit-handle-fixture-v1".to_string()];
    if handles.len() == 5 {
        vars.push(format!("SORA_RECEIPT_AB_IN={}", handles[4] as usize));
        vars.push(format!("SORA_RECEIPT_AB_OUT={}", handles[3] as usize));
    }
    vars.sort_unstable(); // UTF-16 environment entries, no product settings/credentials.
    let mut env: Vec<u16> = vars.iter().flat_map(|entry| entry.encode_utf16().chain([0])).collect();
    env.extend("SystemRoot=".encode_utf16().chain(root.encode_wide()).chain([0,0]));
    let attrs = Attrs::new(handles)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb:size_of::<STARTUPINFOEXW>() as u32,
            dwFlags:STARTF_USESTDHANDLES,
            hStdInput:handles[0], hStdOutput:handles[1], hStdError:handles[2],
            ..Default::default()
        },
        lpAttributeList:attrs.raw,
    };
    let mut info = PROCESS_INFORMATION::default();
    check(unsafe { CreateProcessW(exe_wide.as_ptr(), line.as_mut_ptr(), null(), null(), 1,
        CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
        env.as_ptr().cast(), null(), &startup.StartupInfo, &mut info) })?;
    let child = FakeProcess(own(info.hProcess)?);
    drop(own(info.hThread)?);
    Ok(child)
}

fn raw_env(key: &str) -> Option<HANDLE> {
    std::env::var(key).ok().map(|v| v.parse::<usize>().unwrap() as HANDLE)
}

#[test]
#[ignore = "private fake child: launched only by the explicit-handle parent test"]
fn receipt_ab_fake_broker_child() {
    let name=format!("{}::receipt_ab_fake_broker_child", module_path!().split_once("::").unwrap().1);
    let mut args=std::env::args_os();
    // A broad repository --ignored run has no exact private child invocation.
    if !args.any(|arg| arg=="--exact") || args.next().as_deref()!=Some(OsStr::new(&name))
        || std::env::var("SORA_RECEIPT_AB_CHILD").as_deref()!=Ok("explicit-handle-fixture-v1") {
        return;
    }
    let sentinel = raw_env("SORA_RECEIPT_AB_SENTINEL").expect("fixture sentinel");
    let mut flags = 0;
    assert!(unsafe { GetHandleInformation(sentinel,&mut flags) } == 0 || flags & HANDLE_FLAG_INHERIT == 0);
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        seal(unsafe { GetStdHandle(id) }).unwrap();
    }
    let mut proof = match (raw_env("SORA_RECEIPT_AB_IN"), raw_env("SORA_RECEIPT_AB_OUT")) {
        (None,None) => None,
        (Some(input),Some(output)) => {
            seal(input).unwrap();
            seal(output).unwrap();
            // These are the exact two child endpoints supplied by the private fixture.
            Some((File::from(own(input).unwrap()), File::from(own(output).unwrap())))
        }
        _ => panic!("partial attestation endpoints"),
    };
    println!("SYNTHETIC-READY");
    eprintln!("SYNTHETIC-DIAGNOSTIC");
    if let Some((input,output)) = proof.as_mut() {
        let mut byte = [0];
        input.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [17]);
        output.write_all(&[29]).unwrap();
    }
    drop(proof); // proof EOF is independent of the stop signal.
    let mut byte = [0];
    assert_eq!(io::stdin().read(&mut byte).unwrap(), 0);
    println!("SYNTHETIC-STOPPED");
}

// A missing EOF is a failed fixture, not an unbounded wait. No other
// thread reads these synthetic pipe endpoints.
fn read_finished(handle: OwnedHandle) -> io::Result<Vec<u8>> {
    let mut file=File::from(handle);
    let cutoff=Instant::now()+Duration::from_secs(5);
    let mut content=Vec::new();
    let mut buf=[0;512];
    loop {
        let mut available=0;
        let ok=unsafe { PeekNamedPipe(file.as_raw_handle(),null_mut(),0,null_mut(),&mut available,null_mut()) };
        if ok==0 {
            let error=io::Error::last_os_error();
            if matches!(error.raw_os_error().map(|e|e as u32),Some(ERROR_BROKEN_PIPE|ERROR_PIPE_NOT_CONNECTED)) {
                return Ok(content);
            }
            return Err(error);
        }
        if Instant::now()>=cutoff {return Err(io::Error::other("fixture output/EOF not confirmed"));}
        if available==0 { thread::sleep(Duration::from_millis(1)); continue; }
        let n=(available as usize).min(buf.len());
        file.read_exact(&mut buf[..n])?;
        content.extend_from_slice(&buf[..n]);
        if content.len()>4096 {return Err(io::Error::other("fixture output limit"));}
    }
}

#[test]
fn receipt_ab_windows_uses_explicit_broker_handoffs_only() {
    for on in [false,true] {
        let (stdin_recv, stdin_send) = pipe().unwrap();
        let (ready_recv, ready_send) = pipe().unwrap();
        let (diag_recv, diag_send) = pipe().unwrap();
        let (request_recv, request_send) = pipe().unwrap();
        let (answer_recv, answer_send) = pipe().unwrap();
        // The omitted sentinel is deliberately inheritable during creation.
        let sentinel = copy_inheritable(&stdin_send).unwrap();
        let originals = [stdin_recv, ready_send, diag_send];
        let mut copies = originals.iter().map(copy_inheritable)
            .collect::<io::Result<Vec<_>>>().unwrap();
        if on { copies.push(copy_inheritable(&request_send).unwrap()); copies.push(copy_inheritable(&answer_recv).unwrap()); }
        let handles: Vec<_> = copies.iter().map(AsRawHandle::as_raw_handle).collect();
        assert!(Attrs::new(&[handles[0],handles[0],handles[2]]).is_err());
        let child = launch_fake(&handles, sentinel.as_raw_handle()).unwrap();
        drop(copies);
        drop(originals);
        drop(sentinel);
        drop((request_send, answer_recv));
        if on { File::from(answer_send).write_all(&[17]).unwrap(); } else { drop(answer_send); }
        let response = read_finished(request_recv).unwrap();
        assert_eq!(response, if on { vec![29] } else { vec![] });
        // The control endpoints have closed; stop-stdin is still open.
        assert_eq!(unsafe { WaitForSingleObject(child.0.as_raw_handle(),0) },WAIT_TIMEOUT);
        drop(stdin_send);
        assert_eq!(child.finished().unwrap(), 0);
        let ready = String::from_utf8(read_finished(ready_recv).unwrap()).unwrap();
        let diag = String::from_utf8(read_finished(diag_recv).unwrap()).unwrap();
        assert_eq!(ready.matches("SYNTHETIC-READY").count(), 1);
        assert_eq!(ready.matches("SYNTHETIC-STOPPED").count(), 1);
        assert!(!ready.contains("SYNTHETIC-DIAGNOSTIC"));
        assert!(diag.contains("SYNTHETIC-DIAGNOSTIC"));
        assert!(!diag.contains("SYNTHETIC-READY"));
    }
}

const QUERY_LIMIT: Duration = Duration::from_millis(100);
type Frame = [u8;17];
fn frame(epoch: u64, serial: u64, code: u8) -> Frame {
    let mut bytes = [0;17];
    bytes[..8].copy_from_slice(&epoch.to_le_bytes());
    bytes[8..16].copy_from_slice(&serial.to_le_bytes());
    bytes[16] = code;
    bytes
}

#[derive(Debug, PartialEq, Eq)]
enum Qualification { Verified, Busy, TimedOut, Closed, Invalid }

// The caller and worker each hold a reference to this permit. A timeout
// releases the caller, but cannot make the worker's outstanding I/O idle.
struct Reservation(Arc<AtomicBool>);
impl Drop for Reservation {
    fn drop(&mut self) { self.0.store(false,Ordering::Release); }
}
struct PendingQuery {
    serial:u64,
    cutoff:Instant,
    response:mpsc::Receiver<Vec<u8>>,
    _reservation:Arc<Reservation>,
}
type Work = (Frame,mpsc::SyncSender<Vec<u8>>,Arc<Reservation>);

struct Query {
    epoch:u64,
    next:std::sync::atomic::AtomicU64,
    occupied:Arc<AtomicBool>,
    cancelled:Arc<AtomicBool>,
    to_worker:mpsc::SyncSender<Work>,
    busy:AtomicUsize,
    timed_out:AtomicUsize,
}

impl Query {
    fn new(epoch:u64) -> (Self,mpsc::Receiver<Work>) {
        // Exactly one handoff slot. It admits the sole reservation even
        // between recv_timeout calls; it cannot queue a second request.
        let (to_worker, worker) = mpsc::sync_channel(1);
        (Self { epoch,next:0.into(),occupied:Arc::default(),cancelled:Arc::default(),to_worker,
            busy:0.into(),timed_out:0.into() },worker)
    }

    fn spawn(epoch:u64, responder:impl FnMut(Frame)->Option<Vec<u8>> + Send + 'static)
        -> (Self,mpsc::Receiver<()>)
    {
        let (query,worker)=Self::new(epoch);
        let done=query.start(worker,responder);
        (query,done)
    }

    fn start(&self, worker:mpsc::Receiver<Work>, mut responder:impl FnMut(Frame)->Option<Vec<u8>> + Send + 'static)
        -> mpsc::Receiver<()>
    {
        let worker_stop = self.cancelled.clone();
        let (exit_tx, exit_rx) = mpsc::channel();
        thread::Builder::new().name("receipt-ab-fake-attestation".into()).spawn(move || {
            while !worker_stop.load(Ordering::Acquire) {
                let (request, reply, reservation) = match worker.recv_timeout(Duration::from_millis(4)) {
                    Ok(input) => input,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if worker_stop.load(Ordering::Acquire) { break; }
                let answer=responder(request);
                // Release the worker's permit before publishing the response.
                // The caller still holds the same permit while validating it.
                drop(reservation);
                if let Some(answer) = answer {
                    if !worker_stop.load(Ordering::Acquire) { let _=reply.try_send(answer); }
                } else { break; }
            }
            drop(worker); // Also drops an unstarted request and its permit.
            let _=exit_tx.send(());
        }).unwrap(); // Dropping JoinHandle detaches; never on supervisor stop path.
        exit_rx
    }

    fn cancelled(&self) -> bool { self.cancelled.load(Ordering::Acquire) }
    fn close(&self) { self.cancelled.store(true,Ordering::Release); }
    fn wait_loss(&self) -> Qualification {
        self.timed_out.fetch_add(1,Ordering::Relaxed);
        Qualification::TimedOut
    }
    fn busy_loss(&self) -> Qualification {
        self.busy.fetch_add(1,Ordering::Relaxed);
        Qualification::Busy
    }
    fn submit(&self) -> Result<PendingQuery,Qualification> {
        let cutoff=Instant::now()+QUERY_LIMIT;
        if self.cancelled() { return Err(Qualification::Closed); }
        if self.occupied.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err() {
            return Err(if self.cancelled() {Qualification::Closed} else {self.busy_loss()});
        }
        let reservation=Arc::new(Reservation(self.occupied.clone()));
        if self.cancelled() { return Err(Qualification::Closed); }
        // No wrap or re-use within the one launch.
        let Ok(serial) = self.next.try_update(Ordering::Relaxed,Ordering::Relaxed,|n| n.checked_add(1))
            else { return Err(Qualification::Invalid); };
        let outgoing = frame(self.epoch,serial,0);
        let (reply, response) = mpsc::sync_channel(1);
        match self.to_worker.try_send((outgoing,reply,reservation.clone())) {
            Ok(()) => Ok(PendingQuery {serial,cutoff,response,_reservation:reservation}),
            // Full with a newly acquired sole permit would violate the invariant,
            // not indicate legitimate occupancy.
            Err(mpsc::TrySendError::Full(_)) => Err(Qualification::Invalid),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(Qualification::Closed),
        }
    }

    fn attest(&self) -> Qualification {
        match self.submit() { Ok(pending)=>self.wait(pending), Err(reason)=>reason }
    }

    fn wait(&self,pending:PendingQuery) -> Qualification {
        loop {
            if self.cancelled() { return Qualification::Closed; }
            let remaining = pending.cutoff.saturating_duration_since(Instant::now());
            if remaining.is_zero() { return self.wait_loss(); }
            // Interruptible independently of the worker and its reply I/O.
            match pending.response.recv_timeout(remaining.min(Duration::from_millis(4))) {
                Ok(bytes) if self.cancelled() => { drop(bytes); return Qualification::Closed; }
                Ok(_) if Instant::now() >= pending.cutoff => return self.wait_loss(),
                Ok(bytes) if bytes.as_slice() == frame(self.epoch,pending.serial,1) => return Qualification::Verified,
                Ok(_) => return Qualification::Invalid,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Qualification::Closed,
            }
        }
    }
}

#[test]
fn receipt_ab_idle_request_can_enter_before_worker_receives() {
    let (q,receiver)=Query::new(12);
    // No receiver thread is running at all. No sleep or retry can mask a
    // missed rendezvous. This is the exact submit used by attest().
    let first=q.submit().expect("idle request rejected without a waiting receiver");
    assert_eq!(q.busy.load(Ordering::Relaxed),0);
    let Err(second)=q.submit() else { panic!("accepted a second queued request"); };
    assert_eq!(second,Qualification::Busy);
    assert_eq!(q.busy.load(Ordering::Relaxed),1);
    let done=q.start(receiver,|mut bytes|{bytes[16]=1;Some(bytes.to_vec())});
    assert_eq!(q.wait(first),Qualification::Verified);
    assert_eq!(q.attest(),Qualification::Verified);
    assert_eq!(q.busy.load(Ordering::Relaxed),1);
    q.close();
    done.recv_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn receipt_ab_worker_handles_valid_malformed_stale_and_disconnected_answers() {
    for (worker,want) in [(0,Qualification::Verified),(1,Qualification::Invalid),
        (2,Qualification::Invalid),(3,Qualification::Closed)] {
        // One input, then response mode is chosen strictly by the fixture.
        let (q, done)=Query::spawn(12,move|mut request| {
            request[16]=1;
            match worker {
                0=>Some(request.to_vec()),
                1=>{request[0]^=1; Some(request.to_vec())}
                2=>Some(request[..16].to_vec()),
                _=>None,
            }
        });
        assert_eq!(q.attest(),want);
        assert_eq!(q.busy.load(Ordering::Relaxed),0);
        assert!(!q.cancelled(),"proof disconnect is not the stop signal");
        drop(q);
        done.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

struct ProofSession { base:Fake, query:Arc<Query> }
impl Session for ProofSession {
    fn cancelled(&self)->bool { self.base.cancelled() }
    fn spawn_broker(&mut self)->Result<ExpectedBroker,Hold> { self.base.spawn_broker() }
    fn await_app(&mut self,t:Instant)->Result<(),Hold> { self.base.await_app(t) }
    fn verify(&mut self,p:ExpectedBroker,t:Instant)->Result<(),Hold> { self.base.verify(p,t) }
    fn spawn_client(&mut self,p:ExpectedBroker)->Result<(),Hold> { self.base.spawn_client(p) }
    fn monitor(&mut self)->Result<End,Hold> { self.base.monitor() }
    fn close_broker_input(&mut self) {
        self.query.close(); // a store, independent of the worker's response or its lock
        self.base.close_broker_input();
    }
    fn stop_client(&mut self,ctrl:bool)->Result<(),Hold> { self.base.stop_client(ctrl) }
    fn stopped(&mut self,t:Instant)->Result<(),Hold> { self.base.stopped(t) }
}

#[test]
fn receipt_ab_worker_timeout_late_response_and_stop_while_parked() {
    for early_stop in [false,true] {
        let (entered, entered_rx)=mpsc::channel();
        let (release, release_rx)=mpsc::channel();
        let (q, done)=Query::spawn(81,move |mut request| {
            let _=entered.send(());
            // A separate thread actually waits on fake I/O until the test releases it.
            if release_rx.recv_timeout(Duration::from_secs(10)).is_err() { return None; }
            request[16]=1;
            Some(request.to_vec())
        });
        let query=Arc::new(q);
        let caller=query.clone();
        let result=thread::spawn(move||caller.attest());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(query.attest(),Qualification::Busy);
        assert_eq!(query.busy.load(Ordering::Relaxed),1);
        if !early_stop {
            assert_eq!(result.join().unwrap(),Qualification::TimedOut);
            assert_eq!(query.timed_out.load(Ordering::Relaxed),1);
            // The caller timed out, but its first responder is still parked.
            assert_eq!(query.attest(),Qualification::Busy);
            assert_eq!(query.busy.load(Ordering::Relaxed),2);
        } else {
            assert_eq!(STOP_BUDGET,Duration::from_secs(30));
            let mut session=ProofSession { base:Fake::default(),query:query.clone() };
            let stop=Instant::now();
            assert!(matches!(supervise(&mut session,&mut |_| {}), Ok(0)));
            assert!(stop.elapsed()<Duration::from_secs(2));
            assert_eq!(session.base.events,["broker","app","pipe","client","observe","eof","grace","stopped"]);
            // If the whole test thread was descheduled past the query deadline,
            // unconfirmed is still safe, and the parked worker remains isolated.
            assert!(matches!(result.join().unwrap(),Qualification::Closed|Qualification::TimedOut));
            assert_eq!(query.attest(),Qualification::Closed);
        }
        assert!(matches!(done.try_recv(),Err(mpsc::TryRecvError::Empty)));
        query.close();
        release.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(query.attest(),Qualification::Closed);
    }
}


#[cfg(test)]
#[path = "receipt_b2.rs"]
mod receipt_b2;
