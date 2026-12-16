use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}, mpsc},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
};

use super::*;
use super::backend::valid_executable_path;
use crate::{
    broker_runner::{JobManager, LaunchPhase, SessionId, tests::{ReviewProbe, fixture, review_io_test_manager, review_test_manager}},
    broker_server::SessionWatch,
    owner_review::{DialogDecision, DialogError, DialogInput, FileDialogInput, FileProposal, OwnerDialog, PendingReviews},
    read_files::CommandRoots,
    session_journal::SessionJournal,
};

const RID: &str = "11111111111111111111111111111111";
const PID: &str = "22222222222222222222222222222222";
const SID: &str = "333333333333333333333333333333333333333333333333";

struct FakeDialog<F>(F);

impl<F> OwnerDialog for FakeDialog<F>
where F: Fn(DialogInput<'_>, &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> + Send + Sync
{
    fn show(&self, input: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
        (self.0)(input, keep_open)
    }
}

struct Fixture {
    service: BrokerService,
    ids: AtomicUsize,
    cwd: String,
}

impl Fixture {
    fn new(manager: JobManager, dialog: impl OwnerDialog + 'static) -> Self {
        let cwd = fixture().to_str().unwrap().to_owned();
        let roots = CommandRoots::from_paths(std::slice::from_ref(&cwd), &[]).unwrap();
        let review = OwnerReview::for_test(Arc::new(PendingReviews::default()), manager, SessionWatch::ready_for_test(7), dialog);
        Self { service: BrokerService::new(BrokerPolicy::new(roots), review), ids: AtomicUsize::new(1), cwd }
    }

    fn controlled(decision: DialogDecision) -> (Self, ReviewProbe) {
        let (manager, probe) = review_test_manager(None, None);
        (Self::new(manager, FakeDialog(move |_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
            assert!(guard());
            Ok(decision)
        })), probe)
    }

    fn call(&self, action: &str, args: Value) -> Value {
        let call_id = self.ids.fetch_add(1, Ordering::Relaxed);
        let frame = self.service.handle(&frame(action, call_id, args));
        result(&frame, action, call_id)
    }

    fn command(&self, id: &str) -> Value {
        json!({"executable": format!("{}\\tool.exe", self.cwd), "argv": ["synthetic"], "cwd": self.cwd, "request_id": id})
    }
}

fn reply_fixtures() -> Fixture { Fixture::controlled(DialogDecision::Deny).0 }

// Allow synthetic admission and durable terminal updates to settle under load.
// These are observation budgets, not changes to launch or input deadlines.
const FIXTURE_WAIT: Duration = Duration::from_secs(15);

struct InteractiveDialog {
    stages: Arc<Mutex<Vec<&'static str>>>,
    second: DialogDecision,
    input: DialogDecision,
    clock_offset: Arc<AtomicUsize>,
    retire: Option<SessionWatch>,
}

impl OwnerDialog for InteractiveDialog {
    fn show(
        &self, _: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<DialogDecision, DialogError> {
        assert!(keep_open());
        self.stages.lock().unwrap().push("first");
        Ok(DialogDecision::Approve)
    }

    fn show_file(
        &self, input: FileDialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<DialogDecision, DialogError> {
        assert!(keep_open());
        let (stage, decision) = match input.proposal {
            FileProposal::InteractiveLaunch { request_id, argv, .. } => {
                assert_eq!(argv, &["-I", "-S", "-q", "-i"]);
                assert_eq!(request_id, RID);
                if let Some(watch) = &self.retire {
                    watch.close_for_test();
                }
                ("second", self.second)
            }
            FileProposal::InteractiveInput { input_id, line, .. } => {
                assert_eq!(input_id, PID);
                assert_eq!(line, "987654\n");
                ("input", self.input)
            }
            _ => panic!("unexpected synthetic review kind"),
        };
        self.stages.lock().unwrap().push(stage);
        if decision == DialogDecision::Expired {
            self.clock_offset.store(61, Ordering::SeqCst);
        }
        Ok(decision)
    }
}

fn interactive_fixture(second: DialogDecision, input: DialogDecision, write: crate::broker_runner::InputOutcome,
    retire: bool,
) -> (Fixture, ReviewProbe, Arc<Mutex<Vec<&'static str>>>, Arc<PendingReviews>) {
    let path = fixture();
    let cwd = path.to_str().unwrap().to_owned();
    fs::File::create(path.join("python.exe")).expect("create synthetic executable marker");
    let roots = CommandRoots::from_paths(std::slice::from_ref(&cwd), &[]).unwrap();
    let (jobs, probe) = crate::broker_runner::tests::interactive_io_test_manager(
        &path.join(crate::launch_ledger::LEDGER_NAME), write);
    let pending = Arc::new(PendingReviews::default());
    let clock_offset = Arc::new(AtomicUsize::new(0));
    let stages = Arc::new(Mutex::new(Vec::new()));
    let watch = SessionWatch::ready_for_test(7);
    let review = OwnerReview::for_test(pending.clone(), jobs, watch.clone(), InteractiveDialog {
        stages: stages.clone(), second, input, clock_offset: clock_offset.clone(), retire: retire.then_some(watch),
    }).with_file_test_clock(move || Instant::now() + Duration::from_secs(clock_offset.load(Ordering::SeqCst) as u64));
    let service = BrokerService::new(BrokerPolicy::new(roots), review);
    (Fixture { service, ids: AtomicUsize::new(1), cwd }, probe, stages, pending)
}

impl Fixture {
    fn enable_interactive(&mut self) {
        let pin = crate::broker_runner::InteractivePython::pin(&Path::new(&self.cwd).join("python.exe"))
            .expect("pin synthetic executable marker");
        self.service.enable_interactive(pin);
    }

    fn interactive_command(&self) -> Value {
        json!({"executable":format!(r"{}\python.exe",self.cwd), "argv":["-I","-S","-q","-i"],
            "cwd":self.cwd,"request_id":RID,"background":true,"interactive":true,"timeout":120.0})
    }

    fn review_when_ready(&self, pending: &Value) -> Value {
        let end = Instant::now() + FIXTURE_WAIT;
        loop {
            let result = self.call("review_status", json!({"pending_id":pending}));
            if result["status"] != "PENDING" {
                return result;
            }
            assert!(Instant::now() < end, "synthetic review completion deadline");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn interactive_admission_checks_opt_in_shape_and_pending_capacity_before_windows() {
    use crate::broker_runner::InputOutcome;
    use DialogDecision::Approve;
    let (mut fixture, probe, stages, pending) = interactive_fixture(Approve, Approve, InputOutcome::Sent, false);
    let original = fixture.interactive_command();
    assert_eq!(fixture.call("run_command", original.clone()),
        json!({"status":"DENY","error":"DevInteractiveOnly","request_id":RID}));
    assert_eq!(fixture.call("send_input", json!({"session_id":SID,"input_id":PID,"input_text":"1\n"})),
        json!({"status":"DENY","error":"DevInteractiveOnly"}));
    fixture.enable_interactive();
    for (field, value) in [
        ("executable", json!(format!(r"{}\other.exe", fixture.cwd))),
        ("argv", json!(["-I", "-S", "-q"])), ("background", json!(false)),
        ("timeout", json!(0.009)), ("timeout", json!(120.01)), ("request_id", json!("invalid")),
        ("cwd", json!(Path::new(&fixture.cwd).parent().unwrap())),
    ] {
        let mut invalid = original.clone();
        invalid[field] = value;
        assert!(matches!(fixture.call("run_command", invalid)["status"].as_str(), Some("DENY" | "DENIED" | "ERROR")),
            "admission accepted invalid {field}");
    }
    assert_eq!(fixture.call("request_status", json!({"request_id":RID}))["status"], "UNKNOWN");
    for n in 0..128 {
        pending.create(crate::broker_runner::LaunchCommand::new(
            original["executable"].as_str().unwrap().into(), vec!["-I".into(), "-S".into(), "-q".into(), "-i".into()],
            fixture.cwd.clone(), 5.0, 8192, format!("{n:032x}"),
        ).unwrap()).unwrap();
    }
    assert_eq!(fixture.call("run_command", original)["error"], "InteractiveReviewCapacity");
    assert!(stages.lock().unwrap().is_empty());
    assert_eq!(probe.spawn_count(), 0);
}

#[test]
fn interactive_second_review_is_one_attempt_with_distinct_denial_expiry_close_and_retirement() {
    use crate::broker_runner::InputOutcome;
    use DialogDecision::{Approve, Closed, Deny, Expired};
    for (decision, retire, status, reason) in [
        (Deny, false, "DENIED", "DENIED"), (Expired, false, "TIMED_OUT", "EXPIRED"),
        (Closed, false, "TIMED_OUT", "CLOSED"), (Approve, true, "ERROR", "CONFIRMATION_UNAVAILABLE"),
    ] {
        let (mut fixture, probe, stages, _) = interactive_fixture(decision, Approve, InputOutcome::Sent, retire);
        fixture.enable_interactive();
        let command = fixture.interactive_command();
        let offer = fixture.call("run_command", command.clone());
        assert_eq!(offer["status"], "REVIEW");
        assert!((0.0..=61.0).contains(&offer["expires_at"].as_f64().unwrap()));
        let reply = fixture.review_when_ready(&offer["pending_id"]);
        assert_eq!(reply["status"], status);
        assert_eq!(reply["stage"], "SECOND_GUI");
        assert_eq!(reply["reason"], reason);
        assert_eq!(reply["launch_outcome"], "NOT_STARTED");
        assert_eq!(fixture.call("run_command", command), offer);
        assert_eq!(*stages.lock().unwrap(), ["first", "second"]);
        assert_eq!((probe.spawn_count(), probe.resume_count()), (0, 0));
    }
}

#[test]
fn interactive_input_receipts_confirm_one_write_or_retire_without_replay() {
    use crate::broker_runner::InputOutcome;
    use DialogDecision::{Approve, Closed, Deny, Expired};
    for (decision, write, expected, reason, count) in [
        (Approve, InputOutcome::Sent, "SENT", None, 1),
        (Deny, InputOutcome::Sent, "DENIED", None, 0),
        (Expired, InputOutcome::Sent, "TIMED_OUT", Some("EXPIRED"), 0),
        (Closed, InputOutcome::Sent, "TIMED_OUT", Some("CLOSED"), 0),
        (Approve, InputOutcome::NotStarted, "DENIED", None, 1),
        (Approve, InputOutcome::Unknown, "OUTCOME_UNKNOWN", None, 1),
    ] {
        let (mut fixture, probe, stages, _) = interactive_fixture(Approve, decision, write, false);
        fixture.enable_interactive();
        let launch = fixture.call("run_command", fixture.interactive_command());
        let running = fixture.review_when_ready(&launch["pending_id"]);
        assert_eq!(running["status"], "RUNNING");
        let session = running["session_id"].as_str().unwrap();
        let args = |id: &str, text: &str| json!({"session_id":id,"input_id":PID,"input_text":text});
        for invalid in [args(SID, "987654\n"), args(session, "open(1)\n"), args(session, "987654\n0\n"),
            args(session, "987654\r\n"), args(session, "987654"), args(session, "１２\n")]
        {
            assert_eq!(fixture.call("send_input", invalid)["status"], "DENIED");
        }
        assert_eq!(*stages.lock().unwrap(), ["first", "second"]);
        let input = args(session, "987654\n");
        let offered = fixture.call("send_input", input.clone());
        assert_eq!(offered["status"], "PENDING");
        let receipt = fixture.call("await_command_result",
            json!({"pending_id":offered["pending_id"],"wait_seconds":FIXTURE_WAIT.as_secs_f64()}));
        assert_eq!(receipt["status"], expected);
        assert_eq!(receipt["stage"], "INPUT_GUI");
        assert_eq!(receipt["auto_retry"], false);
        assert_eq!(receipt["reason"].as_str(), reason);
        assert_eq!(fixture.call("review_status", json!({"pending_id":offered["pending_id"]})), receipt);
        assert!(!receipt.to_string().contains("987654"));
        assert_eq!(fixture.call("send_input", input)["error"], "InputIdConsumed");
        assert_eq!(*stages.lock().unwrap(), ["first", "second", "input"]);
        assert_eq!((probe.spawn_count(), probe.resume_count()), (1, 1));
        assert_eq!(probe.input_writes(), vec![b"987654\n".to_vec(); count]);
        if write == InputOutcome::Unknown {
            assert_eq!(probe.terminate_count(), 1);
            let output = fixture.call("await_process_output",
                json!({"session_id":session,"wait_seconds":FIXTURE_WAIT.as_secs_f64()}));
            assert_eq!(output["status"], "CANCELLED");
        }
        if expected == "SENT" {
            probe.finish();
            let output = fixture.call("await_process_output",
                json!({"session_id":session,"wait_seconds":FIXTURE_WAIT.as_secs_f64()}));
            assert_eq!(output["status"], "COMPLETED");
            assert_eq!(output["stdout"], "987654\n");
            assert!(output["chunks"].as_array().unwrap().iter().any(|chunk| chunk["data_base64"] == "OTg3NjU0Cg=="));
            let retired = fixture.call("send_input", json!({"session_id":session,"input_id":RID,"input_text":"987654\n"}));
            assert_eq!(retired["error"], "DevInputDenied");
            assert_eq!(probe.input_writes().len(), 1);
        }
        let activity = fixture.call("activity", json!({"mode":"lookup","id":session}));
        assert!(!activity.to_string().contains("987654"));
    }
}

#[test]
fn executable_path_accepts_hidden_and_system_ancestors_and_offers_review() {
    for attributes in [FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM] {
        let (fixture, probe) = Fixture::controlled(DialogDecision::Deny);
        let parent = Path::new(&fixture.cwd).join("flagged-ancestor");
        fs::create_dir(&parent).expect("create synthetic executable ancestor");
        let executable = parent.join("tool.exe");
        fs::File::create(&executable).expect("create synthetic executable");
        set_executable_fixture_attributes(&parent, attributes);

        let executable = executable.to_str().unwrap();
        assert!(valid_executable_path(executable), "refused ancestor attributes {attributes:#x}");
        let mut args = fixture.command(RID);
        args["executable"] = json!(executable);
        args["background"] = json!(true);
        let offered = fixture.call("run_command", args);
        assert_eq!(offered["status"], "REVIEW", "ancestor attributes {attributes:#x}");
        let pending_id = offered["pending_id"].as_str().unwrap();
        let observed = fixture.call("await_command_result", json!({
            "pending_id": pending_id, "wait_seconds": 3.0,
        }));
        assert_eq!(observed["status"], "DENIED");
        assert_eq!(probe.spawn_count(), 0);
    }
}

#[test]
fn executable_path_preserves_missing_and_rejects_lexical_errors() {
    let cwd = fixture();
    let cwd = cwd.to_str().unwrap();
    assert!(valid_executable_path(&format!(r"{cwd}\missing-parent\tool.exe")));
    assert!(valid_executable_path(&format!(r"{cwd}\missing.exe")));
    for path in ["tool.exe".to_owned(), format!(r"{cwd}\parent\..\tool.exe"),
        format!(r"{cwd}\x.exe:ads"), cwd[..3].to_owned(),
    ] {
        assert!(!valid_executable_path(&path));
    }
}

#[test]
fn executable_path_preserves_leaf_attribute_and_directory_refusals() {
    let (fixture, probe) = Fixture::controlled(DialogDecision::Deny);
    let cwd = Path::new(&fixture.cwd);
    let directory = cwd.join("directory.exe");
    fs::create_dir(&directory).expect("create synthetic directory leaf");
    assert!(!valid_executable_path(directory.to_str().unwrap()));
    for (name, attributes) in [("hidden.exe", FILE_ATTRIBUTE_HIDDEN), ("system.exe", FILE_ATTRIBUTE_SYSTEM)] {
        let executable = cwd.join(name);
        fs::File::create(&executable).expect("create synthetic executable");
        set_executable_fixture_attributes(&executable, attributes);
        let executable = executable.to_str().unwrap();
        assert!(!valid_executable_path(executable), "accepted leaf attributes {attributes:#x}");
        let mut args = fixture.command(RID);
        args["executable"] = json!(executable);
        args["background"] = json!(true);
        assert_eq!(fixture.call("run_command", args),
            json!({"status":"ERROR","error":"ValueError","request_id":RID}));
    }
    assert_eq!(probe.spawn_count(), 0);
}

#[test]
fn executable_path_preserves_hard_link_refusal() {
    let cwd = fixture();
    let executable = cwd.join("linked.exe");
    fs::File::create(&executable).expect("create synthetic executable");
    assert!(valid_executable_path(executable.to_str().unwrap()));
    let second = cwd.join("second.exe");
    fs::hard_link(&executable, &second).expect("create synthetic hard link");
    assert!(!valid_executable_path(executable.to_str().unwrap()));
    assert!(!valid_executable_path(second.to_str().unwrap()));
}

#[test]
fn executable_path_refuses_existing_invalid_ancestors_before_a_missing_leaf() {
    let cwd = fixture();
    let file = cwd.join("file-as-parent");
    fs::File::create(&file).expect("create synthetic nondirectory ancestor");
    assert!(!valid_executable_path(file.join("missing.exe").to_str().unwrap()));

    let offline = cwd.join("offline-parent");
    fs::create_dir(&offline).expect("create synthetic offline ancestor");
    set_executable_fixture_attributes(&offline, FILE_ATTRIBUTE_OFFLINE);
    assert!(!valid_executable_path(offline.join("missing.exe").to_str().unwrap()));

    let exact = cwd.join("ExactAncestor");
    fs::create_dir(&exact).expect("create synthetic exact ancestor");
    assert!(valid_executable_path(exact.join("missing.exe").to_str().unwrap()));
    let alias = cwd.join("exactancestor");
    assert!(alias.is_dir(), "synthetic fixture requires case-insensitive NTFS names");
    assert!(!valid_executable_path(alias.join("missing.exe").to_str().unwrap()));
}

#[test]
#[ignore = "Windows native synthetic junction"]
fn executable_path_refuses_junction_ancestor() {
    let cwd = fixture();
    let target = cwd.join("junction-target");
    fs::create_dir(&target).expect("create synthetic junction target");
    let tool = target.join("tool.exe");
    fs::File::create(&tool).expect("create synthetic executable");
    assert!(valid_executable_path(tool.to_str().unwrap()));
    let junction = cwd.join("junction");
    fs::create_dir(&junction).expect("create synthetic junction directory");
    make_executable_fixture_junction(&junction, &target).expect("set synthetic junction");
    assert!(!valid_executable_path(junction.join("tool.exe").to_str().unwrap()));
    assert!(!valid_executable_path(junction.join("missing.exe").to_str().unwrap()));
}

fn set_executable_fixture_attributes(path: &Path, attributes: u32) {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the synthetic fixture path is NUL-terminated and lives through the call.
    let ok = unsafe { SetFileAttributesW(wide.as_ptr(), attributes) };
    assert!(ok != 0, "set synthetic attributes: {}", std::io::Error::last_os_error());
}

// Uses the synthetic mount-point record pattern in launch_ledger/tests.rs.
fn make_executable_fixture_junction(junction: &Path, target: &Path) -> std::io::Result<()> {
    use std::{
        fs::OpenOptions,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT,
            SystemServices::IO_REPARSE_TAG_MOUNT_POINT},
    };

    let directory = OpenOptions::new().access_mode(GENERIC_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(junction)?;
    let print: Vec<_> = target.as_os_str().encode_wide().collect();
    let substitute: Vec<_> = r"\??\".encode_utf16().chain(print.iter().copied()).collect();
    let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let print_offset = substitute_len + 2;
    let data_len = 8 + print_offset + print_len + 2;
    let mut buffer = Vec::new();
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for field in [data_len, 0, 0, substitute_len, print_offset, print_len] {
        buffer.extend(field.to_le_bytes());
    }
    for unit in substitute.into_iter().chain(Some(0)).chain(print).chain(Some(0)) {
        buffer.extend(unit.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: handle, mount-point record and count output outlive synchronous I/O.
    if unsafe {
        DeviceIoControl(directory.as_raw_handle(), FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(), buffer.len() as u32, null_mut(), 0, &mut returned, null_mut())
    } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn frame(action: &str, call_id: usize, args: Value) -> Vec<u8> {
    encode_frame(&json!({"v": VERSION, "action": action, "call_id": format!("{call_id:032x}"), "arguments":args }), MAX_REPLY).unwrap()
}

fn result(frame: &[u8], action: &str, call_id: usize) -> Value {
    let parsed = decode_frame(frame, MAX_REPLY).unwrap();
    assert_eq!(parsed["action"], action);
    assert_eq!(parsed["call_id"], format!("{call_id:032x}"));
    assert_eq!(parsed["v"], VERSION);
    parsed["result"].clone()
}


#[test]
fn window_action_projection_preserves_timeout_and_refuses_replayed_call() {
    use crate::broker_wire::window_action::{self as wire,WindowAction};
    let seen=SeenCalls::default();
    let raw=frame(WindowAction::Request.name(),122,wire::tests::args(RID));
    let first=seen.respond(Request::parse(&raw).unwrap(), |_|None, |_,_|Ok(wire::timed_out(RID,"CLOSED")));
    assert_eq!(result(&first,WindowAction::Request.name(),122),wire::timed_out(RID,"CLOSED"));
    let replay=seen.respond(Request::parse(&raw).unwrap(), |_|None, |_,_|panic!("replay dispatched"));
    assert_eq!(result(&replay,WindowAction::Request.name(),122),wire::refused(Some(RID),"DuplicateBrokerCall"));
    let raw=frame(WindowAction::Request.name(),123,wire::tests::args(RID));
    let reply=seen.respond(Request::parse(&raw).unwrap(), |_|None, |_,_|Err(()));
    assert_eq!(result(&reply,WindowAction::Request.name(),123),wire::final_reply(RID,"OUTCOME_UNKNOWN"));
    let raw=frame(WindowAction::Status.name(),124,json!({"action_id":RID}));
    let reply=seen.respond(Request::parse(&raw).unwrap(), |_|None, |_,_|Ok(json!({"status":"PENDING","action_id":RID,"auto_retry":false,"text":"must not leak"})));
    assert_eq!(result(&reply,WindowAction::Status.name(),124),wire::final_reply(RID,"UNKNOWN"));
}

#[test]
fn all_action_schemas_validate_fields_before_dispatch() {
    let seen = SeenCalls::default();
    let mut fields = json!({"mode":"lookup", "id": RID, "limit":10,
        "executable":"tool", "cwd":"cwd", "background":true, "request_id":RID,
        "argv":["arg"], "timeout":1.25, "output_limit":128, "wait_seconds":0.5,
        "interactive":true, "input_id":RID, "input_text":"1\n",
        "pending_id":PID, "session_id":SID, "offset":0, "path":"dummy", "content":"",
        "source":"s", "destination":"d", "old_text":"o", "new_text":"n", "expected_sha256":"a".repeat(64),
        "expected_new_sha256":"b".repeat(64)});
    let win = crate::broker_wire::window_action::tests::args(RID);
    fields.as_object_mut().unwrap().extend(win.as_object().unwrap().clone());
    fields["text"] = json!("動作確認");
    let schema_rows = [
        ("activity", "mode", "id limit"),
        ("run_command", "executable cwd argv request_id background", "timeout output_limit interactive"),
        ("run_command_wait", "executable cwd argv request_id", "timeout output_limit wait_seconds"),
        ("send_input", "session_id input_text input_id", ""),
        ("await_command_result", "pending_id", "wait_seconds"),
        ("review_status", "pending_id", ""), ("request_status", "request_id", ""),
        ("read_process_output", "session_id", "offset"), ("await_process_output", "session_id", "wait_seconds"),
        ("stop_process", "session_id", ""), ("stop_process_wait", "session_id", "wait_seconds"),
        ("list_sessions", "", ""), ("previous_sessions", "", ""), ("previous_output", "", "session_id"),
        ("status", "", ""), ("recovery_overview", "", ""),
        ("create_directory", "path", ""), ("create_file", "path content", ""),
        ("move_file", "source destination", ""), ("request_source_patch_dev", "path old_text new_text expected_sha256", ""),
        ("request_text_edit", "path content expected_sha256 request_id", ""), ("request_text_create", "path content request_id", ""),
        ("edit_review_status", "pending_id", ""), ("edit_request_status", "request_id", ""),
        ("request_source_create", "path content expected_new_sha256 request_id", ""),
        ("request_source_patch", "path old_text new_text expected_sha256 expected_new_sha256 request_id", ""),
        ("source_review_status", "request_id", ""), ("cancel_source_review", "request_id", ""),
        ("request_window_action", "action_id operation point picture window patch", "text"),
        ("window_action_status", "action_id", "wait_seconds"),
    ];
    assert_eq!(schema::SCHEMAS.len(), schema_rows.len());
    let mut id = 0;
    let mut check = |action: &str, args: Map<String, Value>, valid: bool| {
        id += 1;
        let success = match action {
            "send_input" => "DENIED",
            "activity" if args.get("mode").and_then(Value::as_str) == Some("lookup") => "UNKNOWN",
            "source_review_status" | "cancel_source_review" => "UNKNOWN",
            "request_source_create" | "request_source_patch" => "REVIEW",
            "request_window_action" | "window_action_status" => "PENDING",
            _ => "OK",
        };
        let request = Request::parse(&frame(action, id, Value::Object(args))).unwrap();
        let mut called = false;
        let reply = seen.respond(request, |_| None, |action, args| {
            called = true;
            Ok(if action == Action::Activity {
                activity::observe(&activity::ActivityStore::default(), Query::parse(args).unwrap(),
                    || Ok(vec![]), || Ok(vec![]), |_| Ok(vec![]))
            } else if let Action::SourceReview(action) = action {
                let mut reply = json!({"status":success,"request_id":RID,"auto_retry":false});
                if matches!(action, SourceAction::Create | SourceAction::Patch) {
                    reply["pending_id"] = json!(PID);
                    reply["new_sha256"] = args["expected_new_sha256"].clone();
                    if action == SourceAction::Patch {
                        reply["old_sha256"] = args["expected_sha256"].clone();
                    }
                }
                reply
            } else if matches!(action,Action::WindowAction(_)) {
                crate::broker_wire::window_action::pending(RID)
            } else if action == Action::SendInput {
                denied("DevInputDenied")
            } else {
                json!({"status":"OK"})
            })
        });
        assert_eq!(called, valid, "schema {action}");
        let reply = result(&reply, action, id);
        if valid { assert_eq!(reply["status"], success); }
        else if action == "activity" { assert_eq!(reply, activity::error_reply(None, "InvalidArguments")); }
        else if matches!(action,"request_window_action"|"window_action_status") { assert_eq!(reply["error"],"InvalidArguments"); }
        else { assert_eq!(reply["error"], "InvalidBrokerArguments"); }
    };
    for (action, required, optional) in schema_rows {
        let required_fields = required.split_whitespace();
        let all_fields = required_fields.clone().chain(optional.split_whitespace());
        let mut args: Map<_, _> = all_fields.clone().map(|key| (key.to_owned(), fields[key].clone())).collect();
        if action=="request_window_action" {args.insert("operation".into(),json!("set_text"));}
        check(action, args.clone(), true);
        let mut extra = args.clone();
        extra.insert("extra".into(), json!(true));
        check(action, extra, false);
        for key in required_fields {
            let mut missing = args.clone();
            missing.remove(key);
            check(action, missing, false);
        }
        for key in all_fields {
            let mut wrong = args.clone();
            wrong.insert(key.to_owned(), json!({}));
            check(action, wrong, false);
        }
    }
    for (action, args) in [
        ("activity", json!({"mode":"recent", "id":RID})),
        ("activity", json!({"mode":"lookup", "id":SID, "limit":11})),
        ("activity", json!({"mode":"recent", "limit":10.0})),
        ("review_status", json!({"pending_id":"é"})),
        ("read_process_output", json!({"session_id":SID, "offset":-1})),
        ("read_process_output", json!({"session_id":SID, "offset":1.0})),
        ("request_text_edit", json!({"path":"dummy","content":"","expected_sha256":"c".repeat(64),"request_id":"A".repeat(32)})),
        ("request_text_create", json!({"path":"dummy","content":"","request_id":RID,"intent":"c".repeat(64)})),
        ("edit_request_status", json!({"request_id":"A".repeat(32)})),
    ] {
        check(action, args.as_object().unwrap().clone(), false);
    }
    check("activity", json!({"mode":"recent", "id":null}).as_object().unwrap().clone(), true);
}

#[test]
fn source_review_dispatch_is_opt_in_and_validates_before_admission() {
    let mut fixture = reply_fixtures();
    // The source boundary refuses build-output ancestors before opening a file.
    let create = json!({"path":format!(r"{}\new.rs", fixture.cwd),"content":"abc","request_id":RID,
        "expected_new_sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"});
    let patch = json!({"path":create["path"],"old_text":"old","new_text":"abc","request_id":RID,
        "expected_sha256":"a".repeat(64),"expected_new_sha256":create["expected_new_sha256"]});
    let lookup = json!({"request_id":RID});
    let requests = [(SourceAction::Create, &create), (SourceAction::Patch, &patch),
        (SourceAction::Status, &lookup), (SourceAction::Cancel, &lookup)];
    for (action, args) in requests {
        assert_eq!(fixture.call(action.name(), args.clone()),
            source_error("DENIED", "ActionNotAllowed", Some(RID)));
    }
    fixture.service.enable_source_review();
    for (action, args) in requests {
        let projected = fixture.call(action.name(), args.clone());
        assert_eq!(projected["status"], if action.submission(args.as_object().unwrap()).is_some() {"REJECTED"} else {"UNKNOWN"});
        assert_eq!(projected["request_id"], RID);
        assert_eq!(projected["auto_retry"], false);
    }

    for (action, args, field, value) in [
        (SourceAction::Create, &create, "path", json!("")),
        (SourceAction::Create, &create, "path", json!("source\0.rs")),
        (SourceAction::Create, &create, "content", json!(17)),
        (SourceAction::Create, &create, "content", json!(format!("{}a", "é".repeat(8192)))),
        (SourceAction::Patch, &patch, "old_text", json!("")),
        (SourceAction::Patch, &patch, "old_text", json!("a".repeat(16_385))),
        (SourceAction::Patch, &patch, "new_text", json!("a".repeat(16_385))),
        (SourceAction::Patch, &patch, "expected_sha256", json!("A".repeat(64))),
        (SourceAction::Patch, &patch, "expected_new_sha256", json!("a".repeat(63))),
        (SourceAction::Status, &lookup, "request_id", json!("A".repeat(32))),
        (SourceAction::Cancel, &lookup, "request_id", json!("a".repeat(31))),
    ] {
        let mut args = args.clone();
        args[field] = value;
        let denied = fixture.call(action.name(), args);
        assert_eq!(denied["error"], "InvalidBrokerArguments", "field {field}");
        assert_eq!(denied["auto_retry"], false);
    }
    let mut max = create;
    max["content"] = json!("é".repeat(8192));
    assert_eq!(fixture.call(SourceAction::Create.name(), max)["status"], "REJECTED");
    assert_eq!(fixture.call(SourceAction::Status.name(), lookup)["status"], "UNKNOWN");
}

#[test]
fn source_review_raw_patch_dispatch_checks_exact_fields_and_16_kib_boundaries() {
    let mut fixture = reply_fixtures();
    fixture.service.enable_source_review();
    // A path under target passes wire validation and is refused before file access.
    let path = format!(r"{}\source.rs", fixture.cwd);
    let at_limit = json!({"path":path,"old_text":"é".repeat(8192),"new_text":"y".repeat(16_384),
        "expected_sha256":"a".repeat(64),"expected_new_sha256":"b".repeat(64),"request_id":RID});
    let mut missing = at_limit.clone();
    missing["request_id"] = json!(PID);
    missing.as_object_mut().unwrap().remove("old_text");
    let extra_id = "c".repeat(32);
    let mut extra = at_limit.clone();
    extra["request_id"] = json!(extra_id);
    extra["approve"] = json!(true);

    for (id, args) in [(PID, missing), (extra_id.as_str(), extra)] {
        assert_eq!(fixture.call(SourceAction::Patch.name(), args),
            source_error("DENIED", "InvalidBrokerArguments", Some(id)));
    }
    assert_eq!(fixture.call(SourceAction::Patch.name(), at_limit), json!({
        "status":"REJECTED","error":"DevOperationFailed","outcome":"NOT_STARTED",
        "request_id":RID,"retry_allowed":false,"auto_retry":false,
    }));
    for id in [RID, PID, extra_id.as_str()] {
        assert_eq!(fixture.call(SourceAction::Status.name(), json!({"request_id":id})),
            json!({"status":"UNKNOWN","request_id":id,"auto_retry":false}));
    }
}

#[test]
fn source_review_reply_validator_rejects_mismatched_proofs_and_extra_keys() {
    let old = "a".repeat(64);
    let new = "b".repeat(64);
    let args = json!({"path":"source.rs","old_text":"old","new_text":"new","expected_sha256":old,
        "expected_new_sha256":new,"request_id":RID});
    let action = Action::SourceReview(SourceAction::Patch);
    let checked = |reply| validate_reply(action, args.as_object().unwrap(), reply, Some(RID));
    let reply = json!({"status":"REVIEW","request_id":RID,"pending_id":PID,"auto_retry":false,
        "old_sha256":old,"new_sha256":new});
    assert_eq!(checked(reply.clone()), reply);
    for (field, bad) in [
        ("request_id", json!(PID)), ("pending_id", json!("wrong")),
        ("old_sha256", json!(new)), ("new_sha256", json!(old)), ("extra", json!("unused")),
        ("auto_retry", json!(true)),
    ] {
        let mut reply = reply.clone();
        reply[field] = bad;
        assert_eq!(checked(reply), source_error("OUTCOME_UNKNOWN", "BrokerBackendReplyInvalid", Some(RID)));
    }
    let status = Action::SourceReview(SourceAction::Status);
    let args = json!({"request_id":RID});
    assert_eq!(validate_reply(status, args.as_object().unwrap(), json!({"status":"OK"}), Some(RID)),
        source_error("UNAVAILABLE", "ProtectedBrokerUnavailable", Some(RID)));
}

#[test]
fn deferred_actions_still_refuse_and_routed_file_actions_apply_path_checks() {
    let fixture = reply_fixtures();
    let unavailable = json!({"status":"OUTCOME_UNKNOWN","error":"BrokerBackendFailed","auto_retry":false});
    for (name, args, reply) in [
        ("request_text_edit", json!({"path":"synthetic","content":"","expected_sha256":"c".repeat(64),"request_id":RID}),
            json!({"status":"ERROR","error":"EDIT_REJECTED"})),
        ("request_text_create", json!({"path":"synthetic","content":"","request_id":RID}),
            json!({"status":"ERROR","error":"CREATE_REJECTED"})),
        ("request_text_create", json!({"path":"synthetic","content":""}),
            json!({"status":"DENIED","error":"InvalidBrokerArguments"})),
        ("edit_review_status", json!({"pending_id":PID}), unavailable.clone()),
        ("edit_request_status", json!({"request_id":RID}), unavailable),
    ] {
        assert_eq!(fixture.call(name, args), reply);
    }
    for (name, args) in [
        ("create_directory", json!({"path":"synthetic"})),
        ("create_file", json!({"path":"synthetic", "content":""})),
        ("request_source_patch_dev", json!({"path":"synthetic","old_text":"a","new_text":"b","expected_sha256":"c".repeat(64)})),
        ("move_file", json!({"source":"s", "destination":"d"})),
    ] {
        assert_eq!(fixture.call(name, args),
            json!({"status":"REJECTED","outcome":"NOT_STARTED","error":"DevOperationFailed","retry_allowed":false}));
    }
    let status = fixture.call("status", json!({}));
    assert_eq!(status["remote_ready"], false);
    assert_eq!(status["rust_gates"], "NOT_ACCEPTED");
}

#[test]
fn activity_errors_are_validated_before_claim_and_validate_backend_metadata() {
    let seen = SeenCalls::default();
    let malformed = Request::parse(&frame("activity", 1, json!({}))).unwrap();
    let frame_result = seen.respond(malformed, |_| panic!("pending lookup"), |_, _| panic!("invalid activity dispatch"));
    assert_eq!(result(&frame_result, "activity", 1), json!({"status":"ERROR", "mode":null,
        "scope":"CURRENT_EXECUTION_PROCESS", "query_id":null, "id_kind":null, "records":[], "count":0,
        "truncated":false, "error":"InvalidArguments", "next_tool":null, "next_args":{},
        "required_action":"CORRECT_READ_ARGUMENTS", "auto_retry":false}));
    let args = json!({"mode":"lookup","id":RID});
    let valid = Request::parse(&frame("activity", 1, args.clone())).unwrap();
    let frame_result = seen.respond(valid, |_| panic!("pending lookup"), |_, _| {
        Ok(activity::error_reply(Some(Query::Lookup(PID)), "InvalidMetadata"))
    });
    assert_eq!(result(&frame_result, "activity", 1), activity::error_reply(Some(Query::Lookup(RID)), "InvalidMetadata"));
    let valid_again = Request::parse(&frame("activity", 1, args)).unwrap();
    let frame_result = seen.respond(valid_again, |_| panic!("pending lookup"), |_, _| panic!("duplicate activity dispatch"));
    assert_eq!(result(&frame_result, "activity", 1), denied("DuplicateBrokerCall"));
}

#[test]
fn activity_projects_fake_review_running_and_final_without_resending() {
    let (manager, probe) = review_io_test_manager([b"synthetic output".to_vec(), Vec::new()]);
    let (entered, shown) = mpsc::sync_channel(1);
    let (release, blocked) = mpsc::sync_channel(1);
    let blocked = Mutex::new(blocked);
    let fixture = Fixture::new(manager, FakeDialog(move |_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
        assert!(guard());
        entered.send(()).unwrap();
        blocked.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(DialogDecision::Approve)
    }));
    let mut args = fixture.command(RID);
    args["background"] = json!(true);
    args["timeout"] = json!(30);
    let offered = fixture.call("run_command", args);
    assert_eq!(offered["status"], "REVIEW");
    let pid = offered["pending_id"].as_str().unwrap();
    shown.recv_timeout(Duration::from_secs(2)).unwrap();
    let pending = fixture.call("activity", json!({"mode":"lookup","id":RID}));
    assert_eq!(pending["status"], "OK");
    assert_eq!(pending["next_tool"], "review_status");
    assert_eq!(pending["next_args"], json!({"pending_id":pid}));
    assert_eq!(pending["count"], 1);
    assert_eq!(pending["records"][0]["state"], "PENDING");
    assert_eq!(pending["records"][0]["review_state"], "PENDING");
    assert_eq!(probe.spawn_count(), 0);
    release.send(()).unwrap();
    // The launch is recorded in the ledger first, so it can outlast one short wait.
    let mut observed = fixture.call("await_command_result", json!({"pending_id":pid,"wait_seconds":0.25}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while observed["status"] == "PENDING" {
        assert!(Instant::now() < deadline, "synthetic admission did not complete");
        observed = fixture.call("await_command_result", json!({"pending_id":pid,"wait_seconds":0.25}));
    }
    assert_eq!(observed["status"], "RUNNING");
    let sid = observed["session_id"].as_str().unwrap();
    let running = fixture.call("activity", json!({"mode":"lookup","id":pid}));
    assert_eq!(running["status"], "OK");
    assert_eq!(running["next_tool"], "request_status");
    assert_eq!(running["next_args"], json!({"request_id":RID}));
    assert_eq!(running["count"], 1);
    let row = &running["records"][0];
    assert_eq!(row["session_id"], sid);
    assert_eq!(row["request_id"], RID);
    assert_eq!(row["pending_id"], pid);
    assert_eq!(row["review_state"], "RUNNING");
    assert_eq!(row["job_state"], "RUNNING");
    assert!(row["finished_at"].is_null());
    assert_eq!(fixture.call("stop_process_wait", json!({"session_id":sid,"wait_seconds":15.0}))["status"], "CANCELLED");
    let deadline = Instant::now() + Duration::from_secs(2);
    let finished = loop {
        let result = fixture.call("activity", json!({"mode":"lookup","id":sid}));
        assert_eq!(result["status"], "OK");
        if result["records"][0]["finished_at"].is_string() { break result; }
        assert!(Instant::now() < deadline, "synthetic final activity event did not publish");
        thread::yield_now();
    };
    assert_eq!(finished["next_args"], json!({"request_id":RID}));
    assert_eq!(finished["count"], 1);
    assert_eq!(finished["records"][0]["state"], "CANCELLED");
    assert_eq!(finished["records"][0]["job_state"], "CANCELLED");
    assert_eq!(finished["records"][0]["review_state"], "RUNNING");
    assert_eq!(finished["auto_retry"], false);
    assert!(!finished.to_string().contains("synthetic"));
    assert_eq!(probe.spawn_count(), 1);
    assert_eq!(probe.resume_count(), 1);
}

#[test]
fn activity_publish_failure_keeps_the_command_and_review_replies() {
    let (manager, probe) = review_test_manager(None, None);
    let store = manager.activity();
    store.publish(activity::Record::command_reply(RID, Some(PID), None, "PENDING"));
    let fixture = Fixture::new(manager, FakeDialog(|_: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)| Ok(DialogDecision::Deny)));
    let before = fixture.call("activity", json!({"mode":"lookup","id":RID}));
    assert_eq!(before["status"], "OK");
    let mut args = fixture.command(RID);
    args["background"] = json!(true);
    let offered = fixture.call("run_command", args);
    assert_eq!(offered["status"], "REVIEW");
    assert_eq!(offered["request_id"], RID);
    let pending = offered["pending_id"].as_str().unwrap();
    assert_ne!(pending, PID);
    let reviewed = fixture.call("await_command_result", json!({"pending_id":pending,"wait_seconds":2.0}));
    assert_eq!(reviewed["status"], "DENIED");
    assert_eq!(reviewed["pending_id"], pending);
    assert_eq!(fixture.call("activity", json!({"mode":"lookup","id":RID})),
        activity::error_reply(Some(Query::Lookup(RID)), "InvalidMetadata"));
    assert_eq!(probe.spawn_count(), 0);
}

#[test]
fn session_journal_actions_match_frozen_python_vectors() {
    use sha2::{Digest, Sha256};
    use crate::read_files::hex_digest;

    let old: Vec<_> = [
        "RUNNING", "COMPLETED", "FAILED", "CANCELLED", "TIMEOUT", "OUTPUT_LIMIT",
        "OUTPUT_INCOMPLETE", "ERROR", "OUTCOME_UNKNOWN", "COMPLETED", "COMPLETED",
    ].into_iter().zip(1..).map(|(status, index)| json!({
        "session_id": format!("{index:048x}"), "status": status, "pid": 100 + index,
        "exit_code": if matches!(index, 1 | 2 | 10) { 0 } else { -1 },
        "captured_bytes": index, "output_incomplete": matches!(index, 7 | 10),
    })).collect();
    let raw = serde_json::to_vec(&json!({"version": 1, "sessions": old})).unwrap();
    let journal = SessionJournal::synthetic(&raw, Box::new(|_| Ok(()))).unwrap();
    let (manager, probe) = review_io_test_manager([Vec::new(), Vec::new()]);
    let (manager, _drain) = manager.with_journal(journal).unwrap();
    let fixture = Fixture::new(manager, FakeDialog(|_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
        assert!(guard());
        Ok(DialogDecision::Approve)
    }));
    let mut previous = fixture.call("previous_sessions", json!({}));
    assert_eq!(previous["status"], "OK");
    assert_eq!(previous["count"], 11);
    assert_eq!(previous["sessions"][0]["status"], "INTERRUPTED_UNKNOWN");
    assert!(previous["sessions"][0]["exit_code"].is_null());
    assert!(previous["sessions"][0].get("request_id").is_none());
    let before = previous.clone();
    // The shared Broker reply validator adds status to list results.
    previous.as_object_mut().unwrap().remove("status");
    previous.sort_all_objects();
    assert_eq!(hex_digest(&Sha256::digest(serde_json::to_vec(&previous).unwrap())),
        "45ccbba5ac842e71c2438ad435bf66aba3f67f28693464d125d3140f8c8ce229");

    let mut args = fixture.command(RID);
    args["background"] = json!(true);
    args["timeout"] = json!(30.0);
    let offered = fixture.call("run_command", args);
    assert_eq!(offered["status"], "REVIEW");
    let pending_id = offered["pending_id"].as_str().unwrap();
    let mut observed = fixture.call("await_command_result", json!({"pending_id": pending_id, "wait_seconds": 0.25}));
    let deadline = Instant::now() + FIXTURE_WAIT;
    while observed["status"] == "PENDING" {
        assert!(Instant::now() < deadline, "synthetic admission did not complete");
        observed = fixture.call("await_command_result", json!({"pending_id": pending_id, "wait_seconds": 0.25}));
    }
    assert_eq!(observed["status"], "RUNNING");
    assert_eq!(probe.resume_count(), 1);
    assert_eq!(fixture.call("previous_sessions", json!({})), before);
    let mut recovery = fixture.call("recovery_overview", json!({}));
    assert_eq!(recovery["count"], 12);
    assert_eq!(recovery["archive_correlation"], "NOT_ENABLED");
    let rows = recovery["sessions"].as_array_mut().unwrap();
    assert_eq!(rows[0]["next_step"], "INSPECT_EFFECTS_MANUALLY");
    assert_eq!(rows[1]["next_step"], "VERIFY_EFFECTS_THEN_CONTINUE");
    assert_eq!(rows[9]["next_step"], "INSPECT_RESULT_AND_EFFECTS");
    assert_eq!(rows[11]["next_step"], "OBSERVE_EXISTING_SESSION");
    assert_eq!(rows[11]["session_id"], observed["session_id"]);
    assert_eq!(rows[11]["request_id"], RID);
    rows[11]["session_id"] = json!("f".repeat(48));
    recovery.sort_all_objects();
    assert_eq!(hex_digest(&Sha256::digest(serde_json::to_vec(&recovery).unwrap())),
        "51e177cc059459b838969d412bc9c9cc9e2918265222b03cf3562b9c4ce622b2");
    let stopped = fixture.call("stop_process_wait",
        json!({"session_id": observed["session_id"], "wait_seconds": FIXTURE_WAIT.as_secs_f64()}));
    assert_eq!(stopped["status"], "CANCELLED");
}

#[test]
fn service_invalid_frame_has_fixed_reply_and_unknown_action_never_dispatches() {
    let fixture = reply_fixtures();
    let service = &fixture.service;
    for frame in [vec![], b"\x01\0\0\0{".to_vec(),
        encode_frame(&json!({"v":1.0,"action":"status","arguments":{},"call_id":RID}), MAX_REPLY).unwrap(),
        encode_frame(&json!({"v":1,"action":"status","arguments":[],"call_id":RID}), MAX_REPLY).unwrap(),
        encode_frame(&json!({"v":1,"action":"status","arguments":{},"call_id":RID,"extra":true}), MAX_REPLY).unwrap(),
    ] {
        assert_eq!(decode_frame(&service.handle(&frame), MAX_REPLY).unwrap(), json!({"v":1,"action":"invalid",
            "call_id":"0".repeat(32), "result":{"status":"DENIED","error":"InvalidBrokerRequest"}}));
    }
    for action in ["unknown", "", "非ASCII"] {
        assert_eq!(fixture.call(action, json!({})), denied("ActionNotAllowed"));
    }
}

#[test]
fn call_guard_denies_replay_during_dispatch_and_fails_closed_at_capacity() {
    let guard = SeenCalls::default();
    let (active, started) = mpsc::sync_channel(1);
    let (release, ready) = mpsc::sync_channel(1);
    let argv = json!({"pending_id":PID, "wait_seconds":0.0});
    thread::scope(|scope| {
        let request = Request::parse(&frame("await_command_result", 0, argv.clone())).unwrap();
        let guard = &guard;
        let worker = scope.spawn(move || guard.respond(request, |_| Some(RID.to_owned()), |_, _| {
            active.send(()).unwrap();
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            Ok(json!({"status":"PENDING"}))
        }));
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let request = Request::parse(&frame("await_command_result", 0, argv)).unwrap();
        let repeated = guard.respond(request, |_| panic!("duplicate lookup"), |_, _| panic!("duplicate dispatch"));
        assert_eq!(result(&repeated, "await_command_result", 0), denied("DuplicateBrokerCall"));
        release.send(()).unwrap();
        assert_eq!(result(&worker.join().unwrap(), "await_command_result", 0)["request_id"], RID);
    });
    for index in 1..MAX_SEEN_CALLS {
        assert_eq!(guard.claim(&format!("{index:032x}")), Ok(()));
    }
    for (id, reason) in [(1, "DuplicateBrokerCall"), (MAX_SEEN_CALLS, "BrokerCallGuardFull")] {
        let request = Request::parse(&frame("status", id, json!({}))).unwrap();
        let frame = guard.respond(request, |_| None, |_, _| panic!("unavailable call guard"));
        assert_eq!(result(&frame, "status", id), denied(reason));
    }
}

#[test]
fn backend_failure_oversized_reply_and_foreign_ids_keep_original_correlation() {
    let seen = SeenCalls::default();
    for (idx, expected, value) in [
        (1, "BrokerBackendFailed", Err(())),
        (2, "BrokerReplyTooLarge", Ok(json!({"status":"OK", "oversized":"x".repeat(MAX_REPLY)}))),
        (3, "BrokerBackendFailed", Ok(json!({"status":"OK", "request_id":PID}))),
        (4, "BrokerBackendFailed", Ok(json!({"status":"OK", "request_id":null}))),
        (5, "BrokerBackendReplyInvalid", Ok(json!({"status":true}))),
    ] {
        let args = json!({"executable":"synthetic","argv":[],"cwd":"synthetic","request_id":RID});
        let request = Request::parse(&frame("run_command_wait", idx, args)).unwrap();
        let reply = seen.respond(request, |_| None, |_, _| value);
        assert_eq!(result(&reply, "run_command_wait", idx), unknown(expected, Some(RID)));
    }
    let request = Request::parse(&frame("request_status", 6, json!({"request_id":RID}))).unwrap();
    let reply = seen.respond(request, |_| None, |_, _| Ok(json!({"status":"UNKNOWN","request_id":PID})));
    assert_eq!(result(&reply, "request_status", 6), unknown("BrokerBackendFailed", Some(RID)));
}

#[test]
fn timeout_validation_accepts_only_proven_tuples_and_bound_ids() {
    let seen = SeenCalls::default();
    let valid = json!({"status":"TIMED_OUT","stage":"FIRST_GUI","reason":"CLOSED","approval_state":"EXPIRED",
        "launch_outcome":"NOT_STARTED","auto_retry":false,"required_action":"REPORT_AND_WAIT",
        "session_id":null,"pending_id":PID,"request_id":RID});
    let mut replies = vec![valid.clone()];
    for (name, value) in [("reason", json!("TIMEOUT")), ("auto_retry", json!(true)), ("extra", json!(0)),
        ("session_id", json!(SID)), ("pending_id", json!(RID)), ("request_id", json!(PID)),
        ("stage", json!("FILE_GUI")), ("launch_outcome", json!("UNKNOWN"))] {
        let mut wrong = valid.clone();
        wrong[name] = value;
        replies.push(wrong);
    }
    for (idx, reply) in replies.into_iter().enumerate() {
        let request = Request::parse(&frame("await_command_result", idx, json!({"pending_id":PID}))).unwrap();
        let frame = seen.respond(request, |_| Some(RID.to_owned()), |_, _| Ok(reply));
        let reply = result(&frame, "await_command_result", idx);
        match idx {
            0 => assert_eq!(reply, valid),
            6 => assert_eq!(reply, unknown("BrokerBackendFailed", Some(RID))),
            _ => assert_eq!(reply, unknown("BrokerBackendReplyInvalid", Some(RID))),
        }
    }
}

#[test]
fn only_approval_spawns_and_observers_never_offer_again() {
    for (decision, status, spawns) in [(DialogDecision::Approve, "COMPLETED", 1),
        (DialogDecision::Deny, "DENIED", 0), (DialogDecision::Closed, "TIMED_OUT", 0)] {
        let (fixture, probe) = Fixture::controlled(decision);
        let mut args = fixture.command(RID);
        args["background"] = json!(true);
        let reply = fixture.call("run_command", args.clone());
        assert_eq!(reply["status"], "REVIEW");
        assert_eq!(reply["request_id"], RID);
        assert!(reply["expires_at"].as_f64().unwrap() > 0.0);
        let id = reply["pending_id"].as_str().unwrap();
        let mut observed = fixture.call("await_command_result", json!({"pending_id":id,"wait_seconds":3.0}));
        let deadline = Instant::now() + Duration::from_secs(15);
        while matches!(observed["status"].as_str(), Some("PENDING" | "RUNNING")) {
            assert!(Instant::now() < deadline, "synthetic output did not become terminal");
            observed = fixture.call("await_command_result", json!({"pending_id":id,"wait_seconds":0.25}));
        }
        assert_eq!(observed["status"], status);
        assert_eq!(observed["request_id"], RID);
        assert_eq!(observed["pending_id"], id);
        if status == "TIMED_OUT" { assert_eq!(observed["reason"], "CLOSED"); }
        let status_reply = fixture.call("review_status", json!({"pending_id":id}));
        assert_eq!(status_reply["status"], if spawns == 1 { "RUNNING" } else { status });
        let second_offer = fixture.call("run_command", args);
        assert_eq!(second_offer, reply);
        let requested = fixture.call("request_status", json!({"request_id":RID}));
        assert_eq!(requested["request_id"], RID);
        assert_eq!(requested["status"], status);
        assert_eq!(probe.spawn_count(), spawns);
        assert_eq!(probe.resume_count(), spawns);
    }
}

#[test]
fn busy_withdraws_new_review_and_wait_budget_does_not_retire_the_original() {
    let (manager, probe) = review_test_manager(None, None);
    let (entered, shown) = mpsc::sync_channel(1);
    let (release, blocked) = mpsc::sync_channel(1);
    let blocked = Mutex::new(blocked);
    let fixture = Fixture::new(manager, FakeDialog(move |_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
        assert!(guard());
        entered.send(()).unwrap();
        blocked.lock().unwrap().recv_timeout(Duration::from_secs(4)).unwrap();
        Ok(DialogDecision::Deny)
    }));
    let mut first = fixture.command(RID);
    first["wait_seconds"] = json!(0.01);
    let began = Instant::now();
    let pending = fixture.call("run_command_wait", first);
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(pending["status"], "PENDING");
    assert_eq!(pending["request_id"], RID);
    let id = pending["pending_id"].as_str().unwrap();
    shown.recv_timeout(Duration::from_secs(2)).unwrap();
    let mut second = fixture.command(PID);
    second["background"] = json!(true);
    assert_eq!(fixture.call("run_command", second.clone()), json!({"request_id":PID,"status":"ERROR",
        "error":"OwnerReviewUnavailable","reason":"REVIEW_BUSY","launch_outcome":"NOT_STARTED","auto_retry":false}));
    let request = fixture.call("request_status", json!({"request_id":PID}));
    assert_eq!(request["status"], "UNKNOWN");
    assert_eq!(fixture.call("review_status", json!({"pending_id":id}))["status"], "PENDING");
    assert_eq!(fixture.call("await_command_result", json!({"pending_id":id,"wait_seconds":0.01}))["status"], "PENDING");
    release.send(()).unwrap();
    assert_eq!(fixture.call("await_command_result", json!({"pending_id":id,"wait_seconds":2}))["status"], "DENIED");
    assert_eq!(fixture.call("run_command", second)["error"], "PermissionError");
    assert_eq!(probe.spawn_count(), 0);
}

#[test]
fn command_and_file_reviews_share_the_single_window_slot() {
    struct BlockingDialogs {
        entered: mpsc::SyncSender<&'static str>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl BlockingDialogs {
        fn hold(&self, kind: &'static str, guard: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            assert!(guard());
            self.entered.send(kind).unwrap();
            self.release.lock().unwrap().recv_timeout(Duration::from_secs(4)).unwrap();
            Ok(DialogDecision::Deny)
        }
    }

    impl OwnerDialog for BlockingDialogs {
        fn show(&self, _: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            self.hold("command", guard)
        }

        fn show_file(&self, input: FileDialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            assert!(matches!(input.proposal, FileProposal::Directory { .. }));
            self.hold("file", guard)
        }
    }

    let (manager, probe) = review_test_manager(None, None);
    let (entered, shown) = mpsc::sync_channel(1);
    let (send, release) = mpsc::sync_channel(1);
    let fixture = Fixture::new(manager, BlockingDialogs { entered, release: Mutex::new(release) });
    let target = format!("{}\\B9aTestDir", fixture.cwd);
    let make_directory = || fixture.call("create_directory", json!({"path":target}));
    let mut command = fixture.command(RID);
    command["wait_seconds"] = json!(0.01);
    let pending = fixture.call("run_command_wait", command);
    assert_eq!(pending["status"], "PENDING");
    assert_eq!(shown.recv_timeout(Duration::from_secs(2)).unwrap(), "command");
    let unavailable = json!({"status":"ERROR","error":"ReviewUnavailable","write_outcome":"NOT_STARTED",
        "auto_retry":false,"required_action":"REPORT_AND_WAIT"});
    assert_eq!(make_directory(), unavailable);
    send.send(()).unwrap();
    let pending_id = pending["pending_id"].as_str().unwrap();
    assert_eq!(fixture.call("await_command_result", json!({"pending_id":pending_id,"wait_seconds":2}))["status"], "DENIED");

    thread::scope(|scope| {
        let file = scope.spawn(make_directory);
        assert_eq!(shown.recv_timeout(Duration::from_secs(2)).unwrap(), "file");
        assert_eq!(fixture.call("create_file", json!({"path":target,"content":"synthetic"})), unavailable);
        let mut command = fixture.command(PID);
        command["background"] = json!(true);
        assert_eq!(fixture.call("run_command", command), json!({"request_id":PID,"status":"ERROR",
            "error":"OwnerReviewUnavailable","reason":"REVIEW_BUSY","launch_outcome":"NOT_STARTED","auto_retry":false}));
        send.send(()).unwrap();
        assert_eq!(file.join().unwrap(), json!({"status":"DENIED","outcome":"NOT_STARTED"}));
    });
    assert_eq!(probe.spawn_count(), 0);
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn invalid_wait_values_are_rejected_before_any_admission_or_stop() {
    let (fixture, probe) = Fixture::controlled(DialogDecision::Approve);
    for seconds in [-0.1, 90.01, 900.0] {
        let mut run = fixture.command(RID);
        run["wait_seconds"] = json!(seconds);
        assert_eq!(fixture.call("run_command_wait", run), json!({"request_id":RID,"status":"ERROR","error":"InvalidWaitSeconds"}));
        assert_eq!(fixture.call("await_command_result", json!({"pending_id":PID,"wait_seconds":seconds}))["error"], "InvalidWaitSeconds");
        assert_eq!(fixture.call("await_process_output", json!({"session_id":SID,"wait_seconds":seconds}))["error"], "ValueError");
        assert_eq!(fixture.call("stop_process_wait", json!({"session_id":SID,"wait_seconds":seconds}))["error"], "InvalidWaitSeconds");
    }
    assert_eq!(probe.spawn_count(), 0);
    assert_eq!(fixture.call("request_status", json!({"request_id":RID}))["status"], "UNKNOWN");
}

#[test]
fn read_stop_wait_and_listing_project_the_same_running_job() {
    let (manager, probe) = review_io_test_manager([vec![b'x'; 4103], vec![b'y'; 5]]);
    let fixture = Fixture::new(manager, FakeDialog(|_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
        assert!(guard());
        Ok(DialogDecision::Approve)
    }));
    let mut run = fixture.command(RID);
    run["timeout"] = json!(30.0);
    run["wait_seconds"] = json!(0.02);
    let mut running = fixture.call("run_command_wait", run);
    if running["status"] == "PENDING" {
        let pending_id = running["pending_id"].as_str().unwrap();
        // Wait for synthetic admission to complete before measuring the job's
        // fractional wait. Startup includes durable I/O on a shared test host.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = fixture.call("review_status", json!({"pending_id":pending_id}));
            if status["status"] == "RUNNING" { break; }
            assert_eq!(status["status"], "PENDING");
            assert!(Instant::now() < deadline, "synthetic admission did not complete");
            thread::sleep(Duration::from_millis(10));
        }
        running = fixture.call("await_command_result", json!({"pending_id":pending_id,"wait_seconds":0.0}));
    }
    assert_eq!(running["status"], "RUNNING");
    let sid = running["session_id"].as_str().unwrap();
    assert_eq!(SessionId::parse_wire(sid).unwrap().wire(), sid);
    assert!(SessionId::parse_wire(&"A".repeat(48)).is_none());
    assert!(SessionId::parse_wire(&sid[..47]).is_none());
    let began = Instant::now();
    let waited = fixture.call("await_process_output", json!({"session_id":sid,"wait_seconds":0.05}));
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(waited["status"], "RUNNING");
    assert_eq!(waited["pid"], 4242);
    assert_eq!(waited["session_id"], sid);

    let listing = fixture.call("list_sessions", json!({}));
    assert_eq!(listing["status"], "OK");
    assert_eq!(listing["count"], 1);
    assert_eq!(listing["sessions"][0]["pid"], 4242);
    assert_eq!(listing["sessions"][0]["session_id"], sid);
    let stopped = fixture.call("stop_process_wait", json!({"session_id":sid,"wait_seconds":15.0}));
    assert_eq!(stopped["status"], "CANCELLED");
    assert_eq!(stopped["stop_request_status"], "CANCELLING");
    assert_eq!(stopped["returned_bytes"], 4108);
    assert_eq!(stopped["captured_bytes"], 4108);
    let sliced = fixture.call("read_process_output", json!({"session_id":sid,"offset":3}));
    assert_eq!(sliced["next_offset"], 4108);
    assert_eq!(sliced["returned_bytes"], 4105);
    assert_eq!(sliced["chunks"][0]["offset"], 3);
    let stopped_again = fixture.call("stop_process", json!({"session_id":sid}));
    assert_eq!(stopped_again, json!({"session_id":sid,"status":"CANCELLED","already_finished":true}));
    assert_eq!(probe.spawn_count(), 1);
}

#[test]
fn unknown_launch_blocks_same_fingerprint_before_another_review() {
    let (manager, probe) = review_test_manager(Some(LaunchPhase::Spawning), None);
    let shown = Arc::new(AtomicUsize::new(0));
    let calls = shown.clone();
    let fixture = Fixture::new(manager, FakeDialog(move |_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
        assert!(guard());
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(DialogDecision::Approve)
    }));
    let mut first = fixture.command(RID);
    first["background"] = json!(true);
    let submitted = fixture.call("run_command", first);
    assert_eq!(submitted["status"], "REVIEW");
    let pending_id = submitted["pending_id"].as_str().unwrap();
    assert_eq!(fixture.call("await_command_result", json!({"pending_id":pending_id,"wait_seconds":15.0}))["status"], "OUTCOME_UNKNOWN");
    let mut second = fixture.command(PID);
    second["background"] = json!(true);
    assert_eq!(fixture.call("run_command", second), json!({"request_id":PID,
        "status":"DENY_DUPLICATE_UNKNOWN","error":"PossibleDuplicateLaunchOutcomeUnknown"}));
    assert_eq!(fixture.call("request_status", json!({"request_id":PID}))["status"], "UNKNOWN");
    assert_eq!(shown.load(Ordering::Relaxed), 1);
    assert_eq!(probe.spawn_count(), 1);
}

#[test]
fn previous_output_and_recovery_need_the_archive_and_a_verified_owner() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use crate::output_archive::OutputArchive;

    // Without the Owner's opt-in there is no archive to read.
    let plain = reply_fixtures();
    assert_eq!(plain.call("previous_output", json!({})), json!({"status": "DENY", "error": "ArchiveNotEnabled"}));
    assert_eq!(plain.call("previous_output", json!({"session_id": SID})), json!({"status": "DENY", "error": "ArchiveNotEnabled"}));

    const NOW: u64 = 1_800_000_000;
    let sid = |index: u32| format!("{index:048x}");
    let rid = |index: u32| format!("{index:032x}");
    let record = |index: u32, status: &str, exit: Value, out: &[u8]| json!({
        "request_id": rid(index), "session_id": sid(index), "status": status, "exit_code": exit,
        "captured_bytes": out.len(), "output_incomplete": false, "saved_at": NOW, "archived_truncated": false,
        "chunks": if out.is_empty() { json!([]) } else { json!([{"offset": 0, "stream": "stdout", "data_base64": STANDARD.encode(out)}]) },
    });
    let archive = serde_json::to_vec(&json!({"version": 1, "results": [
        record(1, "RUNNING", Value::Null, b"half"), record(2, "COMPLETED", json!(0), b"secret\n"),
        record(9, "FAILED", json!(1), b""),
    ]})).unwrap();
    let journal = serde_json::to_vec(&json!({"version": 1, "sessions": [
        {"session_id": sid(1), "status": "RUNNING", "pid": 1, "exit_code": null, "captured_bytes": 4, "output_incomplete": false},
        {"session_id": sid(2), "status": "FAILED", "pid": 2, "exit_code": 1, "captured_bytes": 7, "output_incomplete": false},
    ]})).unwrap();
    let mut journal = SessionJournal::synthetic(&journal, Box::new(|_| Ok(()))).unwrap();
    journal.archive = Some(OutputArchive::synthetic(Some(&archive), Box::new(|| Ok(NOW)), Box::new(|_| Ok(()))).unwrap());
    let (manager, _) = review_test_manager(None, None);
    let (manager, _drain) = manager.with_journal(journal).unwrap();
    let watch = SessionWatch::ready_for_test(7);
    let cwd = fixture().to_str().unwrap().to_owned();
    let roots = CommandRoots::from_paths(std::slice::from_ref(&cwd), &[]).unwrap();
    let review = OwnerReview::for_test(Arc::new(PendingReviews::default()), manager, watch.clone(),
        FakeDialog(|_: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)| -> Result<DialogDecision, DialogError> {
            panic!("reading saved output never opens a review window")
        }));
    let fixture = Fixture { service: BrokerService::new(BrokerPolicy::new(roots), review), ids: AtomicUsize::new(1), cwd };

    let index = fixture.call("previous_output", json!({}));
    assert_eq!(index["status"], "OK");
    assert_eq!(index["count"], 3);
    assert_eq!(index["sessions"][0]["status"], "INTERRUPTED_UNKNOWN");
    assert!(index["sessions"].as_array().unwrap().iter().all(|row| row.get("stdout").is_none() && row.get("chunks").is_none()));
    let one = fixture.call("previous_output", json!({"session_id": sid(2)}));
    assert_eq!((one["status"].as_str(), one["stdout"].as_str(), one["request_id"].as_str()),
        (Some("COMPLETED"), Some("secret\n"), Some(rid(2).as_str())));
    assert_eq!(fixture.call("previous_output", json!({"session_id": SID})), json!({"status": "UNKNOWN", "session_id": SID}));
    assert_eq!(fixture.call("previous_output", json!({"session_id": "x"})), denied("InvalidBrokerArguments"));

    let recovery = fixture.call("recovery_overview", json!({}));
    assert_eq!((recovery["output_archive"].as_str(), recovery["archive_correlation"].as_str()), (Some("ENABLED"), Some("AVAILABLE")));
    let rows = recovery["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["request_id"], rid(1));
    assert_eq!(rows[0]["correlation"], "EXISTING_ARCHIVE_REQUEST_ID");
    assert!(rows[0].get("evidence_conflict").is_none(), "an interrupted record is not a conflict");
    assert_eq!(rows[1]["evidence_conflict"], true);
    assert_eq!(rows[1]["next_step"], "INSPECT_EFFECTS_MANUALLY");
    assert_eq!((rows[2]["origin"].as_str(), rows[2]["status"].as_str(), rows[2]["archive_status"].as_str()),
        (Some("ARCHIVE_ONLY"), Some("OUTCOME_UNKNOWN"), Some("FAILED")));
    assert!(rows.iter().all(|row| row["auto_retry"] == false && row.get("stdout").is_none()));

    // The Owner is no longer verified: no output and no archive request IDs.
    watch.close_for_test();
    for args in [json!({}), json!({"session_id": sid(2)})] {
        assert_eq!(fixture.call("previous_output", args), json!({"status": "DENY", "error": "OwnerAuthorizationRequired"}));
    }
    let recovery = fixture.call("recovery_overview", json!({}));
    assert_eq!(recovery["archive_correlation"], "OWNER_AUTHORIZATION_REQUIRED");
    assert_eq!(recovery["count"], 2);
    assert!(recovery["sessions"].as_array().unwrap().iter().all(|row| row.get("request_id").is_none()));
}

#[test]
fn command_receipts_synthetic_broker_emits_one_terminal_receipt_not_a_poll_sample() {
    use crate::command_receipts::{Lookup,Outcome,synthetic::{self,Arming,FakeDisk,Origin,Store,StopResult,TEST_NOW}};
    let mut baseline=None;
    for (origin,arming,expected) in [
        (Origin::Local,Arming::Off,false),
        (Origin::Tunnel,Arming::ExplicitLocal,false),
        (Origin::Unverified,Arming::ExplicitLocal,false),
        (Origin::Local,Arming::ExplicitLocal,true),
    ] {
        let disk=Arc::new(Mutex::new(FakeDisk::default()));
        let (mut manager,probe)=review_test_manager(None,None);
        let mut worker=synthetic::arm(arming,Store::new(disk.clone()),Arc::default(),||Some(TEST_NOW))
            .map(|(capture,worker)| {manager.attach_receipt_fixture(capture);worker});
        let mut fixture=Fixture::new(manager,FakeDialog(|_:DialogInput<'_>,_:&mut(dyn FnMut()->bool+Send)|Ok(DialogDecision::Approve)));
        fixture.service.backend.set_receipt_origin(origin);
        let mut command=fixture.command(RID);
        command["background"]=json!(true);
        command["argv"]=json!(["SYNTHETIC-DO-NOT-PERSIST-ARGUMENT"]);
        let offered=fixture.call("run_command",command.clone());
        assert_eq!(offered["status"],"REVIEW");
        let reviewed=fixture.review_when_ready(&offered["pending_id"]);
        assert_eq!(reviewed["status"],"RUNNING");
        let awaited=fixture.call("await_command_result",json!({
            "pending_id":offered["pending_id"],"wait_seconds":2.0}));
        assert_eq!(awaited["status"],"COMPLETED");
        let mut snapshot=fixture.call("request_status",json!({"request_id":RID}));
        for _ in 0..20 {assert_eq!(fixture.call("request_status",json!({"request_id":RID})),snapshot);}
        assert_eq!(fixture.call("run_command",command)["pending_id"],offered["pending_id"]);
        assert!(fixture.service.shutdown().is_ok());
        assert_eq!(probe.resume_count(),1);
        // Compare the actual response from the OFF fixture with the other
        // routes after removing just the freshly generated session identifier.
        snapshot.as_object_mut().unwrap().remove("session_id");
        if let Some(baseline)=&baseline {assert_eq!(&snapshot,baseline);} else {baseline=Some(snapshot);}
        if let Some(worker)=worker.as_mut(){assert_eq!(worker.stop(),StopResult::Drained);}
        let f=disk.lock().unwrap();
        assert_eq!(f.writes,usize::from(expected));
        if expected {
            let bytes=f.bytes.as_ref().unwrap();
            let v:Value=serde_json::from_slice(bytes).unwrap();
            assert_eq!(v,json!({"records":[{"version":1,"kind":"command_request",
                "request_id":RID,"outcome":"COMPLETED","observed_at_utc":TEST_NOW}]}));
        } else {
            assert!(f.bytes.is_none());
            assert_eq!(f.reads,0);
        }
        drop(f);
        // New reader and no worker: the lookup comes from fake published bytes.
        assert_eq!(Store::new(disk).lookup(RID,TEST_NOW+1),Ok(if expected {
            Lookup::Found{outcome:Outcome::Completed,observed_at_utc:TEST_NOW}
        } else { Lookup::NotFound }));
    }
}

#[test]
fn command_receipts_synthetic_broker_monitor_unknown_is_never_promoted() {
    use crate::command_receipts::{Lookup,Outcome,synthetic::{self,Arming,FakeDisk,Origin,Store,StopResult,TEST_NOW}};
    let disk=Arc::new(Mutex::new(FakeDisk::default()));
    let (mut manager,probe)=crate::broker_runner::tests::review_finish_unknown_test_manager();
    let (capture,mut worker)=synthetic::arm(Arming::ExplicitLocal,Store::new(disk.clone()),Arc::default(),||Some(TEST_NOW)).unwrap();
    manager.attach_receipt_fixture(capture);
    let mut fixture=Fixture::new(manager,FakeDialog(|_:DialogInput<'_>,_:&mut(dyn FnMut()->bool+Send)|Ok(DialogDecision::Approve)));
    fixture.service.backend.set_receipt_origin(Origin::Local);
    let mut command=fixture.command(RID);
    command["background"]=json!(false);
    let offered=fixture.call("run_command",command.clone());
    assert_eq!(offered["status"],"REVIEW");
    let reply=fixture.call("await_command_result",json!({"pending_id":offered["pending_id"],"wait_seconds":3.0}));
    assert_eq!(reply["status"],"OUTCOME_UNKNOWN");
    assert_eq!(fixture.call("request_status",json!({"request_id":RID}))["status"],"OUTCOME_UNKNOWN");
    let _=fixture.call("run_command",command);
    assert!(fixture.service.shutdown().is_err());
    assert_eq!(probe.resume_count(),1);
    assert_eq!(worker.stop(),StopResult::Drained);
    assert_eq!(Store::new(disk).lookup(RID,TEST_NOW),Ok(Lookup::Found{
        outcome:Outcome::OutcomeUnknown,observed_at_utc:TEST_NOW}));
}

#[test]
fn command_receipts_synthetic_broker_deny_and_resume_without_handoff_have_no_receipt() {
    use crate::command_receipts::{Lookup,synthetic::{self,Arming,FakeDisk,Origin,Store,StopResult,TEST_NOW}};
    for (decision,failure,wire,resumed) in [
        (DialogDecision::Deny,None,"DENIED",0),
        (DialogDecision::Approve,Some(LaunchPhase::Resumed),"OUTCOME_UNKNOWN",1),
    ] {
        let disk=Arc::new(Mutex::new(FakeDisk::default()));
        let (mut manager,probe)=review_test_manager(failure,None);
        let (capture,mut worker)=synthetic::arm(Arming::ExplicitLocal,Store::new(disk.clone()),Arc::default(),||Some(TEST_NOW)).unwrap();
        manager.attach_receipt_fixture(capture);
        let mut fixture=Fixture::new(manager,FakeDialog(move|_:DialogInput<'_>,_:&mut(dyn FnMut()->bool+Send)|Ok(decision)));
        fixture.service.backend.set_receipt_origin(Origin::Local);
        let mut command=fixture.command(RID);
        command["background"]=json!(false);
        let offered=fixture.call("run_command",command.clone());
        assert_eq!(offered["status"],"REVIEW");
        assert_eq!(fixture.review_when_ready(&offered["pending_id"])["status"],wire);
        if resumed==1 {
            assert_eq!(fixture.call("request_status",json!({"request_id":RID}))["status"],wire);
        }
        let _=fixture.call("run_command",command);
        let _=fixture.service.shutdown(); // the failed launch is still handled by the original guard
        assert_eq!(probe.resume_count(),resumed);
        assert_eq!(worker.stop(),StopResult::Drained);
        assert_eq!(disk.lock().unwrap().reads,0);
        // Resumed-without-handoff is not a claim that nothing happened.
        assert_eq!(Store::new(disk).lookup(RID,TEST_NOW),Ok(Lookup::NotFound));
    }
}

#[test]
fn command_receipts_synthetic_broker_two_near_simultaneous_finishes_both_save() {
    use crate::command_receipts::{Lookup,Outcome,synthetic::{self,Arming,FakeDisk,Origin,Store,StopResult,TEST_NOW}};
    let disk=Arc::new(Mutex::new(FakeDisk::default()));
    let (mut manager,probe)=review_io_test_manager([Vec::new(),Vec::new()]);
    let (capture,mut worker)=synthetic::arm(Arming::ExplicitLocal,Store::new(disk.clone()),
        Arc::default(),||Some(TEST_NOW)).unwrap();
    manager.attach_receipt_fixture(capture.clone());
    let mut fixture=Fixture::new(manager,FakeDialog(|_:DialogInput<'_>,_:&mut(dyn FnMut()->bool+Send)|Ok(DialogDecision::Approve)));
    fixture.service.backend.set_receipt_origin(Origin::Local);
    let mut pending=Vec::new();
    for id in [RID,PID] {
        let mut command=fixture.command(id);
        command["background"]=json!(true);
        command["argv"]=json!([id]);
        let offered=fixture.call("run_command",command);
        assert_eq!(offered["status"],"REVIEW");
        let reviewed=fixture.review_when_ready(&offered["pending_id"]);
        assert_eq!(reviewed["status"],"RUNNING");
        pending.push(offered["pending_id"].clone());
    }
    assert_eq!(probe.resume_count(),2);
    // One synthetic transition makes both distinct job monitors observe exit.
    probe.finish();
    for id in pending {
        let completed=fixture.call("await_command_result",json!({"pending_id":id,"wait_seconds":2.0}));
        assert_eq!(completed["status"],"COMPLETED");
    }
    assert!(fixture.service.shutdown().is_ok());
    assert_eq!(worker.stop(),StopResult::Drained);
    assert_eq!(capture.unconfirmed_count(),0);
    assert_eq!(disk.lock().unwrap().writes,2);
    let store=Store::new(disk);
    for id in [RID,PID] {
        assert_eq!(store.lookup(id,TEST_NOW),Ok(Lookup::Found{
            outcome:Outcome::Completed,observed_at_utc:TEST_NOW}));
    }
}


#[test]
fn command_receipts_unified_broker_first_pending_and_original_handoff_win() {
    use crate::command_receipts::{Lookup, Outcome, synthetic::{self, FakeDisk, Origin, Store, StopResult,
        TEST_NOW, unified::{self, Answer, Peer, Process}}};
    for (initial_proof, invalidate_before, restart_after, want_receipt) in [
        (false, false, false, false), // duplicate with proof cannot upgrade
        (true, false, false, true),   // duplicate without proof cannot downgrade
        (true, true, false, false),   // pending is not handoff; loss while approval is open
        (true, false, true, true),   // already handed off; successor cannot save
    ] {
        let broker = Process(1, 11);
        let client = Process(2, 22);
        let host = Process(3, 33);
        let gate = unified::arm(true, broker, client).unwrap();
        let peer = Peer { process: host, parent: client, same_owner: true, in_exact_job: true,
            pinned_image: true, live: true };
        let proof = gate.attest(peer, 1, Answer { broker, challenge: 1, process: host, elapsed_ms: 1 });
        assert!(matches!(proof, Origin::VerifiedTunnel(_)));

        let disk = Arc::new(Mutex::new(FakeDisk::default()));
        let revocation = gate.clone();
        let (mut manager, probe) = review_io_test_manager([Vec::new(), Vec::new()]);
        let (write_started, write_seen) = std::sync::mpsc::channel();
        let (release_write, unblock_write) = std::sync::mpsc::channel();
        let mut store = Store::new(disk.clone());
        store.pause_publish = Some((write_started, unblock_write));
        let (capture, mut worker) = synthetic::arm_unified(Some(gate.clone()), store, Arc::default(),
            || Some(TEST_NOW)).unwrap();
        manager.attach_receipt_fixture(capture);
        let mut fixture = Fixture::new(manager, FakeDialog(move |_:DialogInput<'_>,_:&mut(dyn FnMut()->bool+Send)| {
            if invalidate_before { revocation.invalidate(); }
            Ok(DialogDecision::Approve)
        }));
        fixture.service.backend.set_receipt_origin(if initial_proof { proof.clone() } else { Origin::Unverified });
        let mut command = fixture.command(RID);
        command["background"] = json!(true);
        let offered = fixture.call("run_command", command.clone());
        assert_eq!(offered["status"], "REVIEW");
        fixture.service.backend.set_receipt_origin(if initial_proof { Origin::Unverified } else { proof });
        assert_eq!(fixture.call("run_command", command.clone())["pending_id"], offered["pending_id"]);
        let reviewed = fixture.review_when_ready(&offered["pending_id"]);
        assert_eq!(reviewed["status"], "RUNNING");

        let later = if restart_after {
            gate.invalidate();
            let replacement = Process(4, 44);
            let origin = gate.attest(Peer { process: replacement, ..peer }, 2,
                Answer { broker, challenge: 2, process: replacement, elapsed_ms: 1 });
            assert!(matches!(origin, Origin::Unverified));
            fixture.service.backend.set_receipt_origin(origin);
            let mut next = fixture.command(PID);
            next["background"] = json!(true);
            let offered = fixture.call("run_command", next);
            assert_eq!(offered["status"], "REVIEW");
            assert_eq!(fixture.review_when_ready(&offered["pending_id"])["status"], "RUNNING");
            Some(offered["pending_id"].clone())
        } else { None };
        probe.finish();
        for id in std::iter::once(offered["pending_id"].clone()).chain(later) {
            assert_eq!(fixture.call("await_command_result", json!({"pending_id":id,"wait_seconds":3.0}))["status"],
                "COMPLETED");
        }
        for _ in 0..20 {
            assert_eq!(fixture.call("request_status", json!({"request_id":RID}))["status"], "COMPLETED");
        }
        assert_eq!(fixture.call("run_command", command)["pending_id"], offered["pending_id"]);
        assert!(fixture.service.shutdown().is_ok());
        if want_receipt {
            write_seen.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            release_write.send(()).unwrap();
        }
        assert_eq!(worker.stop(), StopResult::Drained);
        assert_eq!(probe.resume_count(), 1 + usize::from(restart_after));
        assert_eq!(disk.lock().unwrap().writes, usize::from(want_receipt));
        let migrated = Store::new(disk);
        assert_eq!(migrated.lookup(RID, TEST_NOW), Ok(if want_receipt {
            Lookup::Found { outcome: Outcome::Completed, observed_at_utc: TEST_NOW }
        } else { Lookup::NotFound }));
        assert_eq!(migrated.lookup(PID, TEST_NOW), Ok(Lookup::NotFound));
    }
}


#[test]
fn command_receipt_status_passes_host_wire_and_preserves_off_bytes() {
    use crate::{broker_wire::{Observation, PreparedCall, ReadCall}, command_receipts::{Outcome, Receipt}};
    let mut f = reply_fixtures();
    let args = json!({"request_id":RID});
    let request = frame("request_status", 0x99, args);
    let expected = encode_frame(&json!({"v":VERSION,"action":"request_status","call_id":format!("{:032x}",0x99),
        "result":{"status":"UNKNOWN","request_id":RID}}), MAX_REPLY).unwrap();
    assert_eq!(f.service.handle(&request), expected);
    f.service.backend.test_receipt_lookup = Some(Box::new(|id| match id {
        RID => Ok(Some(Receipt::new(id, Outcome::ReviewExpired, 123).unwrap())),
        PID => Ok(None),
        _ => Err(()),
    }));
    let wire = PreparedCall::new(&"a".repeat(32), ReadCall::RequestStatus(RID)).unwrap()
        .exchange_once(|bytes| Ok(f.service.handle(bytes)));
    let Observation::Reply(value) = wire else { panic!("receipt did not pass Host reply validation"); };
    assert_eq!(Value::Object(value), json!({"request_id":RID,"status":"RECORDED",
        "recorded_outcome":"REVIEW_EXPIRED","observed_at_utc":123,"source":"RECEIPT",
        "origin_verified":false,"auto_retry":false}));
    assert_eq!(f.call("request_status", json!({"request_id":PID})),
        json!({"status":"UNKNOWN","request_id":PID,"receipt":"NOT_FOUND"}));
    let missing = "4".repeat(32);
    assert_eq!(f.call("request_status", json!({"request_id":missing})),
        json!({"status":"UNKNOWN","request_id":missing,"receipt":"UNAVAILABLE"}));
}

#[test]
fn command_receipt_status_never_looks_up_pending_or_retained_requests() {
    let (manager, probe) = review_io_test_manager([Vec::new(), Vec::new()]);
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let mut f = Fixture::new(manager, FakeDialog(move |_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
        assert!(guard());
        wait.lock().unwrap().recv_timeout(FIXTURE_WAIT).unwrap();
        Ok(DialogDecision::Approve)
    }));
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    f.service.backend.test_receipt_lookup = Some(Box::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Err(())
    }));
    let mut args = f.command(RID);
    args["background"] = json!(true);
    let offer = f.call("run_command", args);
    assert_eq!(offer["status"],"REVIEW");
    let pending = f.call("request_status", json!({"request_id":RID}));
    release.send(()).unwrap();
    assert_eq!(pending["status"],"PENDING");
    assert_eq!(f.review_when_ready(&offer["pending_id"])["status"],"RUNNING");
    probe.finish();
    let deadline = Instant::now() + FIXTURE_WAIT;
    loop {
        let reply = f.call("request_status", json!({"request_id":RID}));
        if reply["status"] == "COMPLETED" { break; }
        assert_eq!(reply["status"],"RUNNING");
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "opens a native private snapshot and a synthetic lease under target"]
fn command_receipts_live_reopens_completed_and_denied_without_running_again() {
    use crate::{command_receipts::live::Worker, owner_storage::ensure_owner_storage};
    const DENIED_ID: &str = "bb111111111111111111111111111111";
    const MISSING_ID: &str = "cc111111111111111111111111111111";
    let parent = fixture();
    let storage = ensure_owner_storage(&parent).expect("synthetic Owner storage");
    let lease_name = format!(r"Local\SoraCommanderReceiptRestart.{}",
        parent.file_name().unwrap().to_string_lossy());
    let (worker, ingress) = Worker::start_native_fixture(storage.clone(), lease_name.clone());
    let shown = Arc::new(AtomicUsize::new(0));
    let shown_in_dialog = shown.clone();
    let (manager, probe) = review_test_manager(None, None);
    let mut first = Fixture::new(manager, FakeDialog(
        move |_: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)| {
            Ok(if shown_in_dialog.fetch_add(1, Ordering::SeqCst) == 0 {
                DialogDecision::Approve
            } else {
                DialogDecision::Deny
            })
        },
    ));
    assert!(first.service.set_command_receipts(ingress.clone()));
    let mut command = first.command(RID);
    command["background"] = json!(true);
    let submitted = first.call("run_command", command);
    assert_eq!(submitted["status"], "REVIEW");
    assert_eq!(first.review_when_ready(&submitted["pending_id"])["status"], "RUNNING");
    let completed = first.call("await_command_result",
        json!({"pending_id":submitted["pending_id"],"wait_seconds":2.0}));
    assert_eq!(completed["status"], "COMPLETED");
    let mut denied = first.command(DENIED_ID);
    denied["background"] = json!(true);
    let submitted = first.call("run_command", denied);
    assert_eq!(submitted["status"], "REVIEW");
    assert_eq!(first.review_when_ready(&submitted["pending_id"])["status"], "DENIED");

    // Completion is visible to the service before the monitor necessarily
    // enqueues its receipt. Observe both publications before closing ingress.
    let deadline = Instant::now() + FIXTURE_WAIT;
    while worker.published_count() < 2 {
        assert!(Instant::now() < deadline, "synthetic receipt publication deadline");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(probe.resume_count(), 1);
    assert_eq!(shown.load(Ordering::SeqCst), 2);
    assert!(first.service.shutdown().is_ok());
    drop(first);
    drop(ingress);
    assert_eq!(worker.stop(), 0);

    let (worker, ingress) = Worker::start_native_fixture(storage, lease_name);
    let unexpected = Arc::new(AtomicUsize::new(0));
    let unexpected_in_dialog = unexpected.clone();
    let (manager, probe) = review_test_manager(None, None);
    let mut second = Fixture::new(manager, FakeDialog(
        move |_: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)| {
            unexpected_in_dialog.fetch_add(1, Ordering::SeqCst);
            Ok(DialogDecision::Deny)
        },
    ));
    assert!(second.service.set_command_receipts(ingress));
    for (id, outcome) in [(RID, "COMPLETED"), (DENIED_ID, "DENIED")] {
        let response = second.call("request_status", json!({"request_id":id}));
        assert_eq!(response["request_id"], id);
        assert_eq!(response["status"], "RECORDED");
        assert_eq!(response["recorded_outcome"], outcome);
        assert_eq!(response["source"], "RECEIPT");
        assert_eq!(response["origin_verified"], false);
        assert_eq!(response["auto_retry"], false);
        assert!(response["observed_at_utc"].as_u64().is_some());
    }
    assert_eq!(second.call("request_status", json!({"request_id":MISSING_ID})),
        json!({"request_id":MISSING_ID,"status":"UNKNOWN","receipt":"NOT_FOUND"}));
    assert_eq!(probe.resume_count(), 0);
    assert_eq!(unexpected.load(Ordering::SeqCst), 0);
    assert!(second.service.shutdown().is_ok());
    drop(second);
    assert_eq!(worker.stop(), 0);
}


#[test]
#[ignore = "opens a native private snapshot and a synthetic lease under target"]
fn command_receipts_live_reopens_cancelled_after_broker_shutdown() {
    use crate::{command_receipts::live::Worker, owner_storage::ensure_owner_storage};

    // Keep this fixture tied to Native::shutdown without starting a Broker
    // listener: no closure before the jobs are stopped, and one stop after.
    let native = include_str!("../broker_main/native.rs")
        .split_once("fn shutdown(&mut self, mut server: NativeServer)")
        .expect("native shutdown").1
        .split_once("fn release(").expect("end of native shutdown").0;
    let (before, after) = native.split_once("let result = server.broker.shutdown();")
        .expect("native Broker shutdown");
    assert!(!before.contains("receipts"), "receipt ingress must stay open while jobs stop");
    assert_eq!(after.matches("receipts.stop()").count(), 1);

    let parent = fixture();
    let storage = ensure_owner_storage(&parent).expect("synthetic Owner storage");
    let lease_name = format!(r"Local\SoraCommanderReceiptCancel.{}",
        parent.file_name().unwrap().to_string_lossy());
    let (worker, ingress) = Worker::start_native_fixture(storage.clone(), lease_name.clone());
    let (manager, probe) = review_io_test_manager([Vec::new(), Vec::new()]);
    let mut first = Fixture::new(manager, FakeDialog(
        |_: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send)| {
            assert!(keep_open());
            Ok(DialogDecision::Approve)
        },
    ));
    assert!(first.service.set_command_receipts(ingress));
    let mut command = first.command(RID);
    command["background"] = json!(true);
    let offer = first.call("run_command", command);
    assert_eq!(offer["status"], "REVIEW");
    assert_eq!(first.review_when_ready(&offer["pending_id"])["status"], "RUNNING");
    assert_eq!(first.call("request_status", json!({"request_id":RID}))["status"], "RUNNING");
    assert_eq!(probe.resume_count(), 1);
    assert_eq!(probe.terminate_count(), 0);
    assert_eq!(worker.published_count(), 0);

    let shutdown = first.service.shutdown();
    assert_eq!(worker.stop(), 0);
    assert!(shutdown.is_ok());
    assert_eq!(probe.terminate_count(), 1);
    drop(first);

    let (worker, ingress) = Worker::start_native_fixture(storage, lease_name);
    let dialogs = Arc::new(AtomicUsize::new(0));
    let shown = dialogs.clone();
    let (manager, probe) = review_test_manager(None, None);
    let mut reopened = Fixture::new(manager, FakeDialog(
        move |_: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)| {
            shown.fetch_add(1, Ordering::SeqCst);
            Ok(DialogDecision::Deny)
        },
    ));
    assert!(reopened.service.set_command_receipts(ingress));
    let reply = reopened.call("request_status", json!({"request_id":RID}));
    assert_eq!(reply["request_id"], RID);
    assert_eq!(reply["status"], "RECORDED");
    assert_eq!(reply["recorded_outcome"], "CANCELLED");
    assert_eq!(reply["source"], "RECEIPT");
    assert_eq!(reply["origin_verified"], false);
    assert_eq!(reply["auto_retry"], false);
    assert_eq!(probe.resume_count(), 0);
    assert_eq!(dialogs.load(Ordering::SeqCst), 0);
    let shutdown = reopened.service.shutdown();
    assert_eq!(worker.stop(), 0);
    assert!(shutdown.is_ok());
}
