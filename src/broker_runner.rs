//! Local protected Broker runner. Admission requires a generation-bound review.

mod console;
mod journal;
mod native;
mod supervisor;
#[cfg(test)]
pub(crate) mod tests;

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    os::windows::io::AsRawHandle,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FILE_SHARE_READ, FileIdInfo, GetFileInformationByHandleEx,
};

use crate::{
    activity::{ActivityStore, InvalidMetadata, Record},
    broker_policy::BrokerPolicy,
    broker_server::ReviewBinding,
    broker_wire::{effect_plan::INTERACTIVE_ARGV, lower_hex_id},
    launch_ledger::{FinishStatus, LaunchLedger, LedgerError, ReserveOutcome},
    python_casefold,
    output_archive::PreviousResult,
    owner_storage::{fixed_volume_name, open_plain_leaf, pin_executable_directory_chain},
    read_files::{CommandRoots, DosPath, Walk},
    session_journal::{SessionJournal, SessionRow},
    task_presets::valid_command_shape,
};

pub use console::{ConsoleError, list_unknown, resolve_unknown};
pub use supervisor::{JobPage, JobSnapshot, JobStatus, TerminalEvidence};
use supervisor::{Job, supervise};
use journal::Journal;
pub(crate) use journal::JournalDrain;
pub(crate) use supervisor::{InputOutcome, JobOutput, JobView};

const CAPACITY: usize = 64;
const CONCURRENCY: usize = 4;
const REPLAY_LIMIT: usize = 65_536;
const RETENTION: Duration = Duration::from_secs(300);
const CLOSE_BOUND: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(5);
// The runner is the only Broker process spawner. Hold this across every
// preparation, creation and seal/discard, including across JobManagers.
static SPAWN_INHERITANCE: Mutex<()> = Mutex::new(());

/// Test code that starts a process with std (which inherits every inheritable
/// handle) holds this so it cannot overlap the runner's inheritance window.
#[cfg(test)]
pub(crate) fn spawn_inheritance_guard_for_test() -> std::sync::MutexGuard<'static, ()> {
    SPAWN_INHERITANCE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, PartialEq)]
pub struct LaunchCommand {
    executable: String,
    argv: Vec<String>,
    cwd: String,
    timeout: f64,
    output_limit: u32,
    request_id: String,
    interactive: bool,
}

impl LaunchCommand {
    pub fn new(
        executable: String, argv: Vec<String>, cwd: String, timeout: f64, output_limit: u32,
        request_id: String,
    ) -> Result<Self, RunnerError> {
        if !lower_hex_id(&request_id, 32) {
            return Err(RunnerError::InvalidRequestId);
        }
        if !valid_command_shape(&executable, &cwd, &argv, timeout, output_limit) {
            return Err(RunnerError::InvalidCommand);
        }
        Ok(Self { executable, argv, cwd, timeout, output_limit, request_id, interactive: false })
    }

    pub fn executable(&self) -> &str { &self.executable }
    pub fn argv(&self) -> &[String] { &self.argv }
    pub fn cwd(&self) -> &str { &self.cwd }
    pub fn timeout(&self) -> f64 { self.timeout }
    pub fn output_limit(&self) -> u32 { self.output_limit }
    pub fn request_id(&self) -> &str { &self.request_id }
    pub(crate) fn interactive(&self) -> bool { self.interactive }

    pub(crate) fn into_interactive(mut self) -> Self {
        self.interactive = true;
        self
    }

    /// Compact UTF-8 JSON array [executable, argv, cwd]. DOS path validation
    /// rules out dot/empty components. Normalize separators to backslashes and
    /// Unicode-case-fold both paths. Keep every argv string exactly as supplied.
    fn fingerprint(&self) -> Vec<u8> {
        let path = |value: &str| python_casefold::fold(&value.replace('/', "\\"));
        serde_json::to_vec(&(path(&self.executable), &self.argv, path(&self.cwd)))
            .expect("JSON encoding of strings")
    }

    fn label(&self) -> &str {
        self.executable.rsplit(['\\', '/']).next().unwrap_or_default()
    }
}

struct PathPin {
    path: String,
    resolved: String,
    identity: (u64, [u8; 16]),
    _handles: Vec<File>,
}

impl PathPin {
    fn open_python(path: &str) -> Option<Self> {
        let parsed = DosPath::parse(path).ok()?;
        let anchor = Walk::new(&parsed).ok()?;
        let (leaf, components) = parsed.parts.split_last()?;
        if !leaf.eq_ignore_ascii_case("python.exe") {
            return None;
        }
        let mut parents = pin_executable_directory_chain(&anchor, components).ok()?;
        let parent = parents.last()?;
        let executable = open_plain_leaf(parent, &fixed_volume_name(parent)?, leaf, FILE_SHARE_READ).ok()??;
        parents.push(executable);
        Self::from_handles(path, parents)
    }

    fn open_cwd(path: &str, roots: &CommandRoots) -> Option<Self> {
        let pin = Self::from_handles(path, roots.open_cwd(path).ok()?)?;
        (pin.identity.1 != [0; 16]).then_some(pin)
    }

    fn from_handles(path: &str, handles: Vec<File>) -> Option<Self> {
        let object = handles.last()?;
        let resolved = fixed_volume_name(object)?;
        let mut id = FILE_ID_INFO::default();
        // SAFETY: the file remains open and the output buffer matches FileIdInfo.
        let read = unsafe {
            GetFileInformationByHandleEx(object.as_raw_handle(),
                FileIdInfo, (&mut id as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32)
        };
        (read != 0).then(|| Self {
            path: path.to_owned(), resolved, identity: (id.VolumeSerialNumber, id.FileId.Identifier),
            _handles: handles,
        })
    }
}

pub(crate) struct InteractivePython(PathPin);

impl InteractivePython {
    pub(crate) fn pin(path: &Path) -> Option<Arc<Self>> {
        let path = path.to_str()?;
        if path.contains('/') {
            return None;
        }
        PathPin::open_python(path).map(|pin| Arc::new(Self(pin)))
    }

    fn current(&self) -> bool {
        PathPin::open_python(&self.0.path).is_some_and(|now| now.identity == self.0.identity)
    }
}

pub(crate) struct InteractiveLaunch {
    python: Arc<InteractivePython>,
    policy: Arc<BrokerPolicy>,
    cwd: PathPin,
    pub(crate) expires_at: Instant,
}

impl InteractiveLaunch {
    pub(crate) fn check(
        command: &LaunchCommand, background: bool, python: Arc<InteractivePython>,
        policy: Arc<BrokerPolicy>, expires_at: Instant,
    ) -> Option<Self> {
        if !background || !command.interactive() || command.executable() != python.0.path
            || command.argv() != INTERACTIVE_ARGV || !(0.01..=120.0).contains(&command.timeout())
            || !python.current()
        {
            return None;
        }
        let cwd = PathPin::open_cwd(command.cwd(), policy.roots())?;
        Some(Self { python, policy, cwd, expires_at })
    }

    pub(crate) fn current(&self) -> bool {
        Instant::now() < self.expires_at && self.python.current()
            && PathPin::open_cwd(&self.cwd.path, self.policy.roots())
                .is_some_and(|now| now.identity == self.cwd.identity)
            && Instant::now() < self.expires_at
    }

    fn spawn_paths(&self) -> (&str, &str) { (&self.python.0.path, &self.cwd.resolved) }
}

pub struct ApprovedLaunch {
    command: LaunchCommand,
    review: ReviewBinding,
    interactive: Option<(InteractiveLaunch, Box<dyn Fn() -> bool + Send + Sync>)>,
}

impl ApprovedLaunch {
    /// Only the Owner review (B5) may construct this in production.
    pub(crate) fn new(command: LaunchCommand, review: ReviewBinding) -> Self {
        Self { command, review, interactive: None }
    }

    pub(crate) fn interactive(
        command: LaunchCommand, review: ReviewBinding, launch: InteractiveLaunch,
        owner_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self { command, review, interactive: Some((launch, Box::new(owner_current))) }
    }
}

/// Opaque random correlation, independent of the client-supplied request ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId([u8; 24]);

impl SessionId {
    pub fn parse_wire(id: &str) -> Option<Self> {
        if !lower_hex_id(id, 48) {
            return None;
        }
        let digit = |b: u8| if b.is_ascii_digit() { b - b'0' } else { b - b'a' + 10 };
        let mut bytes = [0; 24];
        for (out, pair) in bytes.iter_mut().zip(id.as_bytes().chunks_exact(2)) {
            *out = (digit(pair[0]) << 4) | digit(pair[1]);
        }
        Some(Self(bytes))
    }

    pub fn wire(self) -> String {
        use std::fmt::Write;
        let mut id = String::with_capacity(48);
        for byte in self.0 {
            write!(id, "{byte:02x}").expect("writing a String");
        }
        id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchPhase {
    PreSpawn,
    Spawning,
    SpawnedSuspended,
    Resuming,
    Resumed,
    Supervised,
}

impl LaunchPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreSpawn => "pre_spawn",
            Self::Spawning => "spawning",
            Self::SpawnedSuspended => "spawned_suspended",
            Self::Resuming => "resuming",
            Self::Resumed => "resumed",
            Self::Supervised => "supervised",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationError {
    pub operation: &'static str,
    pub win32: Option<u32>,
}

impl OperationError {
    fn new(operation: &'static str) -> Self {
        Self { operation, win32: None }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartOutcome {
    Running { session: SessionId, reused_session: bool },
    Refused { status: &'static str, error: &'static str },
    LaunchNotStarted {
        phase: LaunchPhase,
        error: OperationError,
        ledger_error: Option<LedgerError>,
    },
    LaunchOutcomeUnknown {
        phase: LaunchPhase,
        error: OperationError,
        cleanup_error: Option<OperationError>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum RequestStatus {
    Retained(JobSnapshot),
    OutcomeUnknown { launch_phase: Option<LaunchPhase> },
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunnerError {
    InvalidRequestId,
    InvalidCommand,
    InvalidOffset,
    InvalidWait,
    UnknownSession,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CloseError {
    Deadline(SessionId),
    SupervisorPanicked(SessionId),
    Unconfirmed(SessionId, OperationError),
    Ledger(SessionId, LedgerError),
    StartupCleanup(OperationError),
}

// Mutex acquisition and release order: shared state of a job is never held
// during ledger I/O. The manager serializes admissions through &mut self.
struct Durability {
    ledger: LaunchLedger,
    unknown_commands: HashSet<[u8; 32]>,
    failed: bool,
}

struct Entry {
    command: LaunchCommand,
    job: Arc<Job>,
    worker: Option<JoinHandle<()>>,
    admission_order: usize,
}

pub struct JobManager {
    spawner: Box<dyn Spawner>,
    activity: Arc<ActivityStore>,
    durability: Arc<Mutex<Durability>>,
    journal: Option<Arc<Journal>>,
    jobs: HashMap<SessionId, Entry>,
    requests: HashMap<String, SessionId>,
    retired: HashSet<String>,
    uncertain: HashMap<String, LaunchPhase>,
    closed: bool,
    startup_cleanup_error: Option<OperationError>,
    command_receipts: Option<crate::command_receipts::live::Ingress>,
    #[cfg(test)]
    receipt_fixture: Option<crate::command_receipts::synthetic::Capture>,
}

impl JobManager {
    pub fn new(ledger: LaunchLedger) -> Self {
        Self::with_spawner(ledger, Box::new(native::WindowsSpawner::default()))
    }

    pub(crate) fn activity(&self) -> Arc<ActivityStore> { Arc::clone(&self.activity) }

    pub(crate) fn with_journal(mut self, journal: SessionJournal) -> std::io::Result<(Self, JournalDrain)> {
        let (journal, drain) = Journal::new(journal)?;
        self.journal = Some(journal);
        Ok((self, drain))
    }

    pub(crate) fn previous_sessions(&self) -> &[SessionRow] {
        self.journal.as_deref().map_or(&[], Journal::previous)
    }

    /// None when the Owner has not opted in to the output archive.
    pub(crate) fn previous_outputs(&self) -> Option<&[PreviousResult]> {
        self.journal.as_deref().and_then(Journal::previous_outputs)
    }

    fn with_spawner(ledger: LaunchLedger, spawner: Box<dyn Spawner>) -> Self {
        Self {
            spawner,
            activity: Arc::default(),
            durability: Arc::new(Mutex::new(Durability {
                ledger, unknown_commands: HashSet::new(), failed: false,
            })),
            journal: None,
            jobs: HashMap::new(),
            requests: HashMap::new(),
            retired: HashSet::new(),
            uncertain: HashMap::new(),
            closed: false,
            startup_cleanup_error: None,
            command_receipts: None,
            #[cfg(test)]
            receipt_fixture: None,
        }
    }

    pub(crate) fn set_command_receipts(&mut self, ingress: crate::command_receipts::live::Ingress) {
        self.command_receipts = Some(ingress);
    }

    #[cfg(test)]
    pub(crate) fn attach_receipt_fixture(&mut self, capture:crate::command_receipts::synthetic::Capture) {
        self.receipt_fixture=Some(capture);
    }

    #[cfg(test)]
    pub(crate) fn start_synthetic(&mut self,approved:ApprovedLaunch,origin:crate::command_receipts::synthetic::Origin) -> StartOutcome {
        if matches!(origin, crate::command_receipts::synthetic::Origin::Unverified) {
            self.start(approved)
        } else { self.start_inner(approved,origin) }
    }

    pub fn start(&mut self, approved: ApprovedLaunch) -> StartOutcome {
        self.start_inner(approved, #[cfg(test)] crate::command_receipts::synthetic::Origin::Unverified)
    }

    fn start_inner(&mut self,approved:ApprovedLaunch,
        #[cfg(test)] origin:crate::command_receipts::synthetic::Origin,
    ) -> StartOutcome {
        use LaunchPhase::*;
        let ApprovedLaunch { command, review, interactive } = approved;
        let review_current = || review.still_valid() && interactive.as_ref().is_none_or(|(launch, owner)| {
            launch.current() && owner()
        });
        if command.interactive() != interactive.is_some() || !review_current() {
            return review_retired();
        }
        self.prune();
        let id = &command.request_id;
        if self.closed {
            return refused("ERROR", "JobManagerClosed");
        }
        if self.retired.contains(id) {
            return refused("DENY_DUPLICATE_EXPIRED", "RequestIdRetired");
        }
        if self.uncertain.contains_key(id) {
            return refused("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown");
        }
        if let Some(&session) = self.requests.get(id) {
            let entry = &self.jobs[&session];
            if entry.job.snapshot().status == JobStatus::OutcomeUnknown {
                return refused("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown");
            }
            if entry.command != command {
                return refused("DENY_DUPLICATE_CONFLICT", "RequestIdConflict");
            }
            return StartOutcome::Running { session, reused_session: true };
        }

        let fingerprint = command.fingerprint();
        let digest: [u8; 32] = Sha256::digest(&fingerprint).into();
        {
            let mut durable = durability(&self.durability);
            if durable.failed {
                return guard_full();
            }
            if durable.unknown_commands.contains(&digest) {
                return refused("DENY_DUPLICATE_UNKNOWN", "PossibleDuplicateLaunchOutcomeUnknown");
            }
            if self.retired.len() + self.uncertain.len() + self.jobs.len() >= REPLAY_LIMIT
                || durable.unknown_commands.len() >= REPLAY_LIMIT
            {
                return guard_full();
            }
            if self.jobs.len() >= CAPACITY {
                return refused("BUSY", "SessionCapacity");
            }
            if self.jobs.values().filter(|entry| {
                entry.worker.as_ref().is_some_and(|worker| !worker.is_finished())
            }).count() >= CONCURRENCY {
                return refused("BUSY", "ConcurrencyLimit");
            }
            match durable.ledger.reserve(id, &fingerprint, command.label()) {
                Ok(ReserveOutcome::New) => {}
                Ok(ReserveOutcome::Conflict) => {
                    return refused("DENY_DUPLICATE_CONFLICT", "RequestIdConflict");
                }
                // A same-instance reservation without a retained session is
                // already spent, even if its previous attempt never ran.
                Ok(ReserveOutcome::SameRun) => {
                    return refused("DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInThisRun");
                }
                Ok(ReserveOutcome::Used) => {
                    return refused("DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInEarlierRun");
                }
                Ok(ReserveOutcome::Blocked) => {
                    return refused("DENY_DUPLICATE_UNKNOWN", "PossibleDuplicateLaunchOutcomeUnknown");
                }
                Err(_) => {
                    durable.failed = true;
                    return guard_full();
                }
            }
        }
        drop(fingerprint);
        #[cfg(not(test))]
        let session = native::new_session_id();
        #[cfg(test)]
        let session = self.spawner.new_session_id();
        let session = match session {
            Ok(session) if !self.jobs.contains_key(&session) => session,
            Ok(_) => {
                let error = OperationError::new("SessionIdCollision");
                return self.failed_start(id, digest, PreSpawn, error, Ok(()));
            }
            Err(error) => return self.failed_start(id, digest, PreSpawn, error, Ok(())),
        };
        let Ok(inheritance) = SPAWN_INHERITANCE.lock() else {
            return self.failed_start(id, digest, PreSpawn, OperationError::new("SpawnLock"), Ok(()));
        };
        let prepared = match &interactive {
            Some((launch, _)) => self.spawner.prepare_interactive(&command, launch),
            None => self.spawner.prepare(&command),
        };
        let mut child = match prepared {
            Ok(child) => child,
            Err(error) => return self.failed_start(id, digest, PreSpawn, error, Ok(())),
        };
        if !review_current() {
            return self.retired_during_start(id, digest, PreSpawn, child.discard());
        }
        if let Err(error) = child.create_suspended() {
            return self.failed_start(id, digest, Spawning, error, child.discard());
        }
        if let Err(error) = child.seal_parent_handles() {
            return self.failed_start(id, digest, SpawnedSuspended, error, child.discard());
        }
        drop(inheritance);
        if interactive.is_some() {
            if let Err(error) = child.check_image() {
                return self.failed_start(id, digest, SpawnedSuspended, error, child.discard());
            }
        }
        let job = Arc::new(Job::new(session, id.clone(), command.output_limit as usize, child.pid(),
            interactive.as_ref().map(|_| review.clone())));
        if let Some(journal) = self.journal.as_ref().filter(|journal| journal.archives() && !job.interactive()) {
            // Weak: the journal keeps its jobs, so a strong link would cycle.
            let journal = Arc::downgrade(journal);
            job.notify_output(Box::new(move || if let Some(journal) = journal.upgrade() { journal.notify() }));
        }
        let checkpoint = match self.journal.as_ref().map(|journal| journal.first(&job)).transpose() {
            Ok(checkpoint) => checkpoint,
            Err(error) => return self.failed_start(id, digest, SpawnedSuspended, error, child.discard()),
        };
        // Assignment shares the Python resuming phase. On success recheck
        // the binding again while the primary thread is still suspended.
        if let Err(error) = child.assign() {
            return self.failed_start(id, digest, Resuming, error, child.discard());
        }
        if !review_current() {
            return self.retired_during_start(id, digest, SpawnedSuspended, child.discard());
        }
        let deadline = Instant::now() + Duration::from_secs_f64(command.timeout);
        if job.interactive() {
            job.set_input_deadline(deadline);
        }
        if let Err(error) = child.resume() {
            return self.failed_start(id, digest, Resuming, error, child.discard());
        }
        // The activity store never acquires a manager, job, or journal lock.
        self.activity.publish(Record::job(id, session.wire(), "RUNNING"));
        let (send, receive) = mpsc::channel();
        let command_receipts = self.command_receipts.as_ref().filter(|_| !command.interactive()).cloned();
        #[cfg(test)]
        let capture = self.receipt_fixture.as_ref().filter(|_| !command.interactive());
        let run = {
            let (job, durable) = (Arc::clone(&job), Arc::clone(&self.durability));
            let journal = self.journal.clone();
            let activity = self.activity();
            let request_id = id.clone();
            Box::new(move || {
                #[cfg(test)]
                let Ok((child, receipt_fixture)): Result<(_, Option<crate::command_receipts::synthetic::Capture>), _> = receive.recv() else { return; };
                #[cfg(not(test))]
                let Ok(child) = receive.recv() else { return; };
                {
                    supervise(child, &job, &durable, deadline, digest);
                    if let Some(ingress) = command_receipts {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if let Some(outcome) = job.receipt_outcome() {
                                ingress.submit(&request_id, outcome);
                            }
                        }));
                    }
                    #[cfg(test)]
                    if let (Some(capture),Some(outcome))=(receipt_fixture,job.receipt_outcome()) {
                        // The synthetic observer cannot derail the original result.
                        let _=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                            capture.terminal(&request_id,outcome)));
                    }
                    match job.activity_status() {
                        Ok(status) => activity.publish(Record::job(&request_id, session.wire(), status.as_str())),
                        Err(_) => activity.invalidate(),
                    }
                    if let Some(journal) = journal {
                        journal.notify();
                    }
                }
            })
        };
        let worker = match self.spawner.start_supervisor(run) {
            Ok(worker) => worker,
            Err(error) => return self.failed_start(id, digest, Resumed, error, child.discard()),
        };
        #[cfg(test)]
        if let Err(error) = self.spawner.after_supervisor_started() {
            drop(send);
            // The thread can only exit its receive; it never got the child.
            let _ = worker.join();
            return self.failed_start(id, digest, Supervised, error, child.discard());
        }
        #[cfg(test)]
        let sent = (if let Some(capture) = capture {
            capture.handoff(origin, |receipt| send.send((child, receipt)))
        } else { send.send((child, None)) }).map_err(|mpsc::SendError((child, _))| child);
        #[cfg(not(test))]
        let sent = send.send(child).map_err(|error| error.0);
        if let Err(mut child) = sent {
            let _ = worker.join();
            let error = OperationError::new("SupervisorHandoff");
            return self.failed_start(id, digest, Supervised, error, child.discard());
        }
        let admission_order = self.retired.len() + self.jobs.len();
        self.requests.insert(id.clone(), session);
        self.jobs.insert(session, Entry { command, job, worker: Some(worker), admission_order });
        if let Some(checkpoint) = checkpoint {
            checkpoint.started();
        }
        StartOutcome::Running { session, reused_session: false }
    }

    fn failed_start(
        &mut self, id: &str, digest: [u8; 32], phase: LaunchPhase, error: OperationError,
        cleanup: Result<(), OperationError>,
    ) -> StartOutcome {
        let mut durable = durability(&self.durability);
        if cleanup.is_ok() && matches!(phase, LaunchPhase::PreSpawn | LaunchPhase::SpawnedSuspended) {
            let ledger_error = durable.ledger.finish(id, FinishStatus::NotStarted).err();
            durable.failed |= ledger_error.is_some();
            return StartOutcome::LaunchNotStarted { phase, error, ledger_error };
        }
        let cleanup_error = cleanup.err();
        if let Some(fault) = cleanup_error {
            durable.failed = true;
            self.startup_cleanup_error.get_or_insert(fault);
        }
        self.uncertain.insert(id.to_owned(), phase);
        durable.unknown_commands.insert(digest);
        StartOutcome::LaunchOutcomeUnknown { phase, error, cleanup_error }
    }

    fn retired_during_start(
        &mut self, id: &str, digest: [u8; 32], phase: LaunchPhase,
        cleanup: Result<(), OperationError>,
    ) -> StartOutcome {
        let outcome = self.failed_start(id, digest, phase, OperationError::new("ReviewRetired"), cleanup);
        match outcome {
            StartOutcome::LaunchNotStarted { ledger_error: None, .. } => review_retired(),
            other => other,
        }
    }

    pub fn stop(&self, session: SessionId) -> Result<JobSnapshot, RunnerError> {
        Ok(self.job(session)?.stop())
    }

    pub fn read(&self, session: SessionId, offset: usize) -> Result<JobPage, RunnerError> {
        self.job(session)?.page(offset)
    }

    pub fn wait_for(&self, session: SessionId, seconds: f64) -> Result<JobPage, RunnerError> {
        if !(0.0..=90.0).contains(&seconds) {
            return Err(RunnerError::InvalidWait);
        }
        let job = self.job(session)?;
        job.wait(Duration::from_secs_f64(seconds));
        job.page(0)
    }

    pub fn status(&self, request_id: &str) -> Result<RequestStatus, RunnerError> {
        if !lower_hex_id(request_id, 32) {
            return Err(RunnerError::InvalidRequestId);
        }
        if let Some(session) = self.requests.get(request_id) {
            return Ok(RequestStatus::Retained(self.jobs[session].job.snapshot()));
        }
        let phase = self.uncertain.get(request_id).copied();
        if phase.is_some() || self.retired.contains(request_id) {
            return Ok(RequestStatus::OutcomeUnknown { launch_phase: phase });
        }
        Ok(RequestStatus::Unknown)
    }

    /// Copy only retained IDs and states, without polling or applying logical expiry.
    pub(crate) fn activity_snapshot(&self, identities: &HashSet<String>) -> Result<Vec<Record>, InvalidMetadata> {
        if self.jobs.len() > 256 || self.requests.len() > REPLAY_LIMIT
            || self.retired.len() > REPLAY_LIMIT || self.uncertain.len() > REPLAY_LIMIT
        {
            return Err(InvalidMetadata);
        }
        let retired = self.retired.iter().chain(self.uncertain.keys().filter(|id| !self.retired.contains(*id)));
        if retired.clone().count() > REPLAY_LIMIT { return Err(InvalidMetadata); }
        let mut rows = Vec::new();
        let mut live: Vec<_> = self.jobs.iter().collect();
        live.sort_unstable_by_key(|(_, entry)| entry.admission_order);
        for (session, entry) in live {
            let request = entry.command.request_id();
            let session = session.wire();
            if identities.contains(request) || identities.contains(&session) {
                rows.push(Record::job(request, session, entry.job.activity_status()?.as_str()));
            }
        }
        for request in retired.filter(|id| identities.contains(*id)) {
            rows.push(Record::retired(request, None));
        }
        for (request, session) in &self.requests {
            if !self.jobs.contains_key(session) && !self.retired.contains(request) && !self.uncertain.contains_key(request) {
                let session = session.wire();
                if identities.contains(request) || identities.contains(&session) {
                    rows.push(Record::retired(request, Some(session)));
                }
            }
        }
        Ok(rows)
    }

    /// Read-only guard before offering a review. Admission still rechecks and
    /// reserves under the durability lock once the Owner has approved.
    pub(crate) fn blocked_before_review(&self, command: &LaunchCommand) -> Result<bool, ()> {
        let command = command.fingerprint();
        let durable = self.durability.lock().map_err(|_| ())?;
        if durable.failed {
            return Err(());
        }
        let digest: [u8; 32] = Sha256::digest(&command).into();
        if durable.unknown_commands.contains(&digest) {
            return Ok(true);
        }
        durable.ledger.blocked(&command).map_err(|_| ())
    }

    pub(crate) fn view(&self, session: SessionId) -> Result<JobView, RunnerError> {
        self.jobs.get(&session).filter(|entry| !entry.expired())
            .map(|entry| JobView(Arc::clone(&entry.job))).ok_or(RunnerError::UnknownSession)
    }

    pub(crate) fn list(&self) -> Vec<(JobSnapshot, u32)> {
        let mut jobs: Vec<_> = self.jobs.values().filter(|entry| !entry.expired()).collect();
        jobs.sort_unstable_by_key(|entry| entry.admission_order);
        jobs.into_iter().map(|entry| (entry.job.snapshot(), entry.job.pid)).collect()
    }

    /// Cancel all owned jobs and join within one shared deadline.
    pub fn close(&mut self) -> Result<(), Vec<CloseError>> {
        self.closed = true;
        let deadline = Instant::now() + CLOSE_BOUND;
        for entry in self.jobs.values() {
            entry.job.stop();
        }
        let mut errors = Vec::new();
        if let Some(error) = self.startup_cleanup_error {
            errors.push(CloseError::StartupCleanup(error));
        }
        for (&session, entry) in &mut self.jobs {
            if let Some(worker) = &entry.worker {
                while !worker.is_finished() && Instant::now() < deadline {
                    thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
                }
                if !worker.is_finished() {
                    errors.push(CloseError::Deadline(session));
                    continue;
                }
                if entry.worker.take().expect("finished worker").join().is_err() {
                    errors.push(CloseError::SupervisorPanicked(session));
                }
            }
            let snapshot = entry.job.snapshot();
            if !snapshot.status.is_confirmed_completion() {
                let fault = snapshot.cleanup_error.or(snapshot.error)
                    .unwrap_or(OperationError::new("TerminalEvidenceUnavailable"));
                errors.push(CloseError::Unconfirmed(session, fault));
            }
            if let Some(error) = snapshot.ledger_error {
                errors.push(CloseError::Ledger(session, error));
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }

    fn job(&self, session: SessionId) -> Result<&Job, RunnerError> {
        self.jobs.get(&session).map(|entry| entry.job.as_ref()).ok_or(RunnerError::UnknownSession)
    }

    fn prune(&mut self) {
        self.jobs.retain(|_, entry| {
            if entry.expired() {
                self.requests.remove(&entry.command.request_id);
                self.retired.insert(entry.command.request_id.clone());
                return false;
            }
            true
        });
    }
}

impl Entry {
    fn expired(&self) -> bool {
        self.worker.as_ref().is_none_or(|worker| worker.is_finished()) && self.job.can_prune()
    }
}

impl Drop for JobManager {
    fn drop(&mut self) {
        // The caller uses close() to observe shutdown errors.
        for entry in self.jobs.values() {
            entry.job.stop();
        }
    }
}

fn durability(state: &Mutex<Durability>) -> MutexGuard<'_, Durability> {
    state.lock().unwrap_or_else(|poisoned| {
        let mut state = poisoned.into_inner();
        state.failed = true;
        state
    })
}

fn refused(status: &'static str, error: &'static str) -> StartOutcome {
    StartOutcome::Refused { status, error }
}

fn guard_full() -> StartOutcome {
    refused("DENY_REPLAY_GUARD_FULL", "ProtectedBrokerLedgerRequired")
}

fn review_retired() -> StartOutcome {
    refused("DENY_REVIEW_RETIRED", "ReviewRetired")
}

#[derive(Clone, Copy)]
enum Stream { Stdout, Stderr }

enum PipeRead { Pending, Eof, Data(usize) }

trait Child: Send {
    fn pid(&self) -> u32;
    fn create_suspended(&mut self) -> Result<(), OperationError>;
    fn seal_parent_handles(&mut self) -> Result<(), OperationError>;
    fn check_image(&mut self) -> Result<(), OperationError>;
    fn assign(&mut self) -> Result<(), OperationError>;
    fn resume(&mut self) -> Result<(), OperationError>;
    fn exit_code(&mut self) -> Result<Option<u32>, OperationError>;
    fn active_processes(&mut self) -> Result<u32, OperationError>;
    fn terminate(&mut self) -> Result<(), OperationError>;
    fn read(&mut self, stream: Stream, buffer: &mut [u8]) -> Result<PipeRead, OperationError>;
    fn write_input(&mut self, _line: &[u8], _deadline: Instant) -> InputOutcome {
        InputOutcome::NotStarted
    }
    fn close_handles(&mut self) -> Result<(), OperationError>;
    fn discard(&mut self) -> Result<(), OperationError>;
}

trait Spawner: Send + Sync {
    fn prepare(&self, command: &LaunchCommand) -> Result<Box<dyn Child>, OperationError>;

    fn prepare_interactive(
        &self, command: &LaunchCommand, _launch: &InteractiveLaunch,
    ) -> Result<Box<dyn Child>, OperationError> {
        self.prepare(command)
    }

    #[cfg(test)]
    fn new_session_id(&self) -> Result<SessionId, OperationError> {
        native::new_session_id()
    }

    fn start_supervisor(
        &self, run: Box<dyn FnOnce() + Send>,
    ) -> Result<JoinHandle<()>, OperationError> {
        thread::Builder::new().name("sora-job".into()).spawn(run)
            .map_err(|error| OperationError {
                operation: "StartSupervisor", win32: error.raw_os_error().map(|code| code as u32),
            })
    }

    #[cfg(test)]
    fn after_supervisor_started(&self) -> Result<(), OperationError> {
        Ok(())
    }
}
