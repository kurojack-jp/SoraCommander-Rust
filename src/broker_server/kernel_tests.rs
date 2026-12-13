use super::*;
use crate::{
    broker_link::{BrokerLink, DeadlineConnection, PipeBackend, PipeError},
    broker_policy::BrokerPolicy,
    broker_runner::tests::{fixture, native_tests::{FIXTURE_ARGS, fixture_runner}, row},
    broker_server::tests::{fixture_service, read_calls, read_result},
    broker_wire::{MAX_REPLY, Observation, PreparedCall, ReadCall, decode_frame, encode_frame,
        effect_plan::{CommandSubmit, CommandWait, EffectPlan, EffectRequest}, fs_plan::{FsPlan, FsRequest},
        text_review::{SourceAction, SourcePlan, synthetic_edit_plan}},
    launch_ledger::LEDGER_NAME,
    owner_review::{DialogDecision, DialogError, DialogInput, OwnerDialog, OwnerReview},
    read_files::CommandRoots,
    windows_broker_pipe::{Gate, WindowsPipeBackend, WindowsPipeConnection, wait_millis},
};
use serde_json::json;
use std::{sync::{Condvar, atomic::AtomicUsize}, time::SystemTime};
use windows_sys::Win32::{
    // While a running server holds all four allowed instances, a duplicate
    // server's first create returns ERROR_PIPE_BUSY (231): the instance limit
    // is hit before the first-instance flag. Measured natively on 2026-12-02.
    Foundation::{ERROR_PIPE_BUSY, GetHandleInformation, HANDLE_FLAG_INHERIT},
    Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT},
    },
    System::Pipes::WaitNamedPipeW,
};

const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
#[ignore = "uses an isolated synthetic named pipe and one child of this test executable; no Broker"]
fn window_action_kernel_client_handle_tracks_just_the_connecting_process() {
    use std::{os::windows::process::CommandExt,process::{Command,Stdio}};
    use windows_sys::Win32::{Foundation::{WAIT_OBJECT_0,WAIT_TIMEOUT},System::Threading::{GetProcessId,WaitForSingleObject}};
    const ENV:&str="SORA_SYNTHETIC_WINDOW_ACTION_PIPE_TEST";
    let owner=local_owner_evidence().expect("active Owner");
    let end=Instant::now()+TIMEOUT;
    if let Ok(name)=std::env::var(ENV) {
        let prefix=format!("{}-RustFixture-",owner.pipe_name());
        let tail=name.strip_prefix(&prefix).filter(|t|!t.is_empty() && t.bytes().all(|b|b.is_ascii_digit()||b==b'-'));
        assert!(tail.is_some(),"unexpected synthetic pipe name");
        static GATE:Gate=Gate::for_test();
        let mut client=FixtureBackend::ordinary(name,&GATE).open(end).unwrap();
        send(&mut client,b"A");
        let mut message=[0];
        assert_eq!(client.read(&mut message,end),Ok(1));
        assert_eq!(message,*b"Z");
        return;
    }
    let name=fixture_name(&owner);
    let server=Arc::new(create_pipe(&name,&owner,true).unwrap());
    let test="broker_server::windows::kernel_tests::window_action_kernel_client_handle_tracks_just_the_connecting_process";
    let mut child=Command::new(std::env::current_exe().unwrap()).args(["--ignored","--exact",test])
        .env(ENV,&name).creation_flags(0x0800_0000).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let stop=AtomicBool::new(false);
    transfer(&server,&stop,Some(end),Transfer::Connect,None).unwrap();
    let mut buf=[0];
    read_exact(&server,&stop,end,&mut buf,None).unwrap();
    assert_eq!(buf,*b"A");
    assert!(verify_client(server.as_raw_handle(),&owner).is_some());
    let h=hold_window_action_client(server.as_raw_handle()).unwrap();
    assert_eq!(unsafe{GetProcessId(h.as_raw_handle())},child.id());
    assert_eq!(unsafe{WaitForSingleObject(h.as_raw_handle(),0)},WAIT_TIMEOUT);
    transfer(&server,&stop,Some(end),Transfer::Write(b"Z"),None).unwrap();
    assert_eq!(unsafe{WaitForSingleObject(h.as_raw_handle(),5000)},WAIT_OBJECT_0);
    assert!(child.wait().unwrap().success());
}

const CALL_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Default)]
pub(super) struct Counters {
    pub(super) body_reads: AtomicUsize,
    pub(super) dispatches: AtomicUsize,
    /// Body reads that went pending on this server only.
    pub(super) pending_body_reads: AtomicUsize,
}

struct FixtureBackend {
    name: String,
    gate: &'static Gate,
    meeting: Option<Arc<Meeting>>,
}

impl FixtureBackend {
    // Each test passes its own gate. The process-wide PIPE_GATE refuses at once
    // while a parallel test holds it, which made these tests fail only in the full run.
    fn ordinary(name: String, gate: &'static Gate) -> Self { Self { name, gate, meeting: None } }

    fn open(&self, deadline: Instant) -> Result<WindowsPipeConnection, PipeError> {
        let lease = self.gate.acquire()?;
        let wide = self.name.encode_utf16().chain([0]).collect::<Vec<_>>();
        let result = match WindowsPipeBackend::open(&wide) {
            Err(ERROR_PIPE_BUSY) => {
                let millis = wait_millis(deadline).ok_or(PipeError::Unavailable)?;
                // SAFETY: the synthetic local name is terminated and owned throughout the wait.
                if unsafe { WaitNamedPipeW(wide.as_ptr(), millis) } == 0 {
                    panic!("PIPE_FIXTURE_WAIT_WIN32_{}", last_error());
                }
                WindowsPipeBackend::open(&wide)
            }
            result => result,
        };
        let handle = result.unwrap_or_else(|error| panic!("PIPE_FIXTURE_OPEN_WIN32_{error}"));
        Ok(WindowsPipeConnection { handle: Some(handle), lease })
    }
}

impl PipeBackend for FixtureBackend {
    type Connection = WindowsPipeConnection;

    fn now(&self) -> Instant { Instant::now() }

    fn current_owner(&mut self, _deadline: Instant) -> Result<OwnerEvidence, PipeError> {
        local_owner_evidence()
    }

    fn connect(&mut self, name: &str, deadline: Instant) -> Result<Self::Connection, PipeError> {
        let owner = local_owner_evidence()?;
        if name != owner.pipe_name() || !self.name.starts_with(&format!("{name}-RustFixture-")) {
            return Err(PipeError::Unavailable);
        }
        let connection = self.open(deadline)?;
        if let Some(meeting) = &self.meeting {
            let mut connected = meeting.connected.lock().unwrap();
            *connected += 1;
            meeting.ready.notify_all();
            let (connected, _) = meeting.ready.wait_timeout_while(connected,
                deadline.saturating_duration_since(Instant::now()), |connected| *connected < 4).unwrap();
            if *connected < 4 { return Err(PipeError::Unavailable); }
        }
        Ok(connection)
    }
}

#[derive(Default)]
struct Meeting {
    connected: Mutex<usize>,
    ready: Condvar,
}

// Parallel tests can read the same clock value (Windows ticks are 100 ns), so a per-process
// sequence keeps each fixture pipe name unique; a duplicate name makes CreatePipe fail with 5.
static FIXTURE_SEQ: AtomicUsize = AtomicUsize::new(0);

fn fixture_name(owner: &OwnerEvidence) -> String {
    let n = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
    let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-RustFixture-{}-{n}-{seq}", owner.pipe_name(), std::process::id())
}

fn assert_security(handle: &OwnedHandle, owner: &OwnerEvidence) {
    let handle = handle.as_raw_handle();
    let mut flags = 0;
    // SAFETY: the live server handle and writable flags output are valid for this query.
    assert!(unsafe { GetHandleInformation(handle, &mut flags) } != 0, "PIPE_HANDLE_FLAGS");
    assert_eq!(flags & HANDLE_FLAG_INHERIT, 0, "PIPE_HANDLE_INHERITANCE");
    let mut descriptor = null_mut();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    // SAFETY: valid server handle and descriptor output; other outputs are optional.
    let code = unsafe {
        GetSecurityInfo(handle, SE_KERNEL_OBJECT, info, null_mut(), null_mut(), null_mut(),
                        null_mut(), &mut descriptor)
    };
    assert_eq!(code, 0, "PIPE_SECURITY_READ_WIN32");
    assert!(!descriptor.is_null(), "PIPE_SECURITY_DESCRIPTOR");
    let descriptor = Descriptor(descriptor);
    let mut text = null_mut();
    let mut len = 0;
    // SAFETY: the live security descriptor and two writable outputs remain valid for conversion.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor.0, SDDL_REVISION_1, info, &mut text, &mut len)
    };
    assert!(ok != 0 && !text.is_null() && len != 0, "PIPE_SECURITY_SDDL_WIN32_{}", last_error());
    let _free = Descriptor(text.cast());
    // SAFETY: successful conversion returns a UTF-16 buffer of the reported size.
    let raw = unsafe { std::slice::from_raw_parts(text, len as usize) };
    let sid = &owner.sid;
    // Windows can map generic all access to its file-object all-access mask.
    let matches = ["GA", "FA"].into_iter().any(|rights| {
        let sddl = format!("O:{sid}D:P(A;;{rights};;;{sid})(A;;{rights};;;SY)");
        raw.iter().copied().take_while(|unit| *unit != 0).eq(sddl.encode_utf16())
    });
    assert!(matches, "PIPE_SECURITY_OWNER_OR_DACL_MISMATCH");
}

fn send(client: &mut WindowsPipeConnection, bytes: &[u8]) {
    assert_eq!(client.write(bytes, Instant::now() + TIMEOUT), Ok(bytes.len()), "PIPE_FIXTURE_WRITE");
}

fn assert_closed(client: &mut WindowsPipeConnection) {
    let deadline = Instant::now() + TIMEOUT;
    assert_eq!(client.read(&mut [0], deadline), Err(PipeError::Unavailable), "PIPE_FIXTURE_UNEXPECTED_REPLY");
    assert!(Instant::now() < deadline, "PIPE_FIXTURE_NO_DISCONNECT");
}

fn receive(client: &mut WindowsPipeConnection) -> Result<Vec<u8>, PipeError> {
    fn fill(client: &mut WindowsPipeConnection, mut bytes: &mut [u8], deadline: Instant) -> Result<(), PipeError> {
        while !bytes.is_empty() {
            let count = client.read(bytes, deadline)?;
            bytes = &mut bytes[count..];
        }
        Ok(())
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut header = [0; 4];
    fill(client, &mut header, deadline)?;
    let size = body_len(header).ok_or(PipeError::Unavailable)?;
    let mut frame = vec![0; size + 4];
    frame[..4].copy_from_slice(&header);
    fill(client, &mut frame[4..], deadline)?;
    Ok(frame)
}

fn wait_for_count(counter: &AtomicUsize, expected: usize) {
    let deadline = Instant::now() + TIMEOUT;
    while counter.load(Ordering::Acquire) < expected {
        assert!(Instant::now() < deadline, "PIPE_FIXTURE_PROGRESS_DEADLINE");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn server_dispatch_accepts_only_the_concrete_service() {
    // A bare reference pins non-generic dispatch; no alternate backend can be injected.
    let _ = serve_one;
    let _: fn(
        &Arc<OwnedHandle>, &OwnerEvidence, &AtomicBool, &SessionWatch, Duration, &BrokerService, Option<&Counters>,
    ) -> Result<(), IoError> = serve_one;
    let _: fn(fn(SessionWatch) -> Result<BrokerService, ServerError>) -> Result<BrokerServer, ServerError> = BrokerServer::start;
}

#[test]
fn session_change_suppresses_the_original_reply_and_keeps_its_call_spent() {
    let watch = SessionWatch::ready_for_test(7);
    let service = fixture_service(watch.clone());
    let exchange = watch.snapshot().and_then(ReviewBinding::new).unwrap();
    let request = encode_frame(&serde_json::json!({"v":1,"action":"status","call_id":CALL_ID,"arguments":{}}), MAX_REPLY).unwrap();
    let reply = service.dispatch(decode_request(&request).unwrap());
    assert_eq!(decode_frame(&reply, MAX_REPLY).unwrap()["result"]["status"], "OK");
    assert!(!reply_is_current(&exchange, || false));
    assert!(!reply_is_current(&exchange, || {
        watch.event_for_test(7, 7); // WTS_SESSION_LOCK
        watch.event_for_test(7, 8); // WTS_SESSION_UNLOCK
        true
    }));
    let fresh = watch.snapshot().and_then(ReviewBinding::new).unwrap();
    assert!(reply_is_current(&fresh, || true));
    assert!(!reply_is_current(&exchange, || panic!("a stale exchange must stop before a new presence check")));
    let replay = service.handle(&request);
    assert_eq!(decode_frame(&replay, MAX_REPLY).unwrap()["result"]["error"], "DuplicateBrokerCall");
}

#[test]
fn worker_health_keeps_native_failure_and_reports_listener_failure() {
    assert_eq!(ServerHealth::Running.with_listener(SessionHealth::Ready), ServerHealth::Running);
    assert_eq!(ServerHealth::worker_exit(Ok(())).with_listener(SessionHealth::Closed), ServerHealth::Stopped);
    let pipe_error = ServerError::PipeIo(123);
    let listener_error = SessionError::UnexpectedExit;
    let failed_listener = SessionHealth::Failed(listener_error);
    assert_eq!(ServerHealth::worker_exit(Err(pipe_error)).with_listener(failed_listener),
               ServerHealth::Failed(pipe_error));
    for worker in [ServerHealth::Running, ServerHealth::Stopped] {
        assert_eq!(worker.with_listener(failed_listener),
                   ServerHealth::Failed(ServerError::SessionListener(listener_error)));
    }
}

#[test]
#[ignore = "requires an isolated Windows kernel pipe and active unlocked session; run explicitly with the default permission profile"]
fn kernel_broker_server_security_exchange_refusals_and_shutdown() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let descriptor_name = fixture_name(&owner);
    let inspect = create_pipe(&descriptor_name, &owner, true).expect("PIPE_FIXTURE_DESCRIPTOR_CREATE");
    assert_security(&inspect, &owner);
    drop(inspect);

    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let read_deadline = Duration::from_secs(2);
    let build = |watch| Ok(fixture_service(watch));
    let mut server = BrokerServer::start_workers(&name, owner.clone(), read_deadline, build, Some(Arc::clone(&counters)))
        .expect("PIPE_FIXTURE_SERVER_CREATE");
    let watch = server.session_watch();
    assert!(watch.snapshot().is_some(), "PIPE_FIXTURE_LISTENER_READY");
    assert_eq!(server.health(), ServerHealth::Running, "PIPE_FIXTURE_RUNNING");
    let duplicate = BrokerServer::start_workers(&name, owner, read_deadline, build, None);
    assert!(matches!(duplicate, Err(ServerError::CreatePipe(ERROR_PIPE_BUSY))),
            "PIPE_FIXTURE_DUPLICATE: {:?}", duplicate.as_ref().err());

    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name.clone(), &GATE), TIMEOUT).unwrap();
    for (index, call) in read_calls().into_iter().enumerate() {
        let expected = read_result(&call);
        let call_id = format!("{index:032x}");
        let prepared = PreparedCall::new(&call_id, call).unwrap();
        assert_eq!(link.observe(prepared), Observation::Reply(expected), "PIPE_FIXTURE_ROUNDTRIP");
    }
    let backend = FixtureBackend::ordinary(name, &GATE);
    let expected = || Observation::Reply(read_result(&ReadCall::RequestStatus(CALL_ID)));
    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    let prepared = PreparedCall::new(CALL_ID, ReadCall::RequestStatus(CALL_ID)).unwrap();
    let observation = prepared.exchange_once(|frame| {
        send(&mut client, frame);
        let reply = receive(&mut client).expect("PIPE_FIXTURE_SINGLE_REPLY");
        // One extra byte ends the exchange. It cannot produce a second dispatch.
        send(&mut client, &frame[..1]);
        assert_closed(&mut client);
        Ok(reply)
    });
    assert_eq!(observation, expected(), "PIPE_FIXTURE_SINGLE_REPLY");
    drop(client);

    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    let prepared = PreparedCall::new("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", ReadCall::RequestStatus(CALL_ID)).unwrap();
    let observation = prepared.exchange_once(|frame| {
        send(&mut client, frame);
        let reply = receive(&mut client).expect("PIPE_FIXTURE_CLOSE_WAIT_REPLY");
        // Leave the connection open and idle. The server must disconnect within TIMEOUT.
        assert_closed(&mut client);
        Ok(reply)
    });
    assert_eq!(observation, expected(), "PIPE_FIXTURE_CLOSE_WAIT_REPLY");
    drop(client);
    let dispatched = read_calls().len() + 2;
    assert_eq!(counters.dispatches.load(Ordering::Acquire), dispatched);

    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    send(&mut client, &(MAX_REPLY as u32 + 1).to_le_bytes());
    assert_closed(&mut client);
    drop(client);

    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    send(&mut client, b"\x01\0\0\0{");
    assert_closed(&mut client);
    drop(client);

    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    send(&mut client, &[10, 0]);
    assert_closed(&mut client);
    drop(client);

    let body_reads = counters.body_reads.load(Ordering::Acquire);
    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    send(&mut client, b"\x14\0\0\0{");
    wait_for_count(&counters.body_reads, body_reads + 1);
    drop(client);
    let prepared = PreparedCall::new("cccccccccccccccccccccccccccccccc", ReadCall::RequestStatus(CALL_ID)).unwrap();
    assert_eq!(link.observe(prepared), expected(), "PIPE_FIXTURE_AFTER_DISCONNECT");
    assert_eq!(counters.dispatches.load(Ordering::Acquire), dispatched + 1);

    let mut client = backend.open(Instant::now() + TIMEOUT).unwrap();
    let pending_reads = counters.pending_body_reads.load(Ordering::Acquire);
    send(&mut client, &20u32.to_le_bytes());
    wait_for_count(&counters.pending_body_reads, pending_reads + 1);
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert_eq!(server.health(), ServerHealth::Stopped, "PIPE_FIXTURE_STOPPED");
    assert!(watch.snapshot().is_none(), "PIPE_FIXTURE_LISTENER_CLOSED");
    assert_closed(&mut client);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), dispatched + 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_command_submission_accepts_one_frame_and_refuses_wrong_image() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| Ok(fixture_service(watch)),
        Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();

    let folder = fixture();
    let different_image = folder.join("different-image.exe");
    std::fs::File::create_new(&different_image).expect("PIPE_FIXTURE_DIFFERENT_FILE");
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let cwd = folder.to_str().unwrap();
    let roots = CommandRoots::from_paths(&[cwd.to_owned()], &[]).unwrap();
    let id = "11111111111111111111111111111111";
    let command = || EffectPlan::prepare_submission(&roots, CALL_ID, CommandSubmit {
        executable: different_image.to_str().unwrap(), argv: &[], cwd,
        timeout: 5.0, output_limit: 8192, background: true, request_id: id,
    }).unwrap();

    // Exercise the production Win32 file-identity comparison on the isolated
    // endpoint. The test server is this process and opens no review window.
    let refused = command();
    let response = link.transfer_submission(&refused,
        |connection, deadline| connection.verify_server_executable(&different_image, deadline),
        || panic!("different server file identity reached first-write admission"));
    assert_eq!(refused.finish(Err(response.unwrap_err()))["status"], "UNAVAILABLE");
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 0);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 0);

    let accepted = command();
    let bytes = link.transfer_submission(&accepted,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_COMMAND_ROUNDTRIP");
    let result = accepted.finish(Ok(&bytes));
    // The synthetic service denies the command at its empty CWD policy.
    assert_eq!(result["status"], "DENY");
    assert_eq!(result["request_id"], id);
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 1);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_command_wait_submission_sends_one_frame_and_projects_reply() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| Ok(fixture_service(watch)),
        Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();

    let folder = fixture();
    let cwd = folder.to_str().unwrap();
    let fixture_exe = folder.join("fixture.exe");
    std::fs::File::create_new(&fixture_exe).expect("PIPE_FIXTURE_COMMAND_FILE");
    let roots = CommandRoots::from_paths(&[cwd.to_owned()], &[]).unwrap();
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let id = "11111111111111111111111111111111";
    let plan = EffectPlan::prepare_command(&roots, CALL_ID, CommandWait {
        executable: fixture_exe.to_str().unwrap(), argv: &[], cwd, timeout: 5.0,
        output_limit: 8192, wait_seconds: 0.5, request_id: id,
    }).unwrap();
    let frame = decode_frame(plan.frame(), MAX_REPLY).unwrap();
    assert_eq!(frame["action"], "run_command_wait");
    assert_eq!(frame["arguments"]["wait_seconds"], 0.5);
    let bytes = link.transfer_submission(&plan,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_COMMAND_WAIT_ROUNDTRIP");
    // The synthetic service denies the command at its empty CWD policy.
    assert_eq!(plan.finish_live_submission(Ok(&bytes)),
        json!({"status":"DENY","request_id":id,"auto_retry":false}));
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 1);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_ogf_cue_sends_one_wait_frame() {
    use crate::ogf_bridge::tests::{SESSION, bridge, cue};
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| Ok(fixture_service(watch)),
        Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();
    let folder = fixture();
    let roots = CommandRoots::from_paths(&[folder.to_str().unwrap().to_owned()], &[]).unwrap();
    let bridge = bridge(&folder, &roots);
    let cue = cue(SESSION);
    let command = bridge.prepare(&cue).unwrap();
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let id = "11111111111111111111111111111111";
    let plan = EffectPlan::prepare_command(&roots, CALL_ID, CommandWait {
        executable: &command.executable, argv: &command.argv, cwd: &command.cwd,
        timeout: command.timeout, output_limit: command.output_limit, wait_seconds: command.wait_seconds, request_id: id,
    }).unwrap();
    let frame = decode_frame(plan.frame(), MAX_REPLY).unwrap();
    assert_eq!(frame["action"], "run_command_wait");
    assert_eq!(frame["arguments"]["argv"][0], crate::ogf_bridge::WRITER_FLAG);
    assert!(!frame.to_string().contains(SESSION));
    let bytes = link.transfer_submission(&plan,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_OGF_ROUNDTRIP");
    assert_eq!(plan.finish_live_submission(Ok(&bytes)),
        json!({"status":"DENY","request_id":id,"auto_retry":false}));
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 1);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_stop_submission_sends_one_frame_and_projects_reply() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| Ok(fixture_service(watch)),
        Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();

    let target = "333333333333333333333333333333333333333333333333";
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let plan = EffectPlan::new(CALL_ID, EffectRequest::Stop { session_id: target }).unwrap();
    let frame = decode_frame(plan.frame(), MAX_REPLY).unwrap();
    assert_eq!(frame["action"], "stop_process");
    assert_eq!(frame["arguments"], json!({"session_id":target}));
    let response = link.transfer_submission(&plan,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_STOP_ROUNDTRIP");
    assert_eq!(plan.finish_live_submission(Ok(&response)),
        json!({"status":"ERROR","error":"UnknownSession","session_id":target,"auto_retry":false}));
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 1);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_file_submission_sends_one_frame_and_projects_reply() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| Ok(fixture_service(watch)),
        Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();

    let folder = fixture();
    let target = folder.join("absent-directory");
    let path = target.to_str().unwrap();
    let roots = CommandRoots::from_paths(&[folder.to_str().unwrap().to_owned()], &[]).unwrap();
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let plan = FsPlan::prepare(&roots, CALL_ID, FsRequest::CreateDirectory { path }).unwrap();
    let frame = decode_frame(plan.frame(), MAX_REPLY).unwrap();
    assert_eq!(frame["action"], "create_directory");
    assert_eq!(frame["arguments"], json!({"path":path}));
    let response = link.transfer_file_submission(&plan,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_FILE_ROUNDTRIP");
    // The service has empty roots and refuses before the synthetic Owner dialog.
    assert_eq!(plan.finish_live_submission(Ok(&response)), json!({
        "status":"REJECTED","error":"DevOperationFailed","outcome":"NOT_STARTED",
        "retry_allowed":false,"auto_retry":false,
    }));
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert!(!target.exists());
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 1);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_text_edit_submission_sends_one_frame_and_projects_the_reply() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| Ok(fixture_service(watch)),
        Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();

    let id = "11111111111111111111111111111111";
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let plan = synthetic_edit_plan(CALL_ID, id);
    let frame = decode_frame(plan.frame(), MAX_REPLY).unwrap();
    assert_eq!(frame["action"], "request_text_edit");
    assert_eq!(frame["arguments"]["request_id"], id);
    let bytes = link.transfer_text_submission(&plan,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_TEXT_ROUNDTRIP");
    assert_eq!(plan.finish(Ok(&bytes)).into_value(),
        json!({"status":"ERROR","error":"EDIT_REJECTED","request_id":id,"auto_retry":false}));
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 1);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 1);
}

#[test]
#[ignore = "requires a native Windows Owner session and isolated synthetic named pipe"]
fn kernel_bound_source_review_submit_and_status_project_one_frame_each() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let counters = Arc::new(Counters::default());
    let mut server = BrokerServer::start_workers(&name, owner, TIMEOUT, |watch| {
        let mut service = fixture_service(watch);
        service.enable_source_review();
        Ok(service)
    }, Some(Arc::clone(&counters))).expect("PIPE_FIXTURE_SERVER_CREATE");
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();
    let id = "11111111111111111111111111111111";
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "\\target\\synthetic_source_review.rs");
    let current_exe = std::env::current_exe().expect("PIPE_FIXTURE_TEST_IMAGE");
    let args = json!({"request_id":id,"path":path,"content":"é".repeat(8192),"expected_new_sha256":"a".repeat(64)});
    let plan = SourcePlan::new(SourceAction::Create, CALL_ID.into(), args.as_object().unwrap().clone()).unwrap();
    assert!(plan.frame().len() > 8192);
    let reply = link.transfer_source_review(&plan,
        |connection, deadline| connection.verify_server_executable(&current_exe, deadline),
        || true).expect("PIPE_FIXTURE_SOURCE_SUBMIT");
    // Build-output ancestors and empty roots both refuse without a synthetic window.
    assert_eq!(plan.finish(Ok(&reply)), json!({
        "status":"REJECTED","request_id":id,"outcome":"NOT_STARTED","error":"DevOperationFailed",
        "retry_allowed":false,"auto_retry":false,
    }));
    let args = json!({"request_id":id});
    let plan = SourcePlan::new(SourceAction::Status, "b".repeat(32), args.as_object().unwrap().clone()).unwrap();
    let reply = link.transfer_source_review(&plan, |_, _| panic!("status must use read verification"), || true)
        .expect("PIPE_FIXTURE_SOURCE_STATUS");
    assert_eq!(plan.finish(Ok(&reply)), json!({"status":"UNKNOWN","request_id":id,"auto_retry":false}));
    assert_eq!(server.shutdown(), Ok(()), "PIPE_FIXTURE_SHUTDOWN");
    assert!(!std::path::Path::new(path).exists());
    assert_eq!(counters.body_reads.load(Ordering::Acquire), 2);
    assert_eq!(counters.dispatches.load(Ordering::Acquire), 2);
}

struct FixtureDialog {
    executable: String,
    cwd: String,
}

impl OwnerDialog for FixtureDialog {
    fn show(&self, input: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
        let command = input.command;
        if !keep_open() || command.executable() != self.executable || command.cwd() != self.cwd
            || !command.argv().iter().map(String::as_str).eq(FIXTURE_ARGS.iter().copied())
        {
            return Err(DialogError::Unavailable);
        }
        match command.request_id() {
            "00000000000000000000000000000001" | "00000000000000000000000000000002" => Ok(DialogDecision::Approve),
            "00000000000000000000000000000003" => Ok(DialogDecision::Deny),
            "00000000000000000000000000000004" => Ok(DialogDecision::Closed),
            _ => Err(DialogError::Unavailable),
        }
    }
}

#[test]
#[ignore = "requires a synthetic native pipe, Job Object and the crate's own fixture binary"]
fn kernel_command_service_correlates_review_job_output_and_four_clients() {
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let cwd = fixture();
    let ledger = cwd.join(LEDGER_NAME);
    let cwd = cwd.to_str().expect("Unicode synthetic directory");
    let executable = std::env::current_exe().expect("fixture executable");
    let executable = executable.to_str().expect("Unicode test binary");
    let argv: Vec<String> = FIXTURE_ARGS.iter().map(|arg| (*arg).to_owned()).collect();
    let mut server = BrokerServer::start_workers(&name, owner, READ_REQUEST, |watch| {
        let roots = CommandRoots::from_paths(&[cwd.to_owned()], &[]).expect("synthetic command root");
        let dialog = FixtureDialog { executable: executable.to_owned(), cwd: cwd.to_owned() };
        let review = OwnerReview::for_test(Arc::default(), fixture_runner(&ledger, "b6"), watch, dialog);
        Ok(BrokerService::new(BrokerPolicy::new(roots), review))
    }, None).expect("PIPE_B6_SERVER_CREATE");

    static GATES: [Gate; 4] = [const { Gate::for_test() }; 4];
    let meeting = Arc::new(Meeting::default());
    thread::scope(|scope| {
        let clients: Vec<_> = (0..4).map(|index| {
            let backend = FixtureBackend { name: name.clone(), gate: &GATES[index], meeting: Some(meeting.clone()) };
            scope.spawn(move || {
                let mut link = BrokerLink::pin(backend, TIMEOUT).unwrap();
                let id = format!("{:032x}", 16 + index);
                let call = ReadCall::RequestStatus(&id);
                let expected = read_result(&call);
                let prepared = PreparedCall::new(&id, call).unwrap();
                assert_eq!(link.observe(prepared), Observation::Reply(expected));
            })
        }).collect();
        for client in clients { client.join().unwrap(); }
    });
    assert_eq!(*meeting.connected.lock().unwrap(), 4);

    static EFFECT_GATE: Gate = Gate::for_test();
    let backend = FixtureBackend { name, gate: &EFFECT_GATE, meeting: None };
    let mut link = BrokerLink::pin(backend, Duration::from_secs(12)).unwrap();
    let first_id = "00000000000000000000000000000001";
    let submit = EffectPlan::new(first_id, EffectRequest::CommandSubmit(CommandSubmit {
        executable, argv: &argv, cwd, timeout: 5.0, output_limit: 8192, background: true, request_id: first_id,
    })).unwrap();
    let frame = link.transfer_fixture(submit.frame());
    let submitted = submit.finish(frame.as_deref().map_err(|_| crate::broker_wire::ExchangeError::Unconfirmed));
    assert_eq!(submitted["status"], "REVIEW");
    let pending_id = submitted["pending_id"].as_str().unwrap();
    let result = link.observe(PreparedCall::new(CALL_ID, ReadCall::AwaitCommandResult { pending_id, wait_seconds: 10.0 }).unwrap());
    let Observation::Reply(result) = result else { panic!("B6 fixture observation was not correlated") };
    assert_fixture_output(&serde_json::Value::Object(result), first_id);
    assert_eq!(row(&ledger, first_id).as_deref(), Some("TERMINAL"));

    for (index, status) in [(2, "COMPLETED"), (3, "DENIED"), (4, "TIMED_OUT")] {
        let id = format!("{index:032x}");
        let wait = EffectPlan::new(&id, EffectRequest::CommandWait(CommandWait {
            executable, argv: &argv, cwd, timeout: 5.0, output_limit: 8192, wait_seconds: 10.0, request_id: &id,
        })).unwrap();
        let frame = link.transfer_fixture(wait.frame());
        let reply = wait.finish(frame.as_deref().map_err(|_| crate::broker_wire::ExchangeError::Unconfirmed));
        assert_eq!(reply["status"], status);
        assert_eq!(reply["request_id"], id);
        if index == 2 {
            assert_fixture_output(&reply, &id);
            assert_eq!(row(&ledger, &id).as_deref(), Some("TERMINAL"));
        } else {
            assert_eq!(reply["launch_outcome"], "NOT_STARTED");
            assert_eq!(reply["reason"], if index == 3 { "DENIED" } else { "CLOSED" });
            assert_eq!(row(&ledger, &id), None);
        }
    }
    server.shutdown().expect("PIPE_B6_SERVER_SHUTDOWN");
}

fn assert_fixture_output(reply: &serde_json::Value, id: &str) {
    assert_eq!(reply["status"], "COMPLETED");
    assert_eq!(reply["request_id"], id);
    assert_eq!(reply["exit_code"], 0);
    assert!(reply["pid"].as_u64().is_some_and(|pid| pid > 0));
    assert!(reply["stdout"].as_str().unwrap().contains("fixture:b6-stdout"));
    assert!(reply["stderr"].as_str().unwrap().contains("fixture:b6-stderr"));
    let mut offset = 0;
    for chunk in reply["chunks"].as_array().unwrap() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        assert_eq!(chunk["offset"], offset);
        offset += STANDARD.decode(chunk["data_base64"].as_str().unwrap()).unwrap().len();
    }
    assert_eq!(reply["captured_bytes"], offset);
}

#[test]
#[ignore = "requires the isolated native Broker pipe and the synthetic stdin child under target"]
fn kernel_interactive_sends_one_approved_stdin_line_to_the_owned_fixture_child() {
    use crate::{broker_runner::{InteractivePython, tests::native_tests::VERIFY_STDIN}, broker_wire::effect_plan::INTERACTIVE_ARGV,
        owner_review::{FileDialogInput, FileProposal}};

    struct Dialog;
    impl OwnerDialog for Dialog {
        fn show(&self, input: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            assert!(guard());
            assert_eq!(input.command.argv(), INTERACTIVE_ARGV);
            Ok(DialogDecision::Approve)
        }

        fn show_file(&self, input: FileDialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            assert!(guard());
            match input.proposal {
                FileProposal::InteractiveLaunch { argv, .. } => assert_eq!(argv, &INTERACTIVE_ARGV),
                FileProposal::InteractiveInput { line, .. } => assert_eq!(line, "987654\n"),
                _ => panic!("unexpected synthetic review"),
            }
            Ok(DialogDecision::Approve)
        }
    }

    const REQUEST: &str = "01010101010101010101010101010101";
    const INPUT: &str = "02020202020202020202020202020202";
    let owner = local_owner_evidence().expect("PIPE_FIXTURE_OWNER_EVIDENCE");
    assert!(owner.eligible(), "PIPE_FIXTURE_OWNER_SESSION");
    let name = fixture_name(&owner);
    let root = fixture();
    let executable = root.join("python.exe");
    std::fs::copy(std::env::current_exe().expect("synthetic fixture binary"), &executable)
        .expect("copy synthetic binary under target");
    crate::broker_runner::tests::native_tests::embed_fixture_manifest(&executable);
    let ledger = root.join(LEDGER_NAME);
    let pin = InteractivePython::pin(&executable).expect("pin synthetic fixture binary");
    let cwd = root.to_str().unwrap();
    let argv: Vec<String> = INTERACTIVE_ARGV.iter().map(|arg| (*arg).into()).collect();
    let mut server = BrokerServer::start_workers(&name, owner, READ_REQUEST, |watch| {
        let roots = CommandRoots::from_paths(&[cwd.to_owned()], &[]).unwrap();
        let review = OwnerReview::for_test(Arc::default(), fixture_runner(&ledger, "repl-stdin"), watch, Dialog);
        let mut service = BrokerService::new(BrokerPolicy::new(roots), review);
        service.enable_interactive(pin);
        Ok(service)
    }, None).expect("PIPE_INTERACTIVE_SERVER_CREATE");
    crate::broker_runner::tests::native_tests::verify_interactive_stdin_handle_flags();
    static GATE: Gate = Gate::for_test();
    let mut link = BrokerLink::pin(FixtureBackend::ordinary(name, &GATE), TIMEOUT).unwrap();
    let launch = EffectPlan::new(CALL_ID, EffectRequest::InteractiveSubmit(CommandSubmit {
        executable: executable.to_str().unwrap(), argv: &argv, cwd, timeout: 15.0,
        output_limit: 8192, background: true, request_id: REQUEST,
    })).unwrap();
    let raw = link.transfer_fixture(launch.frame()).expect("interactive launch response");
    let offered = launch.finish_live_submission(Ok(&raw));
    assert_eq!(offered["status"], "REVIEW");
    let pending_id = offered["pending_id"].as_str().unwrap();
    let bound = Instant::now() + TIMEOUT;
    let mut sequence = 10;
    let session = loop {
        let call = format!("{sequence:032x}");
        sequence += 1;
        let Observation::Reply(reply) = link.observe(PreparedCall::new(&call, ReadCall::ReviewStatus(pending_id)).unwrap())
            else { panic!("interactive review proof") };
        match reply["status"].as_str().unwrap() {
            "RUNNING" => break reply["session_id"].as_str().unwrap().to_owned(),
            "PENDING" => {
                assert!(Instant::now() < bound, "interactive launch deadline");
                thread::sleep(Duration::from_millis(10));
            }
            _ => panic!("interactive launch failed: {reply:?}"),
        }
    };
    let send = |call_id| EffectPlan::new(call_id, EffectRequest::SendInput {
        session_id: &session, input_text: "987654\n", input_id: INPUT,
    }).unwrap();
    let plan = send("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let raw = link.transfer_fixture(plan.frame()).expect("stdin submission response");
    let queued = plan.finish_live_submission(Ok(&raw));
    assert_eq!(queued["status"], "PENDING");
    let input_pending_id = queued["pending_id"].as_str().unwrap();
    let found = link.observe(PreparedCall::new(INPUT, ReadCall::AwaitCommandResult {
        pending_id: input_pending_id, wait_seconds: 3.0,
    }).unwrap());
    let Observation::Reply(receipt) = found else { panic!("stdin receipt proof") };
    assert_eq!(receipt["status"], "SENT");
    assert!(!serde_json::to_string(&receipt).unwrap().contains("987654"));
    let repeat = send("cccccccccccccccccccccccccccccccc");
    let raw = link.transfer_fixture(repeat.frame()).expect("spent stdin submission response");
    assert_eq!(repeat.finish_live_submission(Ok(&raw))["error"], "InputIdConsumed");
    std::fs::write(root.join(VERIFY_STDIN), b"").expect("release synthetic stdin verification");
    let Observation::Reply(output) = link.observe(PreparedCall::new(REQUEST, ReadCall::AwaitProcessOutput {
        session_id: &session, wait_seconds: 3.0,
    }).unwrap()) else { panic!("stdin output proof") };
    assert_eq!(output["status"], "COMPLETED");
    assert_eq!(output["exit_code"], 0, "stdin fixture: {}", output["stderr"]);
    assert_eq!(output["stdout"].as_str().unwrap().matches("987654\n").count(), 1);
    assert_eq!(row(&ledger, REQUEST).as_deref(), Some("TERMINAL"));
    server.shutdown().expect("PIPE_INTERACTIVE_SERVER_SHUTDOWN");
}
