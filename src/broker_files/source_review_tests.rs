use super::*;
use std::{
    sync::{atomic::{AtomicU64, AtomicUsize, Ordering}, mpsc},
    time::{Duration, Instant},
};

use crate::{
    broker_runner::tests::review_test_manager,
    broker_server::SessionWatch,
    broker_wire::text_review::SourceAction,
    owner_review::{DialogDecision, DialogError, DialogInput, FileDialogInput, OwnerDialog, PendingReviews},
};

const PATH: &str = r"D:\Synthetic\scope\source.RS";
const WAIT: Duration = Duration::from_secs(4);
type Guard<'a> = dyn FnMut() -> bool + Send + 'a;

struct FakeWindow<F>(F);

impl<F> OwnerDialog for FakeWindow<F>
where F: Fn(FileDialogInput<'_>, &mut Guard<'_>) -> DialogDecision + Send + Sync
{
    fn show(&self, _: DialogInput<'_>, _: &mut Guard<'_>) -> Result<DialogDecision, DialogError> {
        panic!("unexpected command review")
    }

    fn show_file(&self, input: FileDialogInput<'_>, current: &mut Guard<'_>) -> Result<DialogDecision, DialogError> {
        assert!(current());
        Ok(self.0(input, current))
    }
}

fn review(window: impl Fn(FileDialogInput<'_>, &mut Guard<'_>) -> DialogDecision + Send + Sync + 'static) -> OwnerReview {
    let (jobs, _) = review_test_manager(None, None);
    OwnerReview::for_test(Arc::new(PendingReviews::default()), jobs, SessionWatch::ready_for_test(7), FakeWindow(window))
}

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Memory {
    files: Mutex<Contents>,
    absence_hook: Mutex<Option<(usize, Hook)>>,
    write_hook: Mutex<Option<Hook>>,
    absence_checks: AtomicUsize,
}

#[derive(Default)]
struct Contents {
    content: Option<String>,
    writes: usize,
    refused: bool,
    uncertain: bool,
}

impl Memory {
    fn with(&self, f: impl FnOnce(&mut Contents)) { f(&mut self.files.lock().unwrap()); }

    fn save(&self, content: &[u8], hash: &str) -> bool {
        let mut state = self.files.lock().unwrap();
        let content = std::str::from_utf8(content).unwrap();
        assert_eq!(digest(content), hash);
        state.content = Some(content.to_owned());
        state.writes += 1;
        !state.uncertain
    }

    fn before_write(&self) {
        let hook = self.write_hook.lock().unwrap().take();
        if let Some(hook) = hook { hook(); }
    }
}

impl Files for Memory {
    type Identity = ();
    type Target = ();
    type Source = ();

    fn absent(&self, _: &WritePath) -> Result<((), ()), &'static str> {
        let count = self.absence_checks.fetch_add(1, Ordering::SeqCst) + 1;
        let hook = {
            let mut hook = self.absence_hook.lock().unwrap();
            if hook.as_ref().is_some_and(|(at, _)| *at == count) { hook.take() } else { None }
        };
        if let Some((_, hook)) = hook { hook(); }
        let files = self.files.lock().unwrap();
        if !files.refused && files.content.is_none() { Ok(((), ())) } else { Err("synthetic rejection") }
    }

    fn inspect_source(&self, _: &WritePath) -> Result<(), &'static str> { unreachable!() }
    fn hold_source(&self, _: &WritePath) -> Result<((), ()), &'static str> { unreachable!() }
    fn create_directory(&self, _: &()) -> Result<(), &'static str> { unreachable!() }
    fn create_file(&self, _: &(), content: &[u8], sha256: &str) -> Result<(), &'static str> {
        self.before_write();
        self.save(content, sha256).then_some(()).ok_or("synthetic uncertainty")
    }
    fn move_file(&self, _: &(), _: (), _: &()) -> crate::read_files::broker_file_boundary::Rename {
        unreachable!()
    }
}

impl TextFiles for Memory {
    type Version = ();

    fn snapshot_text(&self, _: &WritePath) -> Result<TextSnapshot<()>, &'static str> {
        self.files.lock().unwrap().content.clone().map(|content| TextSnapshot { version: (), content })
            .ok_or("synthetic absent")
    }

    fn replace_text(
        &self, target: &WritePath, _: &(), replacement: &TextReplacement<'_>, current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure> {
        self.before_write();
        if !current() || digest(&self.snapshot_text(target).map_err(|_| ReplaceFailure::NotStarted)?.content) != replacement.old_sha256 {
            return Err(ReplaceFailure::NotStarted);
        }
        self.save(replacement.content, replacement.new_sha256).then_some(()).ok_or(ReplaceFailure::VerificationFailed)
    }
}

fn create(id: &str, content: &str) -> Value {
    json!({"path":PATH,"content":content,"expected_new_sha256":digest(content),"request_id":id})
}

fn patch(id: &str, before: &str, anchor: &str) -> Value {
    json!({"path":PATH,"old_text":anchor,"new_text":"changed","expected_sha256":digest(before),
        "expected_new_sha256":digest(&before.replacen(anchor, "changed", 1)),"request_id":id})
}

fn submit(workflow: &Arc<SourceReview>, files: &Arc<Memory>, action: SourceAction, args: &Value) -> Value {
    let args = args.as_object().unwrap();
    assert!(action.accepts(args));
    workflow.request(Arc::clone(files), |files| files, args, action.submission(args).unwrap()).unwrap()
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "source review fixture did not finish");
        thread::yield_now();
    }
}

fn idle(workflow: &SourceReview) {
    wait_until(|| !workflow.state.lock().unwrap().active);
}

fn controlled_pause() -> (Hook, mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    let (entered, wait_for_entry) = mpsc::sync_channel(1);
    let (release, wait_for_release) = mpsc::sync_channel(1);
    (Box::new(move || {
        entered.send(()).unwrap();
        wait_for_release.recv_timeout(WAIT).unwrap();
    }), wait_for_entry, release)
}

#[test]
fn approves_the_exact_create_and_patch_once() {
    for action in [SourceAction::Create, SourceAction::Patch] {
        let files = Arc::new(Memory::default());
        let id = &"a".repeat(32);
        let old = "prefix\nanchor\n";
        let args = if action == SourceAction::Create { create(id, "新規\n") } else {
            files.with(|f| f.content = Some(old.to_owned()));
            patch(id, old, "anchor")
        };
        let shown = Arc::new(AtomicUsize::new(0));
        let show_count = Arc::clone(&shown);
        let body_hash = args["expected_new_sha256"].as_str().unwrap().to_owned();
        let reviewed_hash = body_hash.clone();
        let workflow = Arc::new(SourceReview::new(Arc::new(review(move |input, _| {
            show_count.fetch_add(1, Ordering::Relaxed);
            match input.proposal {
                FileProposal::Create { sha256, content, .. } => {
                    assert!(action == SourceAction::Create);
                    assert_eq!(sha256, &reviewed_hash);
                    assert_eq!(content, "新規\n");
                }
                FileProposal::Edit { old_sha256, new_sha256, diff, .. } => {
                    assert!(action == SourceAction::Patch);
                    assert_eq!(old_sha256, &digest(old));
                    assert_eq!(new_sha256, &reviewed_hash);
                    assert!(diff.contains("changed"));
                }
                _ => panic!("unexpected file proposal"),
            }
            DialogDecision::Approve
        }))));
        let admitted = submit(&workflow, &files, action, &args);
        assert_eq!(admitted["status"], "REVIEW");
        assert_eq!(admitted["new_sha256"], body_hash);
        idle(&workflow);
        let terminal = workflow.status(id).unwrap();
        assert_eq!(terminal["pending_id"], admitted["pending_id"]);
        assert_eq!(terminal["status"], "VERIFIED_LOCAL_DEV");
        assert_eq!(terminal["sha256"], body_hash);
        assert_eq!(terminal["operation"], if action == SourceAction::Create {"create"} else {"patch"});
        assert_eq!(submit(&workflow, &files, action, &args), terminal);
        assert_eq!(workflow.cancel(id).unwrap(), terminal);
        assert_eq!(shown.load(Ordering::Relaxed), 1);
        files.with(|f| {
            assert_eq!(f.writes, 1);
            assert_eq!(digest(f.content.as_deref().unwrap()), body_hash);
        });
        workflow.shutdown().unwrap();
    }
}

#[test]
fn small_literal_patch_can_review_and_write_a_file_over_16_kib() {
    let id = &"a".repeat(32);
    let before = format!("{}anchor\nend\n", "unchanged filler line\n".repeat(900));
    let after = before.replacen("anchor", "changed", 1);
    assert!(before.len() > 16 * 1024 && after.len() > 16 * 1024);
    let files = Arc::new(Memory::default());
    files.with(|state| state.content = Some(before.clone()));
    let workflow = Arc::new(SourceReview::new(Arc::new(review(|input, _| {
        let FileProposal::Edit { diff, .. } = input.proposal else { panic!("expected a literal patch"); };
        assert!(diff.contains("-anchor") && diff.contains("+changed"));
        assert!(diff.len() < 1024);
        DialogDecision::Approve
    }))));
    let request = patch(id, &before, "anchor");
    let admitted = submit(&workflow, &files, SourceAction::Patch, &request);
    assert_eq!(admitted["status"], "REVIEW");
    idle(&workflow);
    assert_eq!(workflow.status(id).unwrap(), json!({
        "status":"VERIFIED_LOCAL_DEV","request_id":id,"pending_id":admitted["pending_id"],
        "operation":"patch","sha256":digest(&after),"auto_retry":false,
    }));
    files.with(|state| {
        assert_eq!(state.writes, 1);
        assert_eq!(state.content.as_deref(), Some(after.as_str()));
    });
    workflow.shutdown().unwrap();
}

#[test]
fn deny_expire_and_close_remain_distinct_without_writes() {
    for (decision, expected, reason) in [
        (DialogDecision::Deny, "DENIED", None),
        (DialogDecision::Expired, "TIMED_OUT", Some("EXPIRED")),
        (DialogDecision::Closed, "TIMED_OUT", Some("CLOSED")),
    ] {
        let id = &"a".repeat(32);
        let files = Arc::new(Memory::default());
        let elapsed = Arc::new(AtomicU64::new(0));
        let show_clock = Arc::clone(&elapsed);
        let now = Instant::now();
        let owner = review(move |_, _| {
            if matches!(decision, DialogDecision::Expired) { show_clock.store(45, Ordering::Release); }
            decision
        }).with_file_test_clock(move || now + Duration::from_secs(elapsed.load(Ordering::Acquire)));
        let workflow = Arc::new(SourceReview::new(Arc::new(owner)));
        assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(id, "content"))["status"], "REVIEW");
        idle(&workflow);
        let terminal = workflow.status(id).unwrap();
        assert_eq!(terminal["status"], expected);
        assert_eq!(terminal["reason"].as_str(), reason);
        if reason.is_some() {
            assert_eq!(terminal["required_action"], "REPORT_AND_WAIT");
            assert_eq!(terminal["write_outcome"], "NOT_STARTED");
        }
        assert_eq!(terminal["auto_retry"], false);
        files.with(|f| assert_eq!(f.writes, 0));
        workflow.shutdown().unwrap();
    }
}

#[test]
fn rejects_previews_before_admission_and_never_records_the_id() {
    let files = Arc::new(Memory::default());
    let shown = Arc::new(AtomicUsize::new(0));
    let show_count = Arc::clone(&shown);
    let workflow = Arc::new(SourceReview::new(Arc::new(review(move |_, _| {
        show_count.fetch_add(1, Ordering::Relaxed);
        DialogDecision::Deny
    }))));
    let id = &"a".repeat(32);
    let refuse = |action, args| {
        let result = submit(&workflow, &files, action, &args);
        assert_eq!(result["status"], "REJECTED");
        assert_eq!(result["outcome"], "NOT_STARTED");
        assert_eq!(workflow.status(id).unwrap(), missing(id));
    };
    let mut wrong = create(id, "content");
    wrong["expected_new_sha256"] = json!(digest("another content"));
    refuse(SourceAction::Create, wrong);
    let mut extension = create(id, "content");
    extension["path"] = json!(r"D:\Synthetic\scope\script.exe");
    refuse(SourceAction::Create, extension);
    refuse(SourceAction::Create, create(id, "nul\0byte"));
    files.with(|f| f.refused = true);
    refuse(SourceAction::Create, create(id, "content"));
    files.with(|f| { f.refused = false; f.content = Some("anchor anchor".to_owned()); });
    refuse(SourceAction::Create, create(id, "content"));
    refuse(SourceAction::Patch, patch(id, "old file", "old"));
    refuse(SourceAction::Patch, patch(id, "anchor anchor", "none"));
    refuse(SourceAction::Patch, patch(id, "anchor anchor", "anchor"));
    files.with(|f| f.content = Some("anchor".to_owned()));
    let mut mismatch = patch(id, "anchor", "anchor");
    mismatch["expected_new_sha256"] = json!(digest("other"));
    refuse(SourceAction::Patch, mismatch);
    let mut no_op = patch(id, "anchor", "anchor");
    no_op["new_text"] = json!("anchor");
    no_op["expected_new_sha256"] = json!(digest("anchor"));
    refuse(SourceAction::Patch, no_op);
    assert_eq!(shown.load(Ordering::Relaxed), 0);
    files.with(|f| assert_eq!(f.writes, 0));
    assert_eq!(workflow.cancel(id).unwrap(), missing(id));
}

#[test]
fn approval_does_not_write_a_changed_destination() {
    let id = &"a".repeat(32);
    let files = Arc::new(Memory::default());
    let modified = Arc::clone(&files);
    // The third absence check is after approval and immediately before the write gate.
    *files.absence_hook.lock().unwrap() = Some((3, Box::new(move || {
        modified.with(|f| f.content = Some("external change".into()));
    })));
    let workflow = Arc::new(SourceReview::new(Arc::new(review(|_, _| DialogDecision::Approve))));
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(id, "content"))["status"], "REVIEW");
    idle(&workflow);
    assert_eq!(workflow.status(id).unwrap()["status"], "REJECTED");
    files.with(|f| {
        assert_eq!(f.writes, 0);
        assert_eq!(f.content.as_deref(), Some("external change"));
    });
    workflow.shutdown().unwrap();

    let files = Arc::new(Memory::default());
    files.with(|f| f.content = Some("anchor".into()));
    let modified = Arc::clone(&files);
    let workflow = Arc::new(SourceReview::new(Arc::new(review(move |_, _| {
        modified.with(|f| f.content = Some("external patch".into()));
        DialogDecision::Approve
    }))));
    assert_eq!(submit(&workflow, &files, SourceAction::Patch, &patch(id, "anchor", "anchor"))["status"], "REVIEW");
    idle(&workflow);
    assert_eq!(workflow.status(id).unwrap()["status"], "REJECTED");
    files.with(|f| {
        assert_eq!(f.writes, 0);
        assert_eq!(f.content.as_deref(), Some("external patch"));
    });
    workflow.shutdown().unwrap();
}

#[test]
fn cancel_before_display_is_sticky() {
    let id = &"a".repeat(32);
    let files = Arc::new(Memory::default());
    let (pause, entered, release) = controlled_pause();
    *files.absence_hook.lock().unwrap() = Some((2, pause));
    let shown = Arc::new(AtomicUsize::new(0));
    let show_count = Arc::clone(&shown);
    let workflow = Arc::new(SourceReview::new(Arc::new(review(move |_, _| {
        show_count.fetch_add(1, Ordering::Relaxed);
        DialogDecision::Approve
    }))));
    let args = create(id, "content");
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &args)["status"], "REVIEW");
    entered.recv_timeout(WAIT).unwrap();
    let cancelled = workflow.cancel(id).unwrap();
    assert_eq!(cancelled["status"], "CANCELLED");
    release.send(()).unwrap();
    idle(&workflow);
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &args), cancelled);
    assert_eq!(shown.load(Ordering::Relaxed), 0);
    files.with(|f| assert_eq!(f.writes, 0));
    workflow.shutdown().unwrap();
}

#[test]
fn cancel_open_dialog_retains_slot_until_exit_and_later_review_can_open() {
    let id = &"a".repeat(32);
    let later = &"b".repeat(32);
    let files = Arc::new(Memory::default());
    let (shown, entered) = mpsc::sync_channel(1);
    let (poll, check) = mpsc::sync_channel(1);
    let (revoked, observed) = mpsc::sync_channel(1);
    let (release, exit) = mpsc::sync_channel(1);
    let controls = Mutex::new(Some((check, exit)));
    let workflow = Arc::new(SourceReview::new(Arc::new(review(move |_, current| {
        if let Some((check, exit)) = controls.lock().unwrap().take() {
            shown.send(()).unwrap();
            check.recv_timeout(WAIT).unwrap();
            revoked.send(current()).unwrap();
            exit.recv_timeout(WAIT).unwrap();
            DialogDecision::Approve
        } else {
            shown.send(()).unwrap();
            DialogDecision::Deny
        }
    }))));
    let args = create(id, "content");
    let existing = submit(&workflow, &files, SourceAction::Create, &args);
    entered.recv_timeout(WAIT).unwrap();
    assert_eq!(existing["status"], "REVIEW");
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &args), existing);
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(id, "different"))["error"], "RequestConflict");
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(later, "content"))["status"], "BUSY");
    assert_eq!(workflow.status(later).unwrap(), missing(later));
    let cancelled = workflow.cancel(id).unwrap();
    assert_eq!(cancelled["status"], "CANCELLED");
    poll.send(()).unwrap();
    assert!(!observed.recv_timeout(WAIT).unwrap());
    assert!(workflow.review.reserve_dialog().is_err());
    files.with(|f| assert_eq!(f.writes, 0));
    release.send(()).unwrap();
    idle(&workflow);
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &args), cancelled);
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(later, "content"))["status"], "REVIEW");
    entered.recv_timeout(WAIT).unwrap();
    idle(&workflow);
    assert_eq!(workflow.status(later).unwrap()["status"], "DENIED");
    files.with(|f| assert_eq!(f.writes, 0));
    workflow.shutdown().unwrap();
}

#[test]
fn cancel_after_write_gate_keeps_current_record_and_shutdown_drains_write() {
    for uncertain in [false, true] {
        let id = &"a".repeat(32);
        let files = Arc::new(Memory::default());
        files.with(|f| f.uncertain = uncertain);
        let (pause, entered, release) = controlled_pause();
        *files.write_hook.lock().unwrap() = Some(pause);
        let workflow = Arc::new(SourceReview::new(Arc::new(review(|_, _| DialogDecision::Approve))));
        let admitted = submit(&workflow, &files, SourceAction::Create, &create(id, "content"));
        entered.recv_timeout(WAIT).unwrap();
        assert_eq!(workflow.cancel(id).unwrap(), admitted);
        workflow.retire();
        release.send(()).unwrap();
        workflow.shutdown().unwrap();
        let terminal = workflow.status(id).unwrap();
        assert_eq!(terminal["status"], if uncertain {"OUTCOME_UNKNOWN"} else {"VERIFIED_LOCAL_DEV"});
        assert_eq!(terminal["auto_retry"], false);
        assert_eq!(workflow.cancel(id).unwrap(), terminal);
        files.with(|f| assert_eq!(f.writes, 1));
    }
}

#[test]
fn retires_an_open_review_without_writing() {
    let id = &"a".repeat(32);
    let files = Arc::new(Memory::default());
    let (pause, entered, release) = controlled_pause();
    let pause = Mutex::new(Some(pause));
    let workflow = Arc::new(SourceReview::new(Arc::new(review(move |_, current| {
        pause.lock().unwrap().take().unwrap()();
        assert!(!current());
        DialogDecision::Approve
    }))));
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(id, "content"))["status"], "REVIEW");
    entered.recv_timeout(WAIT).unwrap();
    workflow.retire();
    assert!(workflow.review.reserve_dialog().is_err());
    release.send(()).unwrap();
    workflow.shutdown().unwrap();
    assert_eq!(workflow.status(id).unwrap()["status"], "UNAVAILABLE");
    files.with(|f| assert_eq!(f.writes, 0));
}

#[test]
fn lifetime_capacity_preserves_every_record_and_duplicate_result() {
    let files = Arc::new(Memory::default());
    let count = Arc::new(AtomicUsize::new(0));
    let shown = Arc::clone(&count);
    let workflow = Arc::new(SourceReview::new(Arc::new(review(move |_, _| {
        shown.fetch_add(1, Ordering::Relaxed);
        DialogDecision::Deny
    }))));
    for seq in 0..MAX_RECORDS {
        let id = format!("{seq:032x}");
        assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(&id, "content"))["status"], "REVIEW");
        idle(&workflow);
        assert_eq!(workflow.status(&id).unwrap()["status"], "DENIED");
    }
    let excess = &"f".repeat(32);
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(excess, "content"))["error"], "ReviewAdmissionStoppedOrFull");
    assert_eq!(workflow.status(excess).unwrap(), missing(excess));
    let first = &"0".repeat(32);
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(first, "content")),
        workflow.status(first).unwrap());
    assert_eq!(submit(&workflow, &files, SourceAction::Create, &create(first, "changed"))["error"], "RequestConflict");
    assert_eq!(count.load(Ordering::Relaxed), MAX_RECORDS);
    files.with(|f| assert_eq!(f.writes, 0));
    workflow.shutdown().unwrap();
}
