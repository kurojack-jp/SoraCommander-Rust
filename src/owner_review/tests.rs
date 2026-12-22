use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, atomic::AtomicUsize},
};

use super::*;

#[test]
fn interactive_review_clock_uses_the_shorter_fixed_deadline_without_pause() {
    let offer = Instant::now();
    let request_expiry = offer + Duration::from_secs(60);
    for (delay, budget) in [(0, 45), (30, 30), (59, 1), (60, 0)] {
        let start = offer + Duration::from_secs(delay);
        let mut clock = ReviewClock::bounded(start, request_expiry);
        let deadline = start + Duration::from_secs(budget);
        assert_eq!(clock.initial_deadline(), deadline);
        assert_eq!(clock.hard_deadline(), deadline);
        clock.pause(start);
        assert!(clock.pause_left(start).is_zero());
        assert!(!clock.paused(start));
        assert!(clock.expired(deadline));
        if budget > 0 {
            assert!(!clock.expired(deadline - Duration::from_millis(1)));
        }
    }
}
use crate::broker_runner::{
    LaunchPhase, OperationError, StartOutcome,
    tests::{ReviewProbe, review_test_manager},
};

pub(super) fn command(index: u32, argv: &[&str], timeout: f64, output_limit: u32) -> LaunchCommand {
    LaunchCommand::new(r"C:\Synthetic\Tool.exe".to_owned(), argv.iter().map(|arg| (*arg).to_owned()).collect(),
        r"C:\Synthetic".to_owned(), timeout, output_limit, format!("{index:032x}")).expect("synthetic command")
}

struct FakeDialog<F> {
    calls: Arc<AtomicUsize>,
    panicked: Arc<AtomicBool>,
    answer: F,
}

impl<F> OwnerDialog for FakeDialog<F>
where F: Fn(DialogInput<'_>, &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> + Send + Sync
{
    fn show(&self, input: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match catch_unwind(AssertUnwindSafe(|| (self.answer)(input, keep_open))) {
            Ok(answer) => answer,
            Err(panic) => {
                self.panicked.store(true, Ordering::SeqCst);
                std::panic::resume_unwind(panic)
            }
        }
    }
}

struct Fixture {
    review: OwnerReview,
    now: Instant,
    clock: Arc<Mutex<Instant>>,
    calls: Arc<AtomicUsize>,
    panicked: Arc<AtomicBool>,
    probe: ReviewProbe,
}

impl Fixture {
    fn new() -> Self {
        Self::manager(None, false)
    }

    fn manager(fail_at: Option<LaunchPhase>, retire_on_assign: bool) -> Self {
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(now));
        let calls = Arc::new(AtomicUsize::new(0));
        let panicked = Arc::new(AtomicBool::new(false));
        let watch = SessionWatch::ready_for_test(7);
        let (jobs, probe) = review_test_manager(fail_at, retire_on_assign.then(|| watch.clone()));
        let review = OwnerReview {
            pending: Arc::new(PendingReviews::default()), jobs: Mutex::new(jobs), command_receipts: None, watch, language: Language::Ja,
            dialog: Arc::new(FakeDialog { calls: calls.clone(), panicked: panicked.clone(), answer: |_: DialogInput<'_>, guard: &mut (dyn FnMut() -> bool + Send)| {
                assert!(guard());
                Ok(DialogDecision::Approve)
            } }),
            owner_present: Arc::new(|| true),
            clock: Arc::new({ let clock = clock.clone(); move || *clock.lock().unwrap() }),
            shutdown: ReviewShutdown::default(),
            dialog_open: Arc::default(),
            child_grace: CHILD_GRACE,
        };
        Self { review, now, clock, calls, panicked, probe }
    }

    fn prepare(&self, command: LaunchCommand) -> PendingReview {
        self.review.pending.create_at(command, *self.clock.lock().unwrap()).ok().unwrap()
    }

    fn respond_with<F>(&mut self, answer: F)
    where F: Fn(DialogInput<'_>, &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> + Send + Sync + 'static
    {
        self.review.dialog = Arc::new(FakeDialog { calls: self.calls.clone(), panicked: self.panicked.clone(), answer });
    }

    fn calls(&self) -> usize { self.calls.load(Ordering::SeqCst) }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(!self.panicked.load(Ordering::SeqCst), "a fake-dialog assertion failed");
        }
    }
}

fn assert_outcome(
    outcome: &ReviewOutcome, status: &str, error: Option<&str>,
    stage: ReviewStage, reason: ReviewReason, state: ApprovalState, launch: LaunchState,
) {
    assert_eq!(outcome.status, status);
    assert_eq!(outcome.error, error);
    assert_eq!(outcome.diagnostics, ReviewDiagnostics { stage, reason, approval_state: state, launch_outcome: launch });
    assert!(!outcome.auto_retry);
}

fn assert_unavailable(outcome: &ReviewOutcome) {
    assert_outcome(outcome, "ERROR", Some("OwnerConfirmationUnavailable"), ReviewStage::FirstGui,
        ReviewReason::ConfirmationUnavailable, ApprovalState::NotConsumed, LaunchState::NotStarted);
}

pub(super) fn capture_diagnostics<T>(review: impl FnOnce() -> T) -> (T, Vec<String>) {
    assert!(CAPTURED_DIAGNOSTICS.replace(Some(Vec::new())).is_none());
    let result = review();
    (result, CAPTURED_DIAGNOSTICS.take().unwrap())
}

fn assert_revalidation_failed(outcome: &ReviewOutcome) {
    assert_outcome(outcome, "ERROR", Some("OwnerAuthorizationRequired"), ReviewStage::Revalidate,
        ReviewReason::AuthorizationFailed, ApprovalState::Consumed, LaunchState::NotStarted);
}

#[test]
fn review_clock_keeps_the_base_budget_and_expires_at_the_exact_boundary() {
    let start = Instant::now();
    let mut clock = ReviewClock::new(start);
    assert_eq!(clock.remaining(start), Duration::from_secs(45));
    let boundary = start + Duration::from_secs(45);
    assert!(!clock.expired(boundary - Duration::from_nanos(1)));
    assert!(clock.expired(boundary));
    clock.pause(boundary);
    assert!(!clock.paused(boundary));
    assert!(clock.expired(boundary + Duration::from_secs(1)));
    assert_eq!(clock.hard_deadline(), start + Duration::from_secs(225));
}

#[test]
fn review_clock_counts_cumulative_pause_and_resumes_at_the_cap() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut clock = ReviewClock::new(start);
    clock.pause(at(10));
    assert!(clock.paused(at(50)));
    assert_eq!(clock.remaining(at(50)), Duration::from_secs(35));
    clock.resume(at(50));
    assert!(!clock.paused(at(50)));
    assert_eq!(clock.remaining(at(55)), Duration::from_secs(30));
    clock.pause(at(55));
    assert!(clock.paused(at(194)));
    assert_eq!(clock.pause_left(at(194)), Duration::from_secs(1));
    assert!(!clock.paused(at(195)));
    assert_eq!(clock.remaining(at(195)), Duration::from_secs(30));
    clock.pause(at(200));
    assert_eq!(clock.remaining(at(200)), Duration::from_secs(25));
    assert_eq!(clock.pause_left(at(200)), Duration::ZERO);
    assert!(!clock.expired(at(224)));
    assert!(clock.expired(at(225)));
    clock.resume(at(226));
    assert!(clock.expired(at(226)));
}

#[test]
fn approve_passes_exact_values_and_starts_once() {
    let mut fixture = Fixture::new();
    let argv = ["日本語 & 😀", "", "  leading and trailing  "];
    let pending = fixture.prepare(command(1, &argv, 17.125, 65536));
    let expected_id = pending.pending_id().to_owned();
    let deadline = fixture.now + Duration::from_secs(45);
    fixture.respond_with(move |input, poll| {
        assert_eq!(input.command.executable(), r"C:\Synthetic\Tool.exe");
        assert_eq!(input.command.argv(), argv);
        assert_eq!(input.command.cwd(), r"C:\Synthetic");
        assert_eq!(input.command.timeout(), 17.125);
        assert_eq!(input.command.output_limit(), 65536);
        assert_eq!(input.pending_id, expected_id);
        assert_eq!(input.deadline, deadline);
        assert_eq!(input.language, Language::Ja);
        assert!(poll());
        Ok(DialogDecision::Approve)
    });
    let outcome = fixture.review.review_once(pending.pending_id());
    assert_outcome(&outcome, "RUNNING", None, ReviewStage::Launch, ReviewReason::LaunchAccepted,
        ApprovalState::Consumed, LaunchState::Started);
    assert_eq!(outcome.request_id.as_deref(), Some(pending.command().request_id()));
    assert_eq!(outcome.decision, Some("REVIEW"));
    let session = outcome.session.unwrap();
    assert!(!outcome.reused_session);
    assert_eq!(fixture.probe.spawn_count(), 1);
    assert_eq!(fixture.probe.resume_count(), 1);
    assert!(fixture.review.pending.pending_at(fixture.now).unwrap().is_empty());
    let duplicate = fixture.prepare(command(1, &argv, 17.125, 65536));
    assert_eq!(duplicate.pending_id(), pending.pending_id());
    assert_unavailable(&fixture.review.review_once(duplicate.pending_id()));
    assert_eq!(fixture.calls(), 1);
    assert_eq!(fixture.probe.spawn_count(), 1);
    let mut jobs = fixture.review.jobs.lock().unwrap();
    let terminal = jobs.wait_for(session, 15.0).unwrap().job;
    assert_eq!(terminal.terminal.map(|evidence| evidence.active_processes), Some(0));
    assert!(terminal.ledger_error.is_none());
    jobs.close().unwrap();

    let reused = ReviewOutcome::from_start(StartOutcome::Running { session, reused_session: true });
    assert_outcome(&reused, "RUNNING", None, ReviewStage::Launch, ReviewReason::LaunchAccepted,
        ApprovalState::Consumed, LaunchState::Started);
    assert_eq!(reused.session, Some(session));
    assert!(reused.reused_session);
}

#[test]
fn deny_close_and_timer_have_distinct_confirmed_retirement() {
    for (decision, stage, reason, state) in [
        (DialogDecision::Deny, "DENIED", ReviewReason::Denied, ApprovalState::Rejected),
        (DialogDecision::Closed, "TIMED_OUT", ReviewReason::Closed, ApprovalState::Expired),
        (DialogDecision::Expired, "TIMED_OUT", ReviewReason::Expired, ApprovalState::Expired),
    ] {
        let mut fixture = Fixture::new();
        let (ingress, receipts) = crate::command_receipts::live::Ingress::for_test();
        fixture.review.set_command_receipts(ingress);
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        *fixture.clock.lock().unwrap() += Duration::from_secs(50);
        let store = fixture.review.pending.clone();
        let clock = fixture.clock.clone();
        let expires = fixture.now + Duration::from_secs(95);
        fixture.respond_with(move |input, poll| {
            assert_eq!(input.deadline, expires);
            assert!(poll());
            if decision == DialogDecision::Expired {
                *clock.lock().unwrap() = expires;
                // A simultaneous create prunes expired unclaimed requests, but
                // the timer's claimed raw record must remain retireable.
                store.create_at(command(2, &[], 30.0, 2048), expires).ok().unwrap();
            }
            Ok(decision)
        });
        let outcome = fixture.review.review_once(pending.pending_id());
        assert_outcome(&outcome, stage, None, ReviewStage::FirstGui, reason, state, LaunchState::NotStarted);
        assert_eq!(outcome.required_action, (decision != DialogDecision::Deny).then_some("REPORT_AND_WAIT"));
        let duplicate = fixture.prepare(command(1, &[], 30.0, 2048));
        assert_eq!(duplicate.pending_id(), pending.pending_id());
        assert_unavailable(&fixture.review.review_once(duplicate.pending_id()));
        let expected_receipt = match decision {
            DialogDecision::Deny => crate::command_receipts::Outcome::Denied,
            DialogDecision::Closed => crate::command_receipts::Outcome::ReviewClosed,
            DialogDecision::Expired => crate::command_receipts::Outcome::ReviewExpired,
            _ => unreachable!(),
        };
        assert_eq!(receipts.try_recv().unwrap().outcome(), expected_receipt);
        assert!(receipts.try_recv().is_err());
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn paused_command_expiry_requires_the_adjusted_boundary_and_never_accepts_late_approval() {
    for (decision, answered_at, expired) in [
        (DialogDecision::Expired, 45, false),
        (DialogDecision::Expired, 80, true),
        (DialogDecision::Approve, 80, false),
    ] {
        let mut fixture = Fixture::new();
        let (ingress, receipts) = crate::command_receipts::live::Ingress::for_test();
        fixture.review.set_command_receipts(ingress);
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        let now = fixture.now;
        let caller_clock = Arc::clone(&fixture.clock);
        fixture.respond_with(move |input, keep_open| {
            assert!(keep_open());
            let mut timer = input.review_clock.lock().unwrap();
            timer.pause(now + Duration::from_secs(5));
            timer.resume(now + Duration::from_secs(40));
            *caller_clock.lock().unwrap() = now + Duration::from_secs(answered_at);
            Ok(decision)
        });
        let outcome = fixture.review.review_once(pending.pending_id());
        if expired {
            assert_outcome(&outcome, "TIMED_OUT", None, ReviewStage::FirstGui,
                ReviewReason::Expired, ApprovalState::Expired, LaunchState::NotStarted);
            assert_eq!(receipts.try_recv().unwrap().outcome(), crate::command_receipts::Outcome::ReviewExpired);
        } else {
            assert_unavailable(&outcome);
        }
        assert!(receipts.try_recv().is_err());
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn file_approval_during_pause_stops_accruing_time_at_the_decision() {
    struct PausedFileDialog {
        start: Instant,
        caller_clock: Arc<Mutex<Instant>>,
    }

    impl OwnerDialog for PausedFileDialog {
        fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            Err(DialogError::Unavailable)
        }

        fn show_file(&self, input: FileDialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send))
            -> Result<DialogDecision, DialogError>
        {
            if !keep_open() {
                return Err(DialogError::Invalidated);
            }
            input.review_clock.lock().unwrap().pause(self.start + Duration::from_secs(10));
            *self.caller_clock.lock().unwrap() = self.start + Duration::from_secs(60);
            Ok(DialogDecision::Approve)
        }
    }

    let mut fixture = Fixture::new();
    fixture.review.dialog = Arc::new(PausedFileDialog { start: fixture.now, caller_clock: Arc::clone(&fixture.clock) });
    let Ok(FileReview::Approved(approval)) = fixture.review.review_file(FileProposal::Directory { path: r"C:\Synthetic\New".into() })
        else { panic!("file approval during pause") };
    *fixture.clock.lock().unwrap() = fixture.now + Duration::from_secs(94);
    assert!(fixture.review.file_approval_current(&approval));
    *fixture.clock.lock().unwrap() = fixture.now + Duration::from_secs(95);
    assert!(!fixture.review.file_approval_current(&approval));
}

#[test]
fn file_dialog_panic_reports_one_step_and_preserves_review_unavailable() {
    use crate::{broker_files::{Operation, apply}, read_files::FullAccessRoots};

    const MARKER: &str = "SYNTHETIC_PRIVATE_PROPOSAL_MARKER";

    struct PanickingFileDialog(Arc<AtomicUsize>);

    impl OwnerDialog for PanickingFileDialog {
        fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            Err(DialogError::Unavailable)
        }

        fn show_file(&self, input: FileDialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send))
            -> Result<DialogDecision, DialogError>
        {
            if matches!(input.proposal, FileProposal::Create { content, .. } if content == MARKER) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            panic!("{MARKER}");
        }
    }

    let mut fixture = Fixture::new();
    let entered = Arc::new(AtomicUsize::new(0));
    fixture.review.dialog = Arc::new(PanickingFileDialog(Arc::clone(&entered)));
    let scratch = crate::broker_runner::tests::fixture();
    let roots = FullAccessRoots::from_paths(&[scratch.to_str().unwrap().to_owned()], &[]).unwrap();
    let destination = scratch.join("proposal.txt");
    let (outcome, lines) = capture_diagnostics(|| apply(&roots, &fixture.review, Operation::Create {
        path: destination.to_str().unwrap(), content: MARKER,
    }));
    assert_eq!(outcome, serde_json::json!({"status":"ERROR", "error":"ReviewUnavailable",
        "write_outcome":"NOT_STARTED", "auto_retry":false, "required_action":"REPORT_AND_WAIT"}));
    assert_eq!(entered.load(Ordering::Relaxed), 1);
    assert_eq!(lines, ["[DIAG] review unavailable step=panic after=show_dialog"]);
    assert!(lines.iter().all(|line| !line.contains(MARKER)));
    assert_eq!(fs::symlink_metadata(&destination).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(fixture.probe.spawn_count(), 0);
    drop(roots);
    fs::remove_dir(scratch).unwrap();
}

#[test]
fn file_post_dialog_invalidation_reports_one_step_and_preserves_review_unavailable() {
    use crate::{broker_files::{Operation, apply}, read_files::FullAccessRoots};

    const MARKER: &str = "SYNTHETIC_FILE_INVALIDATION_MARKER";

    struct InvalidatingFileDialog(SessionWatch);
    impl OwnerDialog for InvalidatingFileDialog {
        fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            Err(DialogError::Unavailable)
        }

        fn show_file(&self, input: FileDialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send))
            -> Result<DialogDecision, DialogError>
        {
            assert!(matches!(input.proposal, FileProposal::Create { content, .. } if content == MARKER));
            assert!(keep_open());
            self.0.close_for_test();
            Ok(DialogDecision::Deny)
        }
    }

    let mut fixture = Fixture::new();
    fixture.review.dialog = Arc::new(InvalidatingFileDialog(fixture.review.watch.clone()));
    let scratch = crate::broker_runner::tests::fixture();
    let roots = FullAccessRoots::from_paths(&[scratch.to_str().unwrap().to_owned()], &[]).unwrap();
    let destination = scratch.join("proposal.txt");
    let (outcome, lines) = capture_diagnostics(|| apply(&roots, &fixture.review, Operation::Create {
        path: destination.to_str().unwrap(), content: MARKER,
    }));
    assert_eq!(outcome, serde_json::json!({"status":"ERROR", "error":"ReviewUnavailable",
        "write_outcome":"NOT_STARTED", "auto_retry":false, "required_action":"REPORT_AND_WAIT"}));
    assert_eq!(lines, ["[DIAG] review invalidated step=file_decision"]);
    assert!(!lines[0].contains(MARKER));
    assert_eq!(fs::symlink_metadata(&destination).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(fixture.probe.spawn_count(), 0);
    drop(roots);
    fs::remove_dir(scratch).unwrap();
}

#[test]
fn command_text_display_failure_reports_only_its_step() {
    const MARKER: &str = "SYNTHETIC_COMMAND_MARKER";
    let argument = format!("{MARKER}\u{200b}");
    let fixture = Fixture::new();
    let pending = fixture.prepare(command(1, &[&argument], 30.0, 2048));
    let (outcome, lines) = capture_diagnostics(|| fixture.review.review_once(pending.pending_id()));
    assert_unavailable(&outcome);
    assert_eq!(lines, ["[DIAG] review display step=display:text_check"]);
    assert!(!lines[0].contains(MARKER));
    assert_eq!(fixture.calls(), 0);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn timed_keep_open_records_only_called_callbacks_in_original_order() {
    let watch = SessionWatch::ready_for_test(7);
    let binding = ReviewBinding::new(watch.snapshot().unwrap()).expect("synthetic review binding");
    let shutdown = ReviewShutdown::default();
    let clock = Cell::new(Instant::now());
    let calls = std::cell::RefCell::new(Vec::new());
    let ms = Duration::from_millis;

    for (owner_delay, active_delay, owner_ok, claim_ok, active_ok, shutdown_now, expected, trace) in [
        (32, 0, true, true, true, false, true, &["owner", "claim", "active"][..]),
        (0, 45, true, true, true, false, true, &["owner", "claim", "active"][..]),
        (10, 99, false, true, true, false, false, &["owner"][..]),
        (5, 99, true, false, true, false, false, &["owner", "claim"][..]),
        (0, 17, true, true, false, false, false, &["owner", "claim", "active"][..]),
        (99, 99, true, true, true, true, false, &[][..]),
    ] {
        if shutdown_now { shutdown.request(); }
        let duration_callback = |label, delay, result| {
            calls.borrow_mut().push(label);
            clock.set(clock.get() + ms(delay));
            result
        };
        assert_eq!(timed_keep_open(&shutdown, &binding,
            &|| duration_callback("owner", owner_delay, owner_ok),
            || duration_callback("claim", 6, claim_ok),
            || duration_callback("active", active_delay, active_ok), || clock.get()), expected);
        assert_eq!(&calls.take(), trace);
        // Keep the prior sample in TLS deliberately: the next invocation must reset it.
        assert_eq!(PRESENCE_CHECKS.get(), PresenceChecks {
            owner: ms(if trace.contains(&"owner") { owner_delay } else { 0 }),
            active: ms(if trace.contains(&"active") { active_delay } else { 0 }),
        });
    }
    PRESENCE_CHECKS.take();
}

#[test]
fn command_worker_reports_display_unless_keep_open_invalidates() {
    const MARKER: &str = "SYNTHETIC_COMMAND_WORKER_MARKER";
    for revoked in [false, true] {
        let mut fixture = Fixture::new();
        let pending = fixture.prepare(command(1, &[MARKER], 30.0, 2048));
        let shutdown = fixture.review.shutdown_handle();
        fixture.respond_with(move |input, keep_open| {
            assert_eq!(input.command.argv()[0], MARKER);
            assert!(keep_open());
            if revoked {
                shutdown.request();
                assert!(!keep_open());
            }
            Err(display_failure("display:measure_height"))
        });
        let (outcome, lines) = capture_diagnostics(|| fixture.review.review_once(pending.pending_id()));
        assert_unavailable(&outcome);
        let expected = if revoked {
            "[DIAG] review invalidated step=dialog_keep_open"
        } else {
            "[DIAG] review display step=display:measure_height"
        };
        assert_eq!(lines, [expected]);
        assert!(!lines[0].contains(MARKER));
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn unavailable_helpers_format_only_fixed_labels_and_win32_codes() {
    let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
        Err::<(), _>(unavailable("create_control:approve", 0))
    }));
    assert_eq!(result, Err(DialogError::Unavailable));
    assert_eq!(lines, ["[DIAG] review unavailable step=create_control:approve win32=0"]);

    let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
        Err::<(), _>(unavailable_os("dialog_thread_spawn", io::Error::from_raw_os_error(5)))
    }));
    assert_eq!(result, Err(DialogError::Unavailable));
    assert_eq!(lines, ["[DIAG] review unavailable step=dialog_thread_spawn win32=5"]);

    let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
        Err::<(), _>(unavailable_panic("check_owner"))
    }));
    assert_eq!(result, Err(DialogError::Unavailable));
    assert_eq!(lines, ["[DIAG] review unavailable step=panic after=check_owner"]);
}

#[test]
fn reports_only_the_terminal_review_error() {
    for (result, expected) in [
        (Err(DialogError::Display), Some("[DIAG] review display step=display:unknown")),
        (Err(DialogError::Invalidated), Some("[DIAG] review invalidated step=unknown")),
        (Ok(DialogDecision::Deny), None), (Ok(DialogDecision::Expired), None),
        (Ok(DialogDecision::Closed), None), (Ok(DialogDecision::Approve), None),
    ] {
        let (actual, lines) = capture_diagnostics(|| report_review_failure(|| {
            // A discarded diagnostic must never override the terminal result.
            unavailable("discarded", 0);
            result
        }));
        assert_eq!(actual, result);
        assert_eq!(lines, expected.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn no_dialog_for_missing_expired_unready_or_locked_session() {
    let mut fixture = Fixture::new();
    assert_unavailable(&fixture.review.review_once("00000000000000000000000000000000"));
    let expired = fixture.prepare(command(1, &[], 30.0, 2048));
    *fixture.clock.lock().unwrap() = expired.expires_at();
    assert_unavailable(&fixture.review.review_once(expired.pending_id()));
    let locked = fixture.prepare(command(2, &[], 30.0, 2048));
    fixture.review.owner_present = Arc::new(|| false);
    assert_unavailable(&fixture.review.review_once(locked.pending_id()));
    let unavailable = fixture.prepare(command(3, &[], 30.0, 2048));
    fixture.review.watch.close_for_test();
    fixture.review.owner_present = Arc::new(|| panic!("WTS queried with no Ready listener"));
    assert_unavailable(&fixture.review.review_once(unavailable.pending_id()));
    assert!(fixture.review.pending.pending_at(*fixture.clock.lock().unwrap()).unwrap().is_empty());
    assert_eq!(fixture.calls(), 0);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn display_rejects_controls_and_oversized_text_and_retires() {
    let fixture = Fixture::new();
    let long = "x".repeat(4097);
    for (index, arg) in ["line\nbreak", "\t", "a\u{85}b", "bidi\u{202e}suffix", "x\u{2028}y", &long,
        "\u{115f}", "\u{1160}", "\u{3164}", "\u{ffa0}", "\u{034f}", "\u{2800}",
        "\u{180b}", "\u{180c}", "\u{180d}", "\u{fe00}", "\u{fe0f}",
    ].into_iter().enumerate() {
        let index = index as u32;
        let pending = fixture.prepare(command(index, &[arg], 60.0, 128));
        assert_unavailable(&fixture.review.review_once(pending.pending_id()));
        let duplicate = fixture.prepare(command(index, &[arg], 60.0, 128));
        assert_eq!(duplicate.pending_id(), pending.pending_id());
        assert_unavailable(&fixture.review.review_once(duplicate.pending_id()));
    }
    assert!(fixture.review.pending.pending_at(fixture.now).unwrap().is_empty());
    assert_eq!(fixture.calls(), 0);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn invalidation_during_dialog_is_latched_even_if_session_recovers() {
    let mut fixture = Fixture::new();
    let pending = fixture.prepare(command(1, &[], 30.0, 2048));
    let active = Arc::new(AtomicBool::new(true));
    fixture.review.owner_present = Arc::new({ let active = active.clone(); move || active.load(Ordering::SeqCst) });
    fixture.respond_with(move |_, check| {
        assert!(check());
        active.store(false, Ordering::SeqCst);
        assert!(!check());
        active.store(true, Ordering::SeqCst);
        assert!(!check());
        Ok(DialogDecision::Approve)
    });
    assert_unavailable(&fixture.review.review_once(pending.pending_id()));
    assert_unavailable(&fixture.review.review_once(pending.pending_id()));
    assert_eq!(fixture.calls(), 1);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn binding_invalidation_and_shutdown_revoke_while_waiting() {
    for shutdown in [false, true] {
        let mut fixture = Fixture::new();
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        let token = fixture.review.shutdown_handle();
        let watch = fixture.review.watch.clone();
        fixture.respond_with(move |_, poll| {
            assert!(poll());
            if shutdown { token.request(); } else { watch.close_for_test(); }
            assert!(!poll());
            Err(DialogError::Invalidated)
        });
        assert_unavailable(&fixture.review.review_once(pending.pending_id()));
        assert!(fixture.review.pending.pending_at(fixture.now).unwrap().is_empty());
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn final_gui_check_and_late_approval_prove_not_consumed() {
    for late in [false, true] {
        let mut fixture = Fixture::new();
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        let watch = fixture.review.watch.clone();
        let clock = fixture.clock.clone();
        fixture.respond_with(move |input, poll| {
            assert!(poll());
            if late { *clock.lock().unwrap() = input.deadline; } else { watch.close_for_test(); }
            Ok(DialogDecision::Approve)
        });
        assert_unavailable(&fixture.review.review_once(pending.pending_id()));
        assert!(fixture.review.pending.pending_at(fixture.now).unwrap().is_empty());
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn a_queued_review_retires_if_session_changes_before_the_worker_executes() {
    let fixture = Fixture::new();
    let pending = fixture.prepare(command(1, &[], 5.0, 2048));
    let offered = fixture.review.offer_binding().unwrap();
    fixture.review.watch.event_for_test(7, 7); // WTS_SESSION_LOCK
    fixture.review.watch.event_for_test(7, 8); // WTS_SESSION_UNLOCK
    assert!(fixture.review.offer_binding().is_some());
    assert_unavailable(&fixture.review.review_bound(pending.pending_id(),offered,Default::default()));
    assert!(fixture.review.pending.pending_at(fixture.now).unwrap().is_empty());
    assert_eq!(fixture.calls(), 0);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn stuck_dialog_retires_the_claim_and_late_answer_cannot_launch() {
    let mut fixture = Fixture::new();
    fixture.review.child_grace = Duration::from_millis(20);
    let pending = fixture.prepare(command(1, &[], 30.0, 2048));
    let (release, blocked) = mpsc::sync_channel(1);
    let blocked = Mutex::new(blocked);
    let (shown, entered) = mpsc::sync_channel(1);
    let entered = Mutex::new(entered);
    let caller = thread::current().id();
    let calls = AtomicUsize::new(0);
    let now = fixture.now;
    let wait_started = Arc::new(Mutex::new(None));
    let recorded_wait = Arc::clone(&wait_started);
    fixture.review.clock = Arc::new(move || {
        if thread::current().id() == caller && calls.fetch_add(1, Ordering::SeqCst) == 1 {
            entered.lock().unwrap().recv_timeout(Duration::from_secs(2)).expect("fake dialog entered");
            *recorded_wait.lock().unwrap() = Some(Instant::now());
            now + Duration::from_secs(225) - Duration::from_millis(50)
        } else {
            now
        }
    });
    fixture.respond_with(move |_, poll| {
        assert!(poll());
        shown.send(()).unwrap();
        blocked.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!poll());
        Ok(DialogDecision::Approve)
    });
    let started = Instant::now();
    assert_unavailable(&fixture.review.review_once(pending.pending_id()));
    // The unpaused clock expired long before this fake caller time. Only the
    // full hard deadline plus grace leaves a 70 ms wait for the stuck dialog.
    assert!(wait_started.lock().unwrap().unwrap().elapsed() >= Duration::from_millis(70));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(fixture.review.dialog_open());
    let second = fixture.prepare(command(2, &[], 30.0, 2048));
    assert_unavailable(&fixture.review.review_once(second.pending_id()));
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.review.dialog_open() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fixture.calls(), 1);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn session_binding_and_expiry_are_revalidated_after_consumption() {
    for failure in ["lock", "binding", "expiry"] {
        let mut fixture = Fixture::new();
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        let clock = fixture.clock.clone();
        let store = fixture.review.pending.clone();
        let watch = fixture.review.watch.clone();
        let now = fixture.now;
        let expiry = fixture.now + Duration::from_secs(45);
        fixture.review.owner_present = Arc::new(move || {
            if store.pending_at(now).unwrap().is_empty() {
                match failure {
                    "lock" => return false,
                    "binding" => watch.close_for_test(),
                    "expiry" => *clock.lock().unwrap() = expiry,
                    _ => unreachable!(),
                }
            }
            true
        });
        assert_revalidation_failed(&fixture.review.review_once(pending.pending_id()));
        assert_unavailable(&fixture.review.review_once(pending.pending_id()));
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn dialog_errors_and_failed_retirement_remain_distinct() {
    for failed_retirement in [false, true] {
        let mut fixture = Fixture::new();
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        let store = fixture.review.pending.clone();
        fixture.respond_with(move |input, poll| {
            assert!(poll());
            if failed_retirement {
                store.reject(input.pending_id).unwrap();
                Ok(DialogDecision::Deny)
            } else {
                Err(DialogError::Unavailable)
            }
        });
        let (outcome, lines) = capture_diagnostics(|| fixture.review.review_once(pending.pending_id()));
        if failed_retirement {
            assert_outcome(&outcome, "OUTCOME_UNKNOWN", Some("OwnerConfirmationUnavailable"), ReviewStage::Launch,
                ReviewReason::LaunchUnknown, ApprovalState::Unknown, LaunchState::Unknown);
            assert!(lines.is_empty());
        } else {
            assert_unavailable(&outcome);
            assert_eq!(lines, ["[DIAG] review unavailable step=dialog_result win32=0"]);
        }
        assert_unavailable(&fixture.review.review_once(pending.pending_id()));
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.probe.spawn_count(), 0);
    }
}

#[test]
fn real_job_manager_maps_proven_refusals_and_launch_failures() {
    for (phase, state, error) in [
        (LaunchPhase::PreSpawn, LaunchState::NotStarted, "LaunchNotStarted"),
        (LaunchPhase::Spawning, LaunchState::Unknown, "LaunchOutcomeUnknown"),
    ] {
        let fixture = Fixture::manager(Some(phase), false);
        let pending = fixture.prepare(command(1, &[], 30.0, 2048));
        let outcome = fixture.review.review_once(pending.pending_id());
        let (status, reason) = if state == LaunchState::Unknown { ("OUTCOME_UNKNOWN", ReviewReason::LaunchUnknown) }
            else { ("ERROR", ReviewReason::LaunchNotStarted) };
        assert_outcome(&outcome, status, Some(error), ReviewStage::Launch, reason, ApprovalState::Consumed, state);
        assert_eq!(outcome.launch_phase, Some(phase));
        assert_eq!(fixture.probe.resume_count(), 0);
    }
    let fixture = Fixture::manager(None, true);
    let pending = fixture.prepare(command(1, &[], 30.0, 2048));
    assert_outcome(&fixture.review.review_once(pending.pending_id()), "DENY_REVIEW_RETIRED", Some("ReviewRetired"),
        ReviewStage::Launch, ReviewReason::LaunchNotStarted, ApprovalState::Consumed, LaunchState::NotStarted);
    assert_eq!(fixture.probe.spawn_count(), 1);
    assert_eq!(fixture.probe.resume_count(), 0);

    let fixture = Fixture::new();
    fixture.review.jobs.lock().unwrap().close().unwrap();
    let pending = fixture.prepare(command(1, &[], 30.0, 2048));
    assert_outcome(&fixture.review.review_once(pending.pending_id()), "ERROR", Some("JobManagerClosed"),
        ReviewStage::Launch, ReviewReason::LaunchNotStarted, ApprovalState::Consumed, LaunchState::NotStarted);
    assert_eq!(fixture.probe.spawn_count(), 0);
}

#[test]
fn every_static_start_reply_and_unclassified_failures_map_as_closed_outcomes() {
    for (status, error, state) in [
        ("BUSY", "SessionCapacity", LaunchState::NotStarted),
        ("BUSY", "ConcurrencyLimit", LaunchState::NotStarted),
        ("DENY_REPLAY_GUARD_FULL", "ProtectedBrokerLedgerRequired", LaunchState::NotStarted),
        ("DENY_DUPLICATE_CONFLICT", "RequestIdConflict", LaunchState::NotStarted),
        ("DENY_REVIEW_RETIRED", "ReviewRetired", LaunchState::NotStarted),
        ("ERROR", "JobManagerClosed", LaunchState::NotStarted),
        ("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown", LaunchState::Unknown),
        ("DENY_DUPLICATE_UNKNOWN", "PossibleDuplicateLaunchOutcomeUnknown", LaunchState::Unknown),
        ("DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInThisRun", LaunchState::Unknown),
        ("DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInEarlierRun", LaunchState::Unknown),
        ("DENY_DUPLICATE_EXPIRED", "RequestIdRetired", LaunchState::Unknown),
        ("UNKNOWN", "LaunchOutcomeUnknown", LaunchState::Unknown),
        ("OUTCOME_UNKNOWN", "LaunchOutcomeUnknown", LaunchState::Unknown),
    ] {
        let reason = if state == LaunchState::Unknown { ReviewReason::LaunchUnknown } else { ReviewReason::LaunchNotStarted };
        assert_outcome(&ReviewOutcome::from_start(StartOutcome::Refused { status, error }), status, Some(error),
            ReviewStage::Launch, reason, ApprovalState::Consumed, state);
    }
    for result in [
        ReviewOutcome::from_start(StartOutcome::Refused { status: "UNMAPPED", error: "synthetic unmapped result" }),
        ReviewOutcome::from_start(StartOutcome::Refused { status: "BUSY", error: "synthetic unrecognized error" }),
        ReviewOutcome::start(format!("{:032x}", 1), || panic!("synthetic start panic")),
        ReviewOutcome::from_start(StartOutcome::LaunchOutcomeUnknown { phase: LaunchPhase::Resumed,
            error: OperationError { operation: "synthetic operation", win32: None }, cleanup_error: None }),
    ] {
        assert_outcome(&result, "OUTCOME_UNKNOWN", Some("LaunchOutcomeUnknown"), ReviewStage::Launch,
            ReviewReason::LaunchUnknown, ApprovalState::Consumed, LaunchState::Unknown);
    }
}

#[test]
fn approved_launch_type_is_confined_to_the_review_runner_and_b4_tests() {
    fn recurse(directory: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory).expect("source directory") {
            let entry = entry.expect("source entry");
            let kind = entry.file_type().expect("source entry kind");
            if kind.is_dir() {
                recurse(&entry.path(), files);
            } else if kind.is_file() && entry.path().extension().is_some_and(|ext| ext == "rs") {
                files.push(entry.path());
            }
        }
    }
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    recurse(&source, &mut files);
    let permitted_runner_lines = ["pub struct ApprovedLaunch {", "impl ApprovedLaunch {",
        "pub fn start(&mut self, approved: ApprovedLaunch) -> StartOutcome {",
        "let ApprovedLaunch { command, review, interactive } = approved;"];
    for file in files {
        let relative = file.strip_prefix(&source).expect("source relative path");
        if relative.starts_with("owner_review") || relative == Path::new("owner_review.rs")
            || relative == Path::new("broker_runner/tests.rs") || relative == Path::new("broker_runner/native_tests.rs")
        {
            continue;
        }
        let code = fs::read_to_string(&file).expect("Rust source file");
        let lines: Vec<_> = code.lines().collect();
        for (index, line) in lines.iter().enumerate().filter(|(_, line)| line
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_').any(|token| token == "ApprovedLaunch"))
        {
            let line = line.trim();
            // These existing helpers only forward an already-approved token.
            // The crate-visible synthetic entry must stay cfg(test)-only.
            let private_forwarder = line == "fn start_inner(&mut self,approved:ApprovedLaunch,";
            let test_forwarder = line == concat!("pub(crate) fn start_synthetic(&mut self,approved:ApprovedLaunch,",
                "origin:crate::command_receipts::synthetic::Origin) -> StartOutcome {")
                && index.checked_sub(1).and_then(|i| lines.get(i)).is_some_and(|previous| previous.trim() == "#[cfg(test)]");
            assert!(relative == Path::new("broker_runner.rs")
                && (permitted_runner_lines.contains(&line) || private_forwarder || test_forwarder),
                "approval authority escaped the review module in {}", relative.display());
        }
    }
}

#[test]
fn review_diagnostics_do_not_wait_for_a_stderr_lock_held_by_another_thread() {
    // The Broker's main thread holds `io::stderr().lock()` for its whole run.
    let held = io::stderr().lock();
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        write_diagnostic("[DIAG] review stage=test_unlocked_write");
        let _ = send.send(());
    });
    let finished = receive.recv_timeout(Duration::from_secs(5)).is_ok();
    drop(held);
    assert!(finished, "a review thread blocked on the Broker's held stderr lock");
}
