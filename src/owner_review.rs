//! Broker-local, single-use command review. Another same-user process can post
//! messages to the window, as with the Python dialog. The original session
//! binding and one-use consumption still apply. No pipe or MCP wiring yet.

mod dialog;
mod outcome;
mod pending;
#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    fmt,
    fs::File,
    io::{self, Write},
    mem::ManuallyDrop,
    os::windows::io::{AsRawHandle, FromRawHandle},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}, mpsc},
    thread,
    time::{Duration, Instant},
};

use crate::{
    broker_runner::{ApprovedLaunch, InputOutcome, InteractiveLaunch, JobManager, JobView, LaunchCommand},
    broker_server::{ReviewBinding, SessionWatch},
    doctor::{Language, configured_language},
    windows_broker_identity::{local_owner_evidence, query_session},
};

use dialog::{DisplayText, NativeOwnerDialog};
use pending::{Claim, Consume};
pub use pending::{PendingError, PendingReview, PendingReviews};
pub use outcome::{ApprovalState, LaunchState, ReviewDiagnostics, ReviewOutcome, ReviewReason, ReviewStage};

const DIALOG_BUDGET: Duration = Duration::from_secs(45);
const DIALOG_PAUSE_CAP: Duration = Duration::from_secs(180);
const DIALOG_LIMIT: Duration = DIALOG_BUDGET.saturating_add(DIALOG_PAUSE_CAP);
const CHILD_GRACE: Duration = Duration::from_secs(3);
// The Python limits are 65,536 UTF-8 bytes for content and 16,384 for a diff.
// Both fit this UTF-16 limit before the native control's line-end conversion.
pub(crate) const FILE_BODY_MAX_UNITS: usize = 65_536;

#[derive(Clone, Copy)]
struct ReviewClock {
    start: Instant,
    fixed_deadline: Option<Instant>,
    paused_total: Duration,
    paused_since: Option<Instant>,
}

impl ReviewClock {
    fn new(start: Instant) -> Self {
        Self { start, fixed_deadline: None, paused_total: Duration::ZERO, paused_since: None }
    }

    fn bounded(start: Instant, expiry: Instant) -> Self {
        Self { fixed_deadline: Some((start + DIALOG_BUDGET).min(expiry)), ..Self::new(start) }
    }

    fn initial_deadline(&self) -> Instant { self.fixed_deadline.unwrap_or(self.start + DIALOG_BUDGET) }

    fn hard_deadline(&self) -> Instant { self.fixed_deadline.unwrap_or(self.start + DIALOG_LIMIT) }

    fn paused_time(&self, now: Instant) -> Duration {
        let current = self.paused_since.map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.paused_total.saturating_add(current).min(DIALOG_PAUSE_CAP)
    }

    fn remaining(&self, now: Instant) -> Duration {
        (self.initial_deadline() + self.paused_time(now)).saturating_duration_since(now)
    }

    fn expired(&self, now: Instant) -> bool { self.remaining(now).is_zero() }

    fn pause_left(&self, now: Instant) -> Duration {
        if self.fixed_deadline.is_some() { Duration::ZERO } else { DIALOG_PAUSE_CAP - self.paused_time(now) }
    }

    fn paused(&self, now: Instant) -> bool {
        self.paused_since.is_some() && !self.pause_left(now).is_zero()
    }

    fn pause(&mut self, now: Instant) {
        if self.paused_since.is_none() && !self.expired(now) && !self.pause_left(now).is_zero() {
            self.paused_since = Some(now);
        }
    }

    fn resume(&mut self, now: Instant) {
        self.paused_total = self.paused_time(now);
        self.paused_since = None;
    }
}

type SharedReviewClock = Arc<Mutex<ReviewClock>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogDecision { Approve, Deny, Expired, Closed }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogError { Unavailable, Display, Invalidated }

#[derive(Clone, Copy)]
enum ReviewDiagnostic {
    UnavailableStep { name: &'static str, win32: u32 },
    UnavailablePanic { after: &'static str },
    Display { step: &'static str, area: Option<(i32, i32)> },
    Invalidated { step: &'static str },
    PresencePoll { timing: dialog::PresencePoll, ui_gap_ms: u64 },
}

impl fmt::Display for ReviewDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnavailableStep { name, win32 } => write!(f, "[DIAG] review unavailable step={name} win32={win32}"),
            Self::UnavailablePanic { after } => write!(f, "[DIAG] review unavailable step=panic after={after}"),
            Self::Display { step, area } => {
                write!(f, "[DIAG] review display step={step}")?;
                if let Some((width, height)) = area { write!(f, " area={width}x{height}")?; }
                Ok(())
            }
            Self::Invalidated { step } => write!(f, "[DIAG] review invalidated step={step}"),
            Self::PresencePoll { timing, ui_gap_ms } => write!(f,
                "[DIAG] review invalidated step=ui_presence_poll late_ms={} check_ms={} owner_ms={} active_ms={} age_ms={} ui_gap_ms={ui_gap_ms}",
                timing.late.as_millis(), timing.check.as_millis(), timing.owner.as_millis(),
                timing.active.as_millis(), timing.age.as_millis()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PresenceChecks {
    owner: Duration,
    active: Duration,
}

thread_local! {
    // Only the dialog-call thread reads and writes this for each keep_open call.
    static PRESENCE_CHECKS: Cell<PresenceChecks> = const {
        Cell::new(PresenceChecks { owner: Duration::ZERO, active: Duration::ZERO })
    };
    // Workers send this with their answer. Only the caller that returns the
    // terminal error writes it, even when a timed-out worker exits later.
    static REVIEW_DIAGNOSTIC: Cell<Option<ReviewDiagnostic>> = const { Cell::new(None) };
    #[cfg(test)]
    static CAPTURED_DIAGNOSTICS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

fn unavailable(name: &'static str, win32: u32) -> DialogError {
    REVIEW_DIAGNOSTIC.set(Some(ReviewDiagnostic::UnavailableStep { name, win32 }));
    DialogError::Unavailable
}

fn unavailable_os(name: &'static str, error: io::Error) -> DialogError {
    unavailable(name, error.raw_os_error().map_or(0, |code| code as u32))
}

fn unavailable_panic(after: &'static str) -> DialogError {
    REVIEW_DIAGNOSTIC.set(Some(ReviewDiagnostic::UnavailablePanic { after }));
    DialogError::Unavailable
}

fn display_failure(step: &'static str) -> DialogError {
    REVIEW_DIAGNOSTIC.set(Some(ReviewDiagnostic::Display { step, area: None }));
    DialogError::Display
}

fn invalidated(step: &'static str) -> DialogError {
    REVIEW_DIAGNOSTIC.set(Some(ReviewDiagnostic::Invalidated { step }));
    DialogError::Invalidated
}

fn report_review_failure<T>(review: impl FnOnce() -> Result<T, DialogError>) -> Result<T, DialogError> {
    let previous = REVIEW_DIAGNOSTIC.take();
    let result = review();
    let diagnostic = REVIEW_DIAGNOSTIC.replace(previous);
    use ReviewDiagnostic::{Display, Invalidated, PresencePoll, UnavailablePanic, UnavailableStep};
    let diagnostic = match (result.as_ref(), diagnostic) {
        (Ok(_), _) => return result,
        (Err(DialogError::Unavailable), Some(step @ (UnavailableStep { .. } | UnavailablePanic { .. }))) => step,
        (Err(DialogError::Display), Some(step @ Display { .. })) => step,
        (Err(DialogError::Invalidated), Some(step @ (Invalidated { .. } | PresencePoll { .. }))) => step,
        (Err(DialogError::Unavailable), _) => UnavailableStep { name: "dialog_result", win32: 0 },
        (Err(DialogError::Display), _) => Display { step: "display:unknown", area: None },
        (Err(DialogError::Invalidated), _) => Invalidated { step: "unknown" },
    };
    write_diagnostic(diagnostic);
    result
}

pub(crate) fn write_diagnostic(diagnostic: impl fmt::Display) {
    #[cfg(test)]
    if CAPTURED_DIAGNOSTICS.with_borrow_mut(|lines| {
        let Some(lines) = lines else { return false };
        lines.push(diagnostic.to_string());
        true
    }) {
        return;
    }
    // The Broker's main thread holds `io::stderr().lock()` for its whole run, so a
    // locked write from a review thread would wait forever and stall the review.
    // Write the whole line through the raw handle instead, without taking that lock.
    let line = format!("{diagnostic}\n");
    let handle = io::stderr().as_raw_handle();
    if handle.is_null() {
        return;
    }
    // SAFETY: borrows the process stderr handle; ManuallyDrop never closes it.
    let mut stderr = ManuallyDrop::new(unsafe { File::from_raw_handle(handle) });
    let _ = stderr.write_all(line.as_bytes());
}

pub struct DialogInput<'a> {
    pub command: &'a LaunchCommand,
    pub pending_id: &'a str,
    /// Initial deadline before any pause.
    pub deadline: Instant,
    pub language: Language,
    display: DisplayText,
    review_clock: SharedReviewClock,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileProposal {
    Directory { path: String },
    Create { path: String, content: String, sha256: String },
    Move { source: String, destination: String },
    Edit { path: String, old_sha256: String, new_sha256: String, diff: String },
    InteractiveLaunch { request_id: String, executable: String, argv: Vec<String>, cwd: String, timeout: String },
    InteractiveInput { session_id: String, input_id: String, line: String },
    WindowAction(WindowActionProposal),
}

/// The display payload is deliberately opaque outside the review implementation.
#[derive(PartialEq, Eq)]
pub struct WindowActionProposal {
    app: String,
    kind: WindowActionKind,
    text: Option<String>,
    picture: Arc<WindowPicture>,
    comparison: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowActionKind { Click, Up, Down, Text, Focus }

#[derive(PartialEq, Eq)]
struct WindowPicture { pixels: Vec<u8>, width: i32, height: i32, point: [i32; 2] }

impl fmt::Debug for WindowActionProposal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WindowActionProposal { redacted }")
    }
}
impl WindowActionProposal {
    pub(crate) fn new(app: &str, op: &crate::window_action::Operation, p: &crate::window_action::Preview) -> Option<Self> {
        use crate::window_action::{Direction, Operation};
        if !(1..=640).contains(&p.width) || !(1..=240).contains(&p.height)
            || p.point[0]>=p.width || p.point[1]>=p.height || p.rgb.len()!=3*p.width*p.height
        { return None; }
        let (kind,text) = match op {
            Operation::Click => (WindowActionKind::Click,None),
            Operation::FocusOnly => (WindowActionKind::Focus,None),
            Operation::Scroll(Direction::Up) => (WindowActionKind::Up,None),
            Operation::Scroll(Direction::Down) => (WindowActionKind::Down,None),
            Operation::SetText(s) if crate::window_action::valid_text(s) => (WindowActionKind::Text,Some(s.clone())),
            Operation::SetText(_) => return None,
        };
        let mut pixels=Vec::with_capacity(p.width*p.height*4);
        for c in p.rgb.chunks_exact(3) { pixels.extend_from_slice(&[c[2],c[1],c[0],0]); }
        Some(Self {app:app.to_owned(),kind,text,comparison:false,picture:Arc::new(WindowPicture {
            pixels,width:p.width as i32,height:p.height as i32,point:p.point.map(|x|x as i32),
        })})
    }

    pub(crate) fn comparison(app:&str, op:&crate::window_action::Operation,
        before:&crate::window_action::Preview, after:&crate::window_action::Preview,
    ) -> Option<Self> {
        if !matches!(op,crate::window_action::Operation::SetText(_)) {return None;}
        let pair=crate::window_action::Preview::pair(before,after)?;
        let mut proposal=Self::new(app,op,&pair)?;
        proposal.comparison=true;
        Some(proposal)
    }
}

pub struct FileDialogInput<'a> {
    pub proposal: &'a FileProposal,
    pub review_id: &'a str,
    /// Initial deadline before any pause.
    pub deadline: Instant,
    pub language: Language,
    display: DisplayText,
    review_clock: SharedReviewClock,
}

enum DialogSubject {
    Command(PendingReview),
    File { proposal: FileProposal, review_id: String },
}

pub(crate) struct FileApproval {
    binding: ReviewBinding,
    review_clock: SharedReviewClock,
}

pub(crate) enum FileReview { Approved(FileApproval), Denied, Expired, Closed }

#[derive(Clone, Copy)]
pub(crate) enum InputReview { Sent, Denied, Expired, Closed, Unknown }

pub(crate) struct DialogSlot(Arc<AtomicBool>);

impl Drop for DialogSlot {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

pub trait OwnerDialog: Send + Sync {
    /// Check authorization before showing and at least every 150 ms while
    /// open. A failed check closes the dialog without reporting a decision.
    fn show(
        &self, input: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<DialogDecision, DialogError>;

    fn show_file(
        &self, _input: FileDialogInput<'_>, _keep_open: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<DialogDecision, DialogError> {
        Err(unavailable("file_dialog_unsupported", 0))
    }
}

#[derive(Clone, Default)]
pub struct ReviewShutdown(Arc<AtomicBool>);

impl ReviewShutdown {
    pub fn request(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub struct OwnerReview {
    pending: Arc<PendingReviews>,
    jobs: Mutex<JobManager>,
    command_receipts: Option<crate::command_receipts::live::Ingress>,
    watch: SessionWatch,
    language: Language,
    dialog: Arc<dyn OwnerDialog>,
    owner_present: Arc<dyn Fn() -> bool + Send + Sync>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    shutdown: ReviewShutdown,
    dialog_open: Arc<AtomicBool>,
    #[cfg(test)]
    child_grace: Duration,
}

impl OwnerReview {
    pub fn new(
        pending: Arc<PendingReviews>, jobs: JobManager, watch: SessionWatch, profile: Option<&str>,
    ) -> Result<Self, DialogError> {
        let session = Self::local_session()?;
        let (language, _) = configured_language(profile).map_err(|_| DialogError::Unavailable)?;
        Ok(Self::native(pending, jobs, watch, language, session))
    }

    /// Use the language already validated at Broker startup.
    pub fn with_language(
        pending: Arc<PendingReviews>, jobs: JobManager, watch: SessionWatch, language: Language,
    ) -> Result<Self, DialogError> {
        let session = Self::local_session()?;
        Ok(Self::native(pending, jobs, watch, language, session))
    }

    fn local_session() -> Result<u32, DialogError> {
        // The only production SessionWatch comes from BrokerServer::start or
        // start_named, which register for the same primary-token session of
        // this process.
        let owner = local_owner_evidence().map_err(|_| DialogError::Unavailable)?;
        if !owner.eligible() {
            return Err(DialogError::Unavailable);
        }
        Ok(owner.session)
    }

    fn native(
        pending: Arc<PendingReviews>, jobs: JobManager, watch: SessionWatch, language: Language, session: u32,
    ) -> Self {
        Self {
            pending, jobs: Mutex::new(jobs), command_receipts: None, watch, language,
            dialog: Arc::new(NativeOwnerDialog),
            owner_present: Arc::new(move || matches!(query_session(session), Ok((true, true)))),
            clock: Arc::new(Instant::now),
            shutdown: ReviewShutdown::default(),
            dialog_open: Arc::default(),
            #[cfg(test)]
            child_grace: CHILD_GRACE,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(pending: Arc<PendingReviews>, jobs: JobManager, watch: SessionWatch, dialog: impl OwnerDialog + 'static) -> Self {
        Self {
            pending, jobs: Mutex::new(jobs), command_receipts: None, watch, language: Language::En,
            dialog: Arc::new(dialog), owner_present: Arc::new(|| true), clock: Arc::new(Instant::now),
            shutdown: ReviewShutdown::default(), dialog_open: Arc::default(), child_grace: CHILD_GRACE,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_file_test_clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub(crate) fn pending_store(&self) -> &PendingReviews { &self.pending }

    pub(crate) fn jobs(&self) -> &Mutex<JobManager> { &self.jobs }

    pub(crate) fn offer_binding(&self) -> Option<ReviewBinding> {
        self.watch.snapshot().and_then(ReviewBinding::new).filter(|binding| self.guard(binding))
    }

    /// The pinned local Owner is present now: same session watch, active and
    /// unlocked, and no shutdown. Required on every archive read; no window.
    pub(crate) fn owner_verified(&self) -> bool { self.offer_binding().is_some() }

    pub(crate) fn dialog_open(&self) -> bool { self.dialog_open.load(Ordering::Acquire) }

    pub fn shutdown_handle(&self) -> ReviewShutdown {
        self.shutdown.clone()
    }

    pub fn review_once(&self, pending_id: &str) -> ReviewOutcome {
        self.review_with_binding(pending_id, || self.watch.snapshot().and_then(ReviewBinding::new), None,
            #[cfg(test)] Default::default())
    }

    pub(crate) fn review_bound(&self,pending_id:&str,binding:ReviewBinding,
        #[cfg(test)] receipt_origin:crate::command_receipts::synthetic::Origin,
    ) -> ReviewOutcome {
        self.review_with_binding(pending_id,|| Some(binding),None,#[cfg(test)] receipt_origin)
    }

    pub(crate) fn review_bound_interactive(
        &self, pending_id: &str, binding: ReviewBinding, launch: InteractiveLaunch,
    ) -> ReviewOutcome {
        self.review_with_binding(pending_id, || Some(binding), Some(launch), #[cfg(test)] Default::default())
    }

    fn review_with_binding(
        &self, pending_id: &str, binding: impl FnOnce() -> Option<ReviewBinding>, interactive: Option<InteractiveLaunch>,
        #[cfg(test)] receipt_origin:crate::command_receipts::synthetic::Origin,
    ) -> ReviewOutcome {
        let now = (self.clock)();
        let pending = match self.pending.claim(pending_id, now) {
            Claim::Missing => return ReviewOutcome::unavailable(),
            Claim::AlreadyClaimed | Claim::Unavailable => return ReviewOutcome::unconfirmed(),
            Claim::Live(pending) => pending,
        };
        if pending.command().interactive() != interactive.is_some() {
            return self.retire(&pending, ReviewOutcome::authorization_failed());
        }
        let review_clock = Arc::new(Mutex::new(match &interactive {
            Some(launch) => ReviewClock::bounded(now, launch.expires_at),
            None => ReviewClock::new(now),
        }));
        let Some(binding) = binding().filter(ReviewBinding::still_valid) else {
            return self.retire(&pending, ReviewOutcome::unavailable());
        };
        let answer = report_review_failure(|| {
            let display = DisplayText::new(pending.command(), self.language)?;
            let slot = self.reserve_dialog()?;
            self.dialog_answer(slot, DialogSubject::Command(pending.clone()), &binding, &review_clock, display, || true)
        });
        if answer.is_err() || !self.guard(&binding) {
            return self.retire(&pending, ReviewOutcome::unavailable());
        }
        match answer {
            Ok(DialogDecision::Expired) if review_clock.lock().is_ok_and(|timer| timer.expired((self.clock)())) => {
                return self.retire_with_receipt(&pending, ReviewOutcome::timed_out(ReviewReason::Expired),
                    crate::command_receipts::Outcome::ReviewExpired);
            }
            Ok(DialogDecision::Closed) => {
                return self.retire_with_receipt(&pending, ReviewOutcome::timed_out(ReviewReason::Closed),
                    crate::command_receipts::Outcome::ReviewClosed);
            }
            Ok(DialogDecision::Deny) => return self.retire_with_receipt(&pending, ReviewOutcome::denied(),
                crate::command_receipts::Outcome::Denied),
            Ok(DialogDecision::Approve) if self.review_current(&review_clock) => {}
            _ => return self.retire(&pending, ReviewOutcome::unavailable()),
        }

        let consumed = match self.pending.consume(&pending, (self.clock)()) {
            Consume::Live(consumed) => consumed,
            Consume::Expired => return ReviewOutcome::unavailable(),
            Consume::Unavailable => return ReviewOutcome::unconfirmed(),
        };
        let command = consumed.command();
        let request_id = command.request_id().to_owned();
        // The store and replay cache share the immutable reviewed request.
        // Reconstruct solely from those same values for the owning runner API.
        let command = command.clone();
        let approved = if let Some(launch) = interactive {
            match self.review_interactive_launch(pending_id, &command, &binding, &launch) {
                Ok(approval) => {
                    let active = self.approval_guard(approval);
                    if !active() || !launch.current() {
                        return ReviewOutcome::authorization_failed();
                    }
                    ApprovedLaunch::interactive(command, binding.clone(), launch, active)
                }
                Err(outcome) => return outcome,
            }
        } else {
            ApprovedLaunch::new(command, binding.clone())
        };
        let Ok(mut jobs) = self.jobs.lock() else { return ReviewOutcome::unconfirmed() };
        if !self.guard(&binding) || (!consumed.command().interactive() && !self.review_current(&review_clock)) {
            return ReviewOutcome::authorization_failed();
        }
        ReviewOutcome::start(request_id, || {
            #[cfg(test)]
            { jobs.start_synthetic(approved,receipt_origin) }
            #[cfg(not(test))]
            { jobs.start(approved) }
        })
    }

    fn review_interactive_launch(
        &self, id: &str, command: &LaunchCommand, binding: &ReviewBinding, launch: &InteractiveLaunch,
    ) -> Result<FileApproval, ReviewOutcome> {
        let proposal = FileProposal::InteractiveLaunch {
            request_id: command.request_id().to_owned(), executable: command.executable().to_owned(),
            argv: command.argv().to_owned(), cwd: command.cwd().to_owned(), timeout: command.timeout().to_string(),
        };
        let mut outcome = match self.interactive_dialog(id.into(), proposal, binding.clone(), launch.expires_at, || true) {
            Ok(FileReview::Approved(approval)) => return Ok(approval),
            Ok(FileReview::Denied) => ReviewOutcome::denied(),
            Ok(FileReview::Expired) => ReviewOutcome::timed_out(ReviewReason::Expired),
            Ok(FileReview::Closed) => ReviewOutcome::timed_out(ReviewReason::Closed),
            Err(_) => ReviewOutcome::unavailable(),
        };
        outcome.diagnostics.stage = ReviewStage::SecondGui;
        Err(outcome)
    }

    pub(crate) fn review_input(
        &self, id: String, session_id: String, input_id: String, line: String, binding: ReviewBinding, view: JobView,
    ) -> InputReview {
        let probe = view.clone();
        let expiry = (self.clock)() + DIALOG_BUDGET;
        let proposal = FileProposal::InteractiveInput { session_id, input_id, line: line.clone() };
        match self.interactive_dialog(id, proposal, binding, expiry, move || probe.input_active()) {
            Ok(FileReview::Approved(approval)) => match view.write_input(line.into_bytes(), self.approval_guard(approval)) {
                InputOutcome::Sent => InputReview::Sent,
                InputOutcome::NotStarted => InputReview::Denied,
                InputOutcome::Unknown => InputReview::Unknown,
            },
            Ok(FileReview::Expired) => InputReview::Expired,
            Ok(FileReview::Closed) => InputReview::Closed,
            Ok(FileReview::Denied) | Err(_) => InputReview::Denied,
        }
    }

    fn approval_guard(&self, approval: FileApproval) -> impl Fn() -> bool + Send + Sync + 'static {
        let shutdown = self.shutdown.clone();
        let owner_present = self.owner_present.clone();
        let clock = self.clock.clone();
        move || owner_guard(&shutdown, &approval.binding, owner_present.as_ref())
            && approval.review_clock.lock().is_ok_and(|timer| !timer.expired(clock()))
    }

    fn interactive_dialog(
        &self, id: String, proposal: FileProposal, binding: ReviewBinding, expiry: Instant,
        active: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<FileReview, DialogError> {
        report_review_failure(|| {
            let now = (self.clock)();
            if now >= expiry {
                return Ok(FileReview::Expired);
            }
            let review_clock = Arc::new(Mutex::new(ReviewClock::bounded(now, expiry)));
            let display = DisplayText::file(&proposal, self.language)?;
            let slot = self.reserve_dialog()?;
            let subject = DialogSubject::File { proposal, review_id: id };
            let answer = self.dialog_answer(slot, subject, &binding, &review_clock, display, active);
            if !self.guard(&binding) {
                return Err(invalidated("interactive_decision"));
            }
            if !self.review_current(&review_clock) {
                return Ok(FileReview::Expired);
            }
            match answer? {
                DialogDecision::Approve => Ok(FileReview::Approved(FileApproval { binding, review_clock })),
                DialogDecision::Deny => Ok(FileReview::Denied),
                DialogDecision::Closed => Ok(FileReview::Closed),
                DialogDecision::Expired => Err(invalidated("interactive_expiry")),
            }
        })
    }

    fn guard(&self, binding: &ReviewBinding) -> bool {
        owner_guard(&self.shutdown, binding, self.owner_present.as_ref())
    }

    fn review_current(&self, review_clock: &SharedReviewClock) -> bool {
        let now = (self.clock)();
        review_clock.lock().is_ok_and(|timer| !timer.expired(now))
    }

    pub(crate) fn review_file(&self, proposal: FileProposal) -> Result<FileReview, DialogError> {
        let slot = report_review_failure(|| self.reserve_dialog())?;
        self.review_reserved_file(slot, proposal, self.offer_binding())
    }

    pub(crate) fn review_reserved_file(
        &self, slot: DialogSlot, proposal: FileProposal, binding: Option<ReviewBinding>,
    ) -> Result<FileReview, DialogError> {
        self.review_reserved_file_while(slot, proposal, binding, || true)
    }

    pub(crate) fn review_reserved_file_while(
        &self, slot: DialogSlot, proposal: FileProposal, binding: Option<ReviewBinding>,
        active: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<FileReview, DialogError> {
        report_review_failure(|| {
            let review_clock = Arc::new(Mutex::new(ReviewClock::new((self.clock)())));
            let display = DisplayText::file(&proposal, self.language)?;
            let binding = binding.ok_or_else(|| unavailable("file_binding", 0))?;
            let review_id = random_review_id::<8>()?;
            let subject = DialogSubject::File { proposal, review_id };
            let answer = self.dialog_answer(slot, subject, &binding, &review_clock, display, active)?;
            let now = (self.clock)();
            let expired = review_clock.lock().map_err(|_| invalidated("file_review_clock"))?.expired(now);
            match answer {
                // The dialog has already proved freshness. The operation checks the same
                // binding again after checking the destination, before giving it authority.
                DialogDecision::Approve if !expired => Ok(FileReview::Approved(FileApproval { binding, review_clock })),
                DialogDecision::Deny if self.guard(&binding) => Ok(FileReview::Denied),
                DialogDecision::Expired if expired && self.guard(&binding) => Ok(FileReview::Expired),
                DialogDecision::Closed if self.guard(&binding) => Ok(FileReview::Closed),
                _ => Err(invalidated("file_decision")),
            }
        })
    }

    pub(crate) fn review_window_action(
        &self, slot: Arc<DialogSlot>, proposal: WindowActionProposal, binding: ReviewBinding, deadline: Instant,
        active: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<FileReview, DialogError> {
        report_review_failure(|| {
            let now = (self.clock)();
            if now >= deadline { return Ok(FileReview::Expired); }
            let review_clock = Arc::new(Mutex::new(ReviewClock::bounded(now, deadline)));
            let proposal = FileProposal::WindowAction(proposal);
            let display = DisplayText::file(&proposal, self.language)?;
            let subject = DialogSubject::File { proposal, review_id: random_review_id::<8>()? };
            let answer = self.dialog_answer(slot, subject, &binding, &review_clock, display, active);
            if !self.guard(&binding) { return Err(invalidated("window_action_binding")); }
            if !self.review_current(&review_clock) { return Ok(FileReview::Expired); }
            match answer? {
                DialogDecision::Approve => Ok(FileReview::Approved(FileApproval { binding, review_clock })),
                DialogDecision::Deny => Ok(FileReview::Denied),
                DialogDecision::Closed => Ok(FileReview::Closed),
                DialogDecision::Expired => Err(invalidated("window_action_expiry")),
            }
        })
    }

    pub(crate) fn window_action_binding_current(&self, binding: &ReviewBinding) -> bool {
        self.guard(binding)
    }

    pub(crate) fn window_action_approval_current(&self, approval: &FileApproval) -> bool {
        // The review already checked its clock; delivery has its own deadline.
        self.guard(&approval.binding)
    }

    pub(crate) fn file_approval_current(&self, approval: &FileApproval) -> bool {
        self.guard(&approval.binding) && self.review_current(&approval.review_clock)
    }

    pub(crate) fn reserve_dialog(&self) -> Result<DialogSlot, DialogError> {
        self.dialog_open.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| DialogSlot(self.dialog_open.clone())).map_err(|_| unavailable("reserve_dialog", 0))
    }

    fn dialog_answer(
        &self, slot: impl Into<Arc<DialogSlot>>, subject: DialogSubject, binding: &ReviewBinding,
        review_clock: &SharedReviewClock, display: DisplayText, active: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<DialogDecision, DialogError> {
        let slot = slot.into();
        let (deadline, hard_deadline) = {
            let timer = review_clock.lock().map_err(|_| invalidated("dialog_review_clock"))?;
            (timer.initial_deadline(), timer.hard_deadline())
        };
        let review_clock = Arc::clone(review_clock);
        let store = self.pending.clone();
        let binding = binding.clone();
        let dialog = self.dialog.clone();
        let owner_present = self.owner_present.clone();
        let clock = self.clock.clone();
        let shutdown = self.shutdown.clone();
        let language = self.language;
        let (send, receive) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new().name("sora-review-dialog-call".into()).spawn(move || {
            let last_step = Cell::new("check_owner");
            let answer = catch_unwind(AssertUnwindSafe(|| {
                let mut revoked = false;
                let mut keep_open = || {
                    revoked |= !timed_keep_open(&shutdown, &binding, owner_present.as_ref(),
                        || !matches!(&subject, DialogSubject::Command(pending) if !store.has_claim(pending)),
                        &active, Instant::now);
                    !revoked
                };
                if !keep_open() || !review_clock.lock().is_ok_and(|timer| !timer.expired(clock())) {
                    return Err(invalidated("dialog_initial_check"));
                }
                last_step.set("show_dialog");
                let answer = match &subject {
                    DialogSubject::Command(pending) => dialog.show(DialogInput {
                        command: pending.command(), pending_id: pending.pending_id(), deadline, language, display,
                        review_clock: Arc::clone(&review_clock),
                    }, &mut keep_open),
                    DialogSubject::File { proposal, review_id } => dialog.show_file(FileDialogInput {
                        proposal, review_id, deadline, language, display, review_clock: Arc::clone(&review_clock),
                    }, &mut keep_open),
                };
                last_step.set("resume_clock");
                let now = clock();
                review_clock.lock().map_err(|_| invalidated("dialog_resume_clock"))?.resume(now);
                if revoked { Err(invalidated("dialog_keep_open")) } else { answer }
            })).unwrap_or_else(|_| Err(unavailable_panic(last_step.get())));
            drop(slot);
            let _ = send.send((answer, REVIEW_DIAGNOSTIC.take()));
            // The UI has exited and the answer is already handed off. A full
            // stderr pipe cannot hold the slot or delay the result handoff.
            if let Some(summary) = dialog::take_presence_summary() {
                write_diagnostic(summary);
            }
        });
        if let Err(error) = spawned {
            return Err(unavailable_os("dialog_thread_spawn", error));
        }
        #[cfg(test)]
        let grace = self.child_grace;
        #[cfg(not(test))]
        let grace = CHILD_GRACE;
        // A stalled UI receives no authority. Retire the claim in the caller;
        // its detached thread keeps the dialog slot until it actually exits.
        let bound = hard_deadline + grace;
        match receive.recv_timeout(bound.saturating_duration_since((self.clock)())) {
            Ok((answer, diagnostic)) => {
                REVIEW_DIAGNOSTIC.set(diagnostic);
                answer
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(unavailable("dialog_thread_timeout", 0)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(unavailable("dialog_thread_disconnected", 0)),
        }
    }

    pub(crate) fn set_command_receipts(&mut self, ingress: crate::command_receipts::live::Ingress) {
        self.command_receipts = Some(ingress);
    }

    fn retire_with_receipt(
        &self, pending: &PendingReview, outcome: ReviewOutcome, receipt: crate::command_receipts::Outcome,
    ) -> ReviewOutcome {
        if self.pending.reject_claim(pending).is_err() { return ReviewOutcome::unconfirmed(); }
        if let Some(ingress) = &self.command_receipts {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ingress.submit(pending.command().request_id(), receipt)
            }));
        }
        outcome
    }

    fn retire(&self, pending: &PendingReview, outcome: ReviewOutcome) -> ReviewOutcome {
        if self.pending.reject_claim(pending).is_ok() { outcome } else { ReviewOutcome::unconfirmed() }
    }
}

pub(crate) fn random_review_id<const N: usize>() -> Result<String, DialogError> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut bytes = [0u8; N];
    // SAFETY: the system RNG writes exactly the length of this live buffer.
    let status = unsafe {
        BCryptGenRandom(std::ptr::null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status != 0 { return Err(unavailable("review_id_rng", 0)); }
    Ok(crate::read_files::hex_digest(&bytes))
}

fn timed_keep_open(
    shutdown: &ReviewShutdown, binding: &ReviewBinding, owner_present: &dyn Fn() -> bool,
    claimed: impl FnOnce() -> bool, active: impl FnOnce() -> bool, now: impl Fn() -> Instant,
) -> bool {
    PRESENCE_CHECKS.set(PresenceChecks::default());
    let measured_owner = || {
        let began = now();
        let present = owner_present();
        PRESENCE_CHECKS.set(PresenceChecks { owner: now().saturating_duration_since(began), active: Duration::ZERO });
        present
    };
    owner_guard(shutdown, binding, &measured_owner) && claimed() && {
        let began = now();
        let result = active();
        let checks = PRESENCE_CHECKS.get();
        PRESENCE_CHECKS.set(PresenceChecks { active: now().saturating_duration_since(began), ..checks });
        result
    }
}

fn owner_guard(shutdown: &ReviewShutdown, binding: &ReviewBinding, owner_present: &dyn Fn() -> bool) -> bool {
    !shutdown.requested() && binding.still_valid() && owner_present()
        && binding.still_valid() && !shutdown.requested()
}
