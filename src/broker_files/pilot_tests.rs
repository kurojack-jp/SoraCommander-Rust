use std::{sync::mpsc, thread};

use super::{patch_cases::{TextMemory, digest}, *};
use crate::{
    activity::{self, ActivityStore, Query},
    broker_runner::LaunchCommand,
    broker_wire::lower_hex_id,
    read_files::{BoundaryResult, DosPath, broker_file_boundary::{ReplaceFailure, TextReplacement, TextSnapshot}},
};
use crate::broker_files::{patch::TextFiles, pilot::{Pilot, Request}};

const ROOT: &str = r"D:\Synthetic\tests\real_mcp";
const EDIT: &str = r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-test.txt";
const CREATE: &str = r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-create.txt";
const BEFORE: &str = "first\nold\nlast\n";
const AFTER: &str = "first\nnew\nlast\n";
const EDIT_REQUEST: &str = "10000000000000000000000000000000";
const CREATE_REQUEST: &str = "20000000000000000000000000000000";
const OTHER_REQUEST: &str = "30000000000000000000000000000000";
const BOUNDED_WAIT: Duration = Duration::from_secs(10);

type Gate = (mpsc::Sender<()>, mpsc::Receiver<()>);

struct Memory {
    text: TextMemory,
    created: MemoryFiles,
    change_after_snapshot: Mutex<Option<&'static str>>,
    write_gate: Mutex<Option<Gate>>,
    snapshot_gate: Mutex<Option<Gate>>,
}

impl Files for Memory {
    type Identity = u8;
    type Target = ();
    type Source = ();

    fn absent(&self, path: &WritePath) -> BoundaryResult<((), u8)> { self.created.absent(path) }
    fn inspect_source(&self, _: &WritePath) -> BoundaryResult<u8> { panic!("unexpected move") }
    fn hold_source(&self, _: &WritePath) -> BoundaryResult<((), u8)> { panic!("unexpected move") }
    fn create_directory(&self, target: &()) -> BoundaryResult<()> { self.created.create_directory(target) }
    fn create_file(&self, target: &(), bytes: &[u8], hash: &str) -> BoundaryResult<()> {
        self.created.create_file(target, bytes, hash)
    }
    fn move_file(&self, _: &(), _: (), _: &u8) -> Rename { panic!("unexpected move") }
}

impl TextFiles for Memory {
    type Version = u8;

    fn snapshot_text(&self, path: &WritePath) -> BoundaryResult<TextSnapshot<u8>> {
        let snapshot = self.text.snapshot_text(path)?;
        let gate = self.snapshot_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.send(()).unwrap();
            release.recv_timeout(BOUNDED_WAIT).unwrap();
        }
        if let Some(content) = self.change_after_snapshot.lock().unwrap().take() {
            self.text.with(|state| state.content = content.into());
        }
        Ok(snapshot)
    }
    fn replace_text(
        &self, path: &WritePath, version: &u8, replacement: &TextReplacement<'_>, current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure> {
        self.text.replace_text(path, version, replacement, || {
            if !current() { return false; }
            if let Some((entered, release)) = self.write_gate.lock().unwrap().take() {
                entered.send(()).unwrap();
                release.recv_timeout(BOUNDED_WAIT).unwrap();
            }
            true
        })
    }
}

struct Harness {
    pilot: Arc<Pilot>,
    files: Arc<Memory>,
    review: Arc<OwnerReview>,
    activity: Arc<ActivityStore>,
    _scratch: Scratch,
}

impl Harness {
    fn new(review: ReviewFixture, create_enabled: bool) -> Self {
        Self::configured(review.review, review._scratch, create_enabled, false)
    }

    fn configured(review: OwnerReview, scratch: Scratch, create_enabled: bool, fail_start: bool) -> Self {
        let review = Arc::new(review);
        let activity = Arc::new(ActivityStore::default());
        let pilot = Pilot::new(DosPath::parse(ROOT).unwrap(), create_enabled, review.clone(), activity.clone());
        let pilot = if fail_start { pilot.with_start_failure() } else { pilot };
        Self {
            pilot: Arc::new(pilot), review, activity, _scratch: scratch,
            files: Arc::new(Memory {
                text: TextMemory::new(BEFORE), created: MemoryFiles::new(),
                change_after_snapshot: Mutex::new(None), write_gate: Mutex::new(None), snapshot_gate: Mutex::new(None),
            }),
        }
    }

    fn request(&self, path: &str, content: &str, expected: Option<&str>) -> Value {
        let request_id = if expected.is_some() { EDIT_REQUEST } else { CREATE_REQUEST };
        self.request_with_id(request_id, path, content, expected)
    }

    fn request_with_id(&self, request_id: &str, path: &str, content: &str, expected: Option<&str>) -> Value {
        self.pilot.request(self.files.clone(), |files| files, Request { request_id, path, content, expected }).unwrap()
    }

    fn edit(&self) -> Value { self.request(EDIT, AFTER, Some(&digest(BEFORE))) }

    fn status(&self, id: &str) -> Value { self.pilot.status(id).unwrap() }

    fn request_status(&self, id: &str) -> Value { self.pilot.request_status(id).unwrap() }

    fn finished(&self, id: &str) -> Value {
        let deadline = Instant::now() + BOUNDED_WAIT;
        loop {
            let status = self.status(id);
            if status["status"] != "PENDING" { return status; }
            assert!(Instant::now() < deadline, "pilot did not finish");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn activity(&self, id: &str) -> Value {
        activity::observe(&self.activity, Query::Lookup(id), || Ok(Vec::new()), || Ok(Vec::new()),
            |identities| self.pilot.activity_snapshot(identities))
    }
}

fn counted_review(
    respond: impl Fn(FileDialogInput<'_>) -> Result<DialogDecision, DialogError> + Send + Sync + 'static,
) -> (ReviewFixture, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let review = ReviewFixture::new(move |input| {
        count.fetch_add(1, Ordering::Relaxed);
        respond(input)
    });
    (review, calls)
}

fn id(review: &Value) -> &str {
    assert_eq!(review["status"], "REVIEW");
    let id = review["pending_id"].as_str().unwrap();
    assert!(lower_hex_id(id, 32));
    id
}

fn manual(id: &str, request_id: &str, error: &str, not_started: bool) -> Value {
    let mut reply = json!({"status":"ERROR","pending_id":id,"request_id":request_id,"error":error,"recovery":"MANUAL_REVIEW_REQUIRED",
        "auto_retry":false,"auto_rollback":false});
    if not_started { reply["write_outcome"] = json!("NOT_STARTED"); }
    reply
}

fn duplicate(request_id: &str, pending_id: &str, original_status: &str) -> Value {
    json!({"status":"DUPLICATE","request_id":request_id,"pending_id":pending_id,
        "original_status":original_status,"auto_retry":false})
}

#[test]
fn disposable_targets_require_an_allowed_name_complete_preview_and_current_hash() {
    let fixture = Harness::new(ReviewFixture::new(|_| panic!("unexpected window")), true);
    let sha = digest(BEFORE);
    for target in [r"D:\Outside\owner-edit-pilot-test.txt", r"D:\Synthetic\tests\real_mcp\other.txt",
        r"D:\Synthetic\tests\real_mcp\edit-e2e\other.py", r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-case.TXT"]
    {
        assert_eq!(fixture.request(target, AFTER, Some(&sha)), pilot::refused(false));
    }
    for target in [r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-.txt",
        r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-a.b.txt", r"D:\Synthetic\tests\real_mcp\edit-e2e\counter.py"]
    {
        assert_eq!(fixture.request(target, AFTER, None), pilot::refused(true));
    }
    assert_eq!(fixture.request(EDIT, AFTER, Some(&digest("stale"))), json!({"status":"ERROR","error":"STALE_SHA256"}));
    assert_eq!(fixture.request(EDIT, &"a".repeat(MAX_READ_BYTES + 1), Some(&sha)), pilot::refused(false));
    assert_eq!(fixture.request(EDIT, &"b".repeat(32_768), Some(&sha)), pilot::refused(false));
    assert_eq!(fixture.request(CREATE, &"合".repeat(5_462), None), pilot::refused(true));
    assert_eq!(fixture.request(EDIT, BEFORE, Some(&sha)), json!({"status":"UNCHANGED","old_sha256":sha}));
    let counter = r"D:\Synthetic\tests\real_mcp\edit-e2e\counter.py";
    assert_eq!(fixture.request(counter, BEFORE, Some(&sha)), json!({"status":"UNCHANGED","old_sha256":sha}));
    fixture.files.created.with(|state| state.target_exists = true);
    assert_eq!(fixture.request(CREATE, AFTER, None), pilot::refused(true));
    assert_eq!(fixture.status("short"), json!({"status":"ERROR","error":"InvalidPendingId"}));
    assert_eq!(fixture.status(&"z".repeat(32)), json!({"status":"UNKNOWN"}));

    let create_off = Harness::new(ReviewFixture::new(|_| panic!("disabled create opened a window")), false);
    assert_eq!(create_off.request(CREATE, AFTER, None), pilot::refused(true));
}

#[test]
fn approved_edit_preserves_review_id_diff_hashes_and_observation_without_resending() {
    let (shown, entered) = mpsc::channel();
    let (unblock, released) = mpsc::channel();
    let released = Mutex::new(released);
    let (review, calls) = counted_review(move |input| {
        let FileProposal::Edit { path, old_sha256, new_sha256, diff } = input.proposal else { panic!("expected file edit") };
        assert_eq!((path.as_str(), old_sha256.as_str(), new_sha256.as_str()), (EDIT, digest(BEFORE).as_str(), digest(AFTER).as_str()));
        assert!(diff.contains("-old\n+new\n"));
        shown.send(()).unwrap();
        released.lock().unwrap().recv_timeout(BOUNDED_WAIT).unwrap();
        Ok(DialogDecision::Approve)
    });
    let fixture = Harness::new(review, true);
    let accepted = fixture.edit();
    let id = id(&accepted);
    assert_eq!(accepted, json!({"status":"REVIEW","pending_id":id,"request_id":EDIT_REQUEST,
        "old_sha256":digest(BEFORE),"new_sha256":digest(AFTER)}));
    entered.recv_timeout(BOUNDED_WAIT).unwrap();
    let pending = fixture.status(id);
    assert_eq!(pending, json!({"status":"PENDING","target":EDIT,"request_id":EDIT_REQUEST,
        "old_sha256":digest(BEFORE),"new_sha256":digest(AFTER)}));
    let mut recovered = pending.clone();
    recovered["pending_id"] = json!(id);
    assert_eq!(fixture.request_status(EDIT_REQUEST), recovered);
    let activity = fixture.activity(id);
    let row = &activity["records"][0];
    assert_eq!(row["operation_type"], "text_edit");
    assert_eq!(row["state"], "PENDING");
    assert_eq!(row["next_tool"], "edit_review_status");
    assert_eq!(row["next_args"], json!({"pending_id":id}));
    assert_eq!(fixture.edit(), duplicate(EDIT_REQUEST, id, "PENDING"));
    let alias = "d:/Synthetic/tests/real_mcp/owner-edit-pilot-test.txt";
    assert_eq!(fixture.request_with_id(OTHER_REQUEST, alias, AFTER, Some(&digest(BEFORE))),
        duplicate(OTHER_REQUEST, id, "PENDING"));
    let case_alias = r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-TEST.txt";
    assert_eq!(fixture.request_with_id(OTHER_REQUEST, case_alias, AFTER, Some(&digest(BEFORE))),
        duplicate(OTHER_REQUEST, id, "PENDING"));
    assert_eq!(fixture.request_status(OTHER_REQUEST), json!({"status":"UNKNOWN"}));
    assert_eq!(fixture.activity(id), activity);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.request(CREATE, AFTER, None), json!({"status":"BUSY"}));
    assert_eq!(run(fixture.files.as_ref(), &fixture.review, Operation::Directory(CREATE)), review_unavailable());
    assert_eq!(patch::run(fixture.files.as_ref(), &fixture.review, EDIT, "old", "new", &digest(BEFORE)), review_unavailable());
    let command = LaunchCommand::new(r"D:\Synthetic\tool.exe".into(), vec![], ROOT.into(), 1.0, 128, "a".repeat(32)).unwrap();
    let pending = fixture.review.pending_store().create(command).unwrap();
    assert_eq!(fixture.review.review_once(pending.pending_id()).error, Some("OwnerConfirmationUnavailable"));
    unblock.send(()).unwrap();
    let replaced = json!({"status":"REPLACED_LOCAL_DEV","pending_id":id,"request_id":EDIT_REQUEST,"sha256":digest(AFTER)});
    assert_eq!(fixture.finished(id), replaced);
    assert_eq!(fixture.status(id), replaced);
    assert_eq!(fixture.request_status(EDIT_REQUEST), replaced);
    assert_eq!(fixture.edit(), duplicate(EDIT_REQUEST, id, "REPLACED_LOCAL_DEV"));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.activity(id)["records"][0]["state"], "REPLACED_LOCAL_DEV");
    fixture.files.text.with(|state| {
        assert_eq!(state.content, AFTER);
        assert_eq!(state.trace.iter().filter(|event| **event == "replace").count(), 1);
        assert!(state.trace.ends_with(&["snapshot", "held check", "replace"]));
    });
}

#[test]
fn an_existing_b9a_dialog_blocks_the_pilot_without_an_admission_record() {
    let (shown, entered) = mpsc::channel();
    let (unblock, released) = mpsc::channel();
    let released = Mutex::new(released);
    let fixture = Harness::new(ReviewFixture::new(move |input| {
        match input.proposal {
            FileProposal::Directory { .. } => {
                shown.send(()).unwrap();
                released.lock().unwrap().recv_timeout(BOUNDED_WAIT).unwrap();
            }
            FileProposal::Edit { .. } => {}
            _ => panic!("unexpected proposal"),
        }
        Ok(DialogDecision::Deny)
    }), true);
    let files = fixture.files.clone();
    let review = fixture.review.clone();
    let b9a = thread::spawn(move || run(files.as_ref(), &review, Operation::Directory(CREATE)));
    entered.recv_timeout(BOUNDED_WAIT).unwrap();
    assert_eq!(fixture.edit(), json!({"status":"BUSY"}));
    assert_eq!(fixture.request_status(EDIT_REQUEST), json!({"status":"UNKNOWN"}));
    unblock.send(()).unwrap();
    assert_eq!(b9a.join().unwrap(), json!({"status":"DENIED","outcome":"NOT_STARTED"}));
    assert!(matches!(fixture.review.reserve_dialog(), Ok(_)));
    let reply = fixture.edit();
    assert_eq!(fixture.finished(id(&reply))["status"], "DENIED");
}

#[test]
fn approved_create_shows_full_content_and_returns_sha_without_an_old_sha() {
    const CONTENT: &str = "new\t合成\r\nlast\n";
    let (shown, entered) = mpsc::channel();
    let (unblock, released) = mpsc::channel();
    let released = Mutex::new(released);
    let (review, calls) = counted_review(move |input| {
        assert_eq!(input.proposal, &FileProposal::Create { path: CREATE.into(), content: CONTENT.into(), sha256: digest(CONTENT) });
        shown.send(()).unwrap();
        released.lock().unwrap().recv_timeout(BOUNDED_WAIT).unwrap();
        Ok(DialogDecision::Approve)
    });
    let fixture = Harness::new(review, true);
    let accepted = fixture.request(CREATE, CONTENT, None);
    let id = id(&accepted);
    entered.recv_timeout(BOUNDED_WAIT).unwrap();
    assert_eq!(accepted, json!({"status":"REVIEW","pending_id":id,"request_id":CREATE_REQUEST,"new_sha256":digest(CONTENT)}));
    assert_eq!(fixture.status(id), json!({"status":"PENDING","operation":"create","target":CREATE,"old_sha256":null,
        "new_sha256":digest(CONTENT),"request_id":CREATE_REQUEST}));
    assert_eq!(fixture.activity(id)["records"][0]["operation_type"], "text_create");
    unblock.send(()).unwrap();
    assert_eq!(fixture.finished(id), json!({"status":"CREATED_LOCAL_DEV","pending_id":id,"request_id":CREATE_REQUEST,
        "sha256":digest(CONTENT)}));
    assert_eq!(fixture.request(CREATE, CONTENT, None), duplicate(CREATE_REQUEST, id, "CREATED_LOCAL_DEV"));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    fixture.files.created.with(|state| {
        assert_eq!(state.saved, CONTENT.as_bytes());
        assert_eq!(state.effects, 1);
    });
}

#[test]
fn create_verification_failure_holds_admission_without_retrying_or_rolling_back() {
    let fixture = Harness::new(ReviewFixture::new(|_| Ok(DialogDecision::Approve)), true);
    fixture.files.created.with(|state| state.fail_verification = true);
    let reply = fixture.request(CREATE, AFTER, None);
    let id = id(&reply);
    assert_eq!(fixture.finished(id), manual(id, CREATE_REQUEST, "WriteOutcomeUnknown", false));
    assert_eq!(fixture.edit(), json!({"status":"BUSY"}));
    fixture.files.created.with(|state| {
        assert_eq!(state.effects, 1);
        assert_eq!(state.saved, AFTER.as_bytes());
    });
}

#[test]
fn shutdown_closes_admission_and_drains_an_edit_already_past_the_final_gate() {
    let fixture = Harness::new(ReviewFixture::new(|_| Ok(DialogDecision::Approve)), true);
    let (entered, writing) = mpsc::channel();
    let (unblock, release) = mpsc::channel();
    *fixture.files.write_gate.lock().unwrap() = Some((entered, release));
    let reply = fixture.edit();
    let id = id(&reply);
    writing.recv_timeout(BOUNDED_WAIT).unwrap();

    let (stopped, completed) = mpsc::channel();
    let pilot = fixture.pilot.clone();
    let shutdown = thread::spawn(move || stopped.send(pilot.shutdown()).unwrap());
    let deadline = Instant::now() + BOUNDED_WAIT;
    while fixture.review.owner_verified() {
        assert!(Instant::now() < deadline, "shutdown did not invalidate Owner review");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(fixture.status(id)["status"], "PENDING");
    assert_eq!(fixture.request(CREATE, AFTER, None), json!({"status":"BUSY"}));
    assert_eq!(completed.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout));

    unblock.send(()).unwrap();
    assert_eq!(completed.recv_timeout(BOUNDED_WAIT).unwrap(), Ok(()));
    shutdown.join().unwrap();
    assert_eq!(fixture.status(id), json!({"status":"REPLACED_LOCAL_DEV","pending_id":id,"request_id":EDIT_REQUEST,
        "sha256":digest(AFTER)}));
    assert_eq!(fixture.request(CREATE, AFTER, None), json!({"status":"BUSY"}));
    fixture.files.text.with(|state| assert_eq!(state.content, AFTER));
    fixture.files.created.with(|state| assert_eq!(state.effects, 0));
}

#[test]
fn deny_closed_expired_and_unavailable_stay_distinct_with_exact_timeout_tuple() {
    for decision in [Ok(DialogDecision::Deny), Ok(DialogDecision::Closed), Ok(DialogDecision::Expired), Err(DialogError::Unavailable)] {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clock = now.clone();
        let (review, calls) = counted_review(move |input| {
            if decision == Ok(DialogDecision::Expired) { *clock.lock().unwrap() = input.deadline; }
            decision
        });
        let fixture = Harness::configured(review.review.with_file_test_clock(move || *now.lock().unwrap()), review._scratch, true, false);
        let review = fixture.edit();
        let id = id(&review);
        let mut expected = match decision {
            Ok(DialogDecision::Deny) => json!({"status":"DENIED"}),
            Ok(DialogDecision::Closed) => timed_out("CLOSED"),
            Ok(DialogDecision::Expired) => timed_out("EXPIRED"),
            Err(DialogError::Unavailable) => manual(id, EDIT_REQUEST, "ReviewUnavailable", true),
            _ => unreachable!(),
        };
        expected["pending_id"] = json!(id);
        expected["request_id"] = json!(EDIT_REQUEST);
        assert_eq!(fixture.finished(id), expected);
        assert_eq!(fixture.edit(), duplicate(EDIT_REQUEST, id, expected["status"].as_str().unwrap()));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        fixture.files.text.with(|state| assert_eq!(state.content, BEFORE));
        if matches!(decision, Ok(DialogDecision::Closed | DialogDecision::Expired)) {
            let activity = fixture.activity(id);
            let row = &activity["records"][0];
            assert_eq!(row["state"], "TIMED_OUT");
            assert_eq!(row["next_tool"], Value::Null);
            assert_eq!(row["required_action"], "REPORT_AND_WAIT");
        }
        assert!(!fixture.review.dialog_open());
    }
}

#[test]
fn failed_worker_start_releases_the_shared_slot_and_admission() {
    let review = ReviewFixture::new(|_| panic!("failed start opened a window"));
    let fixture = Harness::configured(review.review, review._scratch, true, true);
    let expected = json!({"status":"ERROR","error":"ReviewStartFailed"});
    assert_eq!(fixture.edit(), expected);
    let duplicate_reply = fixture.edit();
    let pending = duplicate_reply["pending_id"].as_str().unwrap();
    assert!(lower_hex_id(pending, 32));
    assert_eq!(duplicate_reply, duplicate(EDIT_REQUEST, pending, "ERROR"));
    let stored = json!({"status":"ERROR","error":"ReviewStartFailed","request_id":EDIT_REQUEST});
    let mut recovered = stored.clone();
    recovered["pending_id"] = json!(pending);
    assert_eq!(fixture.request_status(EDIT_REQUEST), recovered);
    assert_eq!(fixture.status(pending), stored);
    assert_eq!(fixture.request(CREATE, AFTER, None), expected);
    assert!(!fixture.review.dialog_open());
}

#[test]
fn edit_failures_distinguish_before_replace_at_replace_and_after_replace_and_hold_admission() {
    for (failure, expected, after) in [
        (ReplaceFailure::NotStarted, "WriteNotStarted", BEFORE),
        (ReplaceFailure::OutcomeUnknown, "WriteOutcomeUnknown", AFTER),
        (ReplaceFailure::VerificationFailed, "PostWriteVerificationFailed", AFTER),
    ] {
        let (review, calls) = counted_review(|_| Ok(DialogDecision::Approve));
        let fixture = Harness::new(review, true);
        fixture.files.text.with(|state| match failure {
            ReplaceFailure::NotStarted => state.substitute_before_hold = true,
            _ => state.fail_after_write = Some(failure),
        });
        let reply = fixture.edit();
        let id = id(&reply);
        assert_eq!(fixture.finished(id), manual(id, EDIT_REQUEST, expected, failure == ReplaceFailure::NotStarted));
        assert_eq!(fixture.edit(), duplicate(EDIT_REQUEST, id, "ERROR"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!fixture.review.dialog_open());
        assert_eq!(fixture.request(CREATE, "next", None), json!({"status":"BUSY"}));
        fixture.files.text.with(|state| assert_eq!(state.content, after));
    }
}

#[test]
fn changed_target_before_review_refuses_without_showing_a_dialog_and_holds_admission() {
    let (shown, entered) = mpsc::channel();
    let fixture = Harness::new(ReviewFixture::new(move |_| {
        shown.send(()).unwrap();
        Ok(DialogDecision::Deny)
    }), true);
    let changed = "first\nchanged\nlast\n";
    *fixture.files.change_after_snapshot.lock().unwrap() = Some(changed);

    let reply = fixture.edit();
    let id = id(&reply);
    assert_eq!(fixture.finished(id), manual(id, EDIT_REQUEST, "WriteNotStarted", true));
    assert_eq!(entered.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(!fixture.review.dialog_open());
    fixture.files.text.with(|state| {
        assert_eq!(state.content, changed);
        assert_eq!(state.trace, ["snapshot", "snapshot"]);
    });
    assert_eq!(fixture.request(CREATE, "next", None), json!({"status":"BUSY"}));
}

#[test]
fn changed_target_during_review_refuses_before_the_effect_and_requires_manual_review() {
    let (shown, entered) = mpsc::channel();
    let (unblock, released) = mpsc::channel();
    let released = Mutex::new(released);
    let fixture = Harness::new(ReviewFixture::new(move |_| {
        shown.send(()).unwrap();
        released.lock().unwrap().recv_timeout(BOUNDED_WAIT).unwrap();
        Ok(DialogDecision::Approve)
    }), true);
    let reply = fixture.edit();
    let id = id(&reply);
    entered.recv_timeout(BOUNDED_WAIT).unwrap();
    fixture.files.text.with(|state| state.version += 1);
    unblock.send(()).unwrap();
    assert_eq!(fixture.finished(id), manual(id, EDIT_REQUEST, "WriteNotStarted", true));
    fixture.files.text.with(|state| {
        assert_eq!(state.content, BEFORE);
        assert!(!state.trace.contains(&"replace"));
    });
}

#[test]
fn remembered_request_id_mismatch_precedes_intent_match_and_preview() {
    let (review, calls) = counted_review(|_| Ok(DialogDecision::Deny));
    let fixture = Harness::new(review, true);
    let first = fixture.edit();
    assert_eq!(fixture.finished(id(&first))["status"], "DENIED");
    let mismatch = json!({"status":"ERROR","error":"RequestIntentMismatch","request_id":EDIT_REQUEST,"auto_retry":false});
    let sha = digest(BEFORE);
    assert_eq!(fixture.request(EDIT, "another edit", Some(&sha)), mismatch);
    assert_eq!(fixture.request(EDIT, AFTER, Some(&digest("stale"))), mismatch);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let second = fixture.request_with_id(OTHER_REQUEST, EDIT, "another edit", Some(&sha));
    assert_eq!(fixture.finished(id(&second))["status"], "DENIED");
    assert_eq!(fixture.request(EDIT, "another edit", Some(&sha)), mismatch);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[test]
fn pre_admission_refusals_leave_request_ids_available() {
    let (review, calls) = counted_review(|_| Ok(DialogDecision::Deny));
    let fixture = Harness::new(review, true);
    fixture.files.created.with(|state| state.target_exists = true);
    assert_eq!(fixture.request(CREATE, AFTER, None), json!({"status":"ERROR","error":"CREATE_REJECTED"}));
    assert_eq!(fixture.request_status(CREATE_REQUEST), json!({"status":"UNKNOWN"}));
    fixture.files.created.with(|state| state.target_exists = false);
    let create = fixture.request(CREATE, AFTER, None);
    assert_eq!(fixture.finished(id(&create))["status"], "DENIED");

    fixture.files.text.with(|state| state.content = AFTER.into());
    assert_eq!(fixture.edit(), json!({"status":"ERROR","error":"STALE_SHA256"}));
    assert_eq!(fixture.request_status(EDIT_REQUEST), json!({"status":"UNKNOWN"}));
    let unchanged_path = r"D:\Synthetic\tests\real_mcp\owner-edit-pilot-unchanged.txt";
    let sha = digest(AFTER);
    assert_eq!(fixture.request_with_id(OTHER_REQUEST, unchanged_path, AFTER, Some(&sha)),
        json!({"status":"UNCHANGED","old_sha256":sha}));
    assert_eq!(fixture.request_status(OTHER_REQUEST), json!({"status":"UNKNOWN"}));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    fixture.files.text.with(|state| state.content = BEFORE.into());
    let edit = fixture.edit();
    assert_eq!(fixture.finished(id(&edit))["status"], "DENIED");
    // A fresh preview after the file changes produces a fresh expected hash.
    let unchanged = fixture.request_with_id(OTHER_REQUEST, unchanged_path, AFTER, Some(&digest(BEFORE)));
    assert_eq!(fixture.finished(id(&unchanged))["status"], "DENIED");
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

#[test]
fn concurrent_admission_takes_precedence_over_a_stale_preview() {
    let (review, calls) = counted_review(|_| Ok(DialogDecision::Deny));
    let fixture = Harness::new(review, true);
    fixture.files.text.with(|state| state.content = AFTER.into());
    let (entered, snapshot) = mpsc::channel();
    let (unblock, release) = mpsc::channel();
    *fixture.files.snapshot_gate.lock().unwrap() = Some((entered, release));
    thread::scope(|scope| {
        let delayed = scope.spawn(|| fixture.edit());
        snapshot.recv_timeout(BOUNDED_WAIT).unwrap();
        fixture.files.text.with(|state| state.content = BEFORE.into());
        let original = fixture.edit();
        let pending = id(&original);
        assert_eq!(fixture.finished(pending)["status"], "DENIED");
        unblock.send(()).unwrap();
        assert_eq!(delayed.join().unwrap(), duplicate(EDIT_REQUEST, pending, "DENIED"));
    });
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn remembered_result_capacity_refuses_new_requests_without_eviction() {
    let (review, calls) = counted_review(|_| Ok(DialogDecision::Deny));
    let fixture = Harness::new(review, true);
    let sha = digest(BEFORE);
    let mut entries = Vec::new();
    for index in 0..256 {
        let request_id = format!("{index:032x}");
        let content = format!("capacity {index}\n");
        let reply = fixture.request_with_id(&request_id, EDIT, &content, Some(&sha));
        let pending = id(&reply);
        let finished = json!({"status":"DENIED","pending_id":pending,"request_id":request_id});
        assert_eq!(fixture.finished(pending), finished);
        entries.push((request_id, pending.to_owned(), finished));
    }
    let next = format!("{:032x}", 256);
    assert_eq!(fixture.request_with_id(&next, EDIT, "capacity 256\n", Some(&sha)),
        json!({"status":"UNAVAILABLE","error":"ReviewCapacityExhausted","auto_retry":false}));
    assert_eq!(fixture.request_status(&next), json!({"status":"UNKNOWN"}));
    for (request_id, pending, finished) in &entries {
        assert_eq!(&fixture.status(pending), finished);
        assert_eq!(&fixture.request_status(request_id), finished);
    }
    let (first, pending, _) = &entries[0];
    assert_eq!(fixture.request_with_id(first, EDIT, "capacity 0\n", Some(&sha)), duplicate(first, pending, "DENIED"));
    assert_eq!(calls.load(Ordering::Relaxed), 256);
}
