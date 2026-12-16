use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::*;
use crate::{
    broker_server::SessionWatch,
    launch_ledger::LEDGER_NAME,
    session_journal::JournalError,
};

#[path = "native_tests.rs"]
pub(crate) mod native_tests;

pub(crate) fn fixture() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    let metadata = fs::symlink_metadata(&target).expect("synthetic target directory");
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    assert!(metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
    loop {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = target.join(format!("broker-runner-{}-{seq}", std::process::id()));
        match fs::create_dir(&folder) {
            Ok(()) => return folder,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("runner fixture creation failed: {error}"),
        }
    }
}

fn open(path: &Path) -> LaunchLedger {
    LaunchLedger::open(path).expect("synthetic launch ledger")
}

pub(crate) fn row(path: &Path, id: &str) -> Option<String> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("synthetic SQLite reader");
    db.query_row("SELECT status FROM launches WHERE request_id=?", [id], |r| r.get(0))
        .optional().expect("synthetic SQLite status")
}

fn id(seq: u32) -> String {
    format!("{seq:032x}")
}

fn command(seq: u32, argument: &str) -> LaunchCommand {
    LaunchCommand::new(
        r"C:\Synthetic\Tool.exe".into(), vec![argument.into()], r"C:\Synthetic".into(),
        60.0, 65_536, id(seq),
    ).expect("synthetic command")
}

fn live_watch() -> SessionWatch {
    SessionWatch::ready_for_test(7)
}

fn approved(command: LaunchCommand, watch: &SessionWatch) -> ApprovedLaunch {
    ApprovedLaunch::new(command, ReviewBinding::new(watch.snapshot().unwrap()).unwrap())
}

fn running(outcome: StartOutcome) -> SessionId {
    match outcome {
        StartOutcome::Running { session, reused_session: false } => session,
        other => panic!("expected new RUNNING: {other:?}"),
    }
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !condition() {
        assert!(Instant::now() < deadline, "synthetic observation deadline");
        thread::sleep(POLL);
    }
}

fn join_completed(runner: &mut JobManager, session: SessionId) {
    let page = runner.wait_for(session, 15.0).expect("retained fake job");
    assert_eq!(page.job.status, JobStatus::Completed, "synthetic capacity job: {:?}", page.job);
    assert!(page.job.ledger_error.is_none(), "synthetic capacity ledger: {:?}", page.job);
    runner.jobs.get_mut(&session).unwrap().worker.take().unwrap().join().unwrap();
}

fn wait_finished(manager: &JobManager, session: SessionId) -> JobSnapshot {
    let page = manager.wait_for(session, 3.0).expect("retained job");
    assert!(
        !matches!(page.job.status, JobStatus::Running | JobStatus::Cancelling),
        "synthetic supervisor deadline: {:?}", page.job,
    );
    page.job
}

#[test]
fn activity_snapshot_preserves_retired_and_uncertain_request_ids_and_bounds() {
    use crate::activity::{Query, observe};

    let (mut runner, probe) = review_test_manager(None, None);
    let retired = id(1);
    let uncertain = id(2);
    runner.retired.insert(retired.clone());
    runner.uncertain.insert(uncertain.clone(), LaunchPhase::Resumed);
    let store = runner.activity();
    for id in [&retired, &uncertain] {
        let result = observe(&store, Query::Lookup(id), || Ok(vec![]), || Ok(vec![]),
            |ids| Ok(runner.activity_snapshot(ids)?));
        assert_eq!(result["status"], "OK");
        assert_eq!(result["count"], 1);
        assert_eq!(result["records"][0]["state"], "OUTCOME_UNKNOWN");
        assert_eq!(result["records"][0]["state_source"], "retired");
        assert_eq!(result["next_tool"], "request_status");
        assert_eq!(result["next_args"]["request_id"], id.as_str());
        assert_eq!(result["required_action"], "MANUAL_RECONCILIATION");
        assert_eq!(result["auto_retry"], false);
    }
    runner.retired.extend((2..=REPLAY_LIMIT as u32).map(id));
    assert!(runner.activity_snapshot(&HashSet::new()).is_ok());
    runner.uncertain.insert(id(REPLAY_LIMIT as u32 + 1), LaunchPhase::Resumed);
    assert!(runner.activity_snapshot(&HashSet::new()).is_err());
    assert_eq!(probe.spawn_count(), 0);
}

#[test]
fn activity_job_events_cover_resume_and_panicked_supervisor() {
    use crate::activity::{Query, observe};

    let probe = Probe::new(FakeProcess { active: 1, panic_on_close: true, ..Default::default() });
    let mut runner = JobManager::with_spawner(open(&fixture().join(LEDGER_NAME)), Box::new(Fake::new(&probe)));
    let request = id(1);
    let session = running(runner.start(approved(command(1, "job"), &live_watch())));
    let store = runner.activity();
    let activity = |runner: &JobManager| observe(&store, Query::Lookup(&request), || Ok(vec![]), || Ok(vec![]),
        |ids| Ok(runner.activity_snapshot(ids)?));
    let current = activity(&runner);
    assert_eq!(current["records"][0]["state"], "RUNNING");
    assert!(current["records"][0]["created_at"].is_string());
    assert!(current["records"][0]["finished_at"].is_null());
    assert_eq!(Probe::count(&probe.resumes), 1);
    {
        let mut process = probe.process.lock().unwrap();
        process.code = Some(0);
        process.active = 0;
    }
    assert_eq!(wait_finished(&runner, session).status, JobStatus::OutcomeUnknown);
    runner.jobs.get_mut(&session).unwrap().worker.take().unwrap().join().unwrap();
    let finished = activity(&runner);
    assert_eq!(finished["records"][0]["state"], "OUTCOME_UNKNOWN");
    assert!(finished["records"][0]["finished_at"].is_string());
    assert_eq!(finished["auto_retry"], false);
}

#[derive(Default)]
struct FakeProcess {
    code: Option<u32>,
    active: u32,
    data: [Vec<u8>; 2],
    pending_pipe: bool,
    ignore_terminate: bool,
    terminate_error: bool,
    read_error: bool,
    close_error: bool,
    panic_on_close: bool,
    input_result: Option<InputOutcome>,
    input_writes: Vec<Vec<u8>>,
}

struct Probe {
    process: Mutex<FakeProcess>,
    spawns: AtomicUsize,
    assigns: AtomicUsize,
    resumes: AtomicUsize,
    discards: AtomicUsize,
    queries: AtomicUsize,
    terminates: AtomicUsize,
}

impl Probe {
    fn new(process: FakeProcess) -> Arc<Self> {
        Arc::new(Self {
            process: Mutex::new(process),
            spawns: AtomicUsize::new(0), assigns: AtomicUsize::new(0), resumes: AtomicUsize::new(0),
            discards: AtomicUsize::new(0),
            queries: AtomicUsize::new(0), terminates: AtomicUsize::new(0),
        })
    }

    fn count(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::SeqCst)
    }
}

pub(crate) struct ReviewProbe(Arc<Probe>);

impl ReviewProbe {
    pub(crate) fn spawn_count(&self) -> usize {
        Probe::count(&self.0.spawns)
    }

    pub(crate) fn resume_count(&self) -> usize {
        Probe::count(&self.0.resumes)
    }

    pub(crate) fn input_writes(&self) -> Vec<Vec<u8>> {
        self.0.process.lock().unwrap().input_writes.clone()
    }

    pub(crate) fn terminate_count(&self) -> usize { Probe::count(&self.0.terminates) }

    pub(crate) fn finish(&self) {
        let mut process = self.0.process.lock().unwrap();
        process.code = Some(0);
        process.active = 0;
    }
}

pub(crate) fn interactive_io_test_manager(path: &Path, input_result: InputOutcome) -> (JobManager, ReviewProbe) {
    let probe = Probe::new(FakeProcess {
        active: 1, input_result: Some(input_result), data: [vec![], b">>> ".to_vec()],
        ..Default::default()
    });
    (JobManager::with_spawner(open(path), Box::new(Fake::new(&probe))), ReviewProbe(probe))
}

pub(crate) fn review_test_manager(
    fail_at: Option<LaunchPhase>, retire_on_assign: Option<SessionWatch>,
) -> (JobManager, ReviewProbe) {
    let probe = Probe::new(FakeProcess { code: Some(0), ..Default::default() });
    let mut fake = Fake::new(&probe);
    fake.fail_at = fail_at;
    fake.retire_on_assign = retire_on_assign;
    let path = fixture().join(LEDGER_NAME);
    (JobManager::with_spawner(open(&path), Box::new(fake)), ReviewProbe(probe))
}

pub(crate) fn review_finish_unknown_test_manager() -> (JobManager, ReviewProbe) {
    let probe=Probe::new(FakeProcess{code:Some(0),close_error:true,..Default::default()});
    let path=fixture().join(LEDGER_NAME);
    (JobManager::with_spawner(open(&path),Box::new(Fake::new(&probe))),ReviewProbe(probe))
}

pub(crate) fn review_io_test_manager(data: [Vec<u8>; 2]) -> (JobManager, ReviewProbe) {
    let probe = Probe::new(FakeProcess { data, active: 1, ..Default::default() });
    let fake = Fake::new(&probe);
    let path = fixture().join(LEDGER_NAME);
    (JobManager::with_spawner(open(&path), Box::new(fake)), ReviewProbe(probe))
}

#[derive(Clone)]
struct Fake {
    probe: Arc<Probe>,
    fail_at: Option<LaunchPhase>,
    fail_cleanup: bool,
    fail_image: bool,
    retire_on_assign: Option<SessionWatch>,
    session_id: Option<SessionId>,
    drop_supervisor_receiver: bool,
}

impl Fake {
    fn new(probe: &Arc<Probe>) -> Self {
        Self {
            probe: Arc::clone(probe), fail_at: None, fail_cleanup: false, retire_on_assign: None,
            fail_image: false, session_id: None, drop_supervisor_receiver: false,
        }
    }

    fn check(&self, phase: LaunchPhase) -> Result<(), OperationError> {
        if self.fail_at == Some(phase) {
            Err(OperationError::new(phase.as_str()))
        } else {
            Ok(())
        }
    }
}

/// The process-wide inheritance lock must be held from preparation through
/// sealing. Another test holding it can only hide a regression, never fake one.
fn assert_spawn_lock_held() {
    assert!(matches!(super::SPAWN_INHERITANCE.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
            "SPAWN_LOCK_NOT_HELD");
}

impl Spawner for Fake {
    fn prepare(&self, _: &LaunchCommand) -> Result<Box<dyn Child>, OperationError> {
        assert_spawn_lock_held();
        self.check(LaunchPhase::PreSpawn)?;
        Ok(Box::new(self.clone()))
    }

    fn new_session_id(&self) -> Result<SessionId, OperationError> {
        self.session_id.map_or_else(native::new_session_id, Ok)
    }

    fn start_supervisor(
        &self, run: Box<dyn FnOnce() + Send>,
    ) -> Result<JoinHandle<()>, OperationError> {
        self.check(LaunchPhase::Resumed)?;
        if self.drop_supervisor_receiver {
            // Close the receiver before start attempts to send the resumed child.
            drop(run);
            return Ok(thread::spawn(|| {}));
        }
        Ok(thread::spawn(run))
    }

    fn after_supervisor_started(&self) -> Result<(), OperationError> {
        self.check(LaunchPhase::Supervised)
    }
}

impl Child for Fake {
    fn pid(&self) -> u32 { 4242 }

    fn create_suspended(&mut self) -> Result<(), OperationError> {
        assert_spawn_lock_held();
        self.probe.spawns.fetch_add(1, Ordering::SeqCst);
        self.check(LaunchPhase::Spawning)
    }

    fn seal_parent_handles(&mut self) -> Result<(), OperationError> {
        assert_spawn_lock_held();
        self.check(LaunchPhase::SpawnedSuspended)
    }

    fn check_image(&mut self) -> Result<(), OperationError> {
        if self.fail_image { Err(OperationError::new("ImageMismatch")) } else { Ok(()) }
    }

    fn assign(&mut self) -> Result<(), OperationError> {
        self.probe.assigns.fetch_add(1, Ordering::SeqCst);
        if let Some(watch) = &self.retire_on_assign {
            watch.close_for_test();
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<(), OperationError> {
        self.check(LaunchPhase::Resuming)?;
        self.probe.resumes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn exit_code(&mut self) -> Result<Option<u32>, OperationError> {
        Ok(self.probe.process.lock().unwrap().code)
    }

    fn active_processes(&mut self) -> Result<u32, OperationError> {
        let result = self.probe.process.lock().unwrap().active;
        self.probe.queries.fetch_add(1, Ordering::SeqCst);
        Ok(result)
    }

    fn terminate(&mut self) -> Result<(), OperationError> {
        self.probe.terminates.fetch_add(1, Ordering::SeqCst);
        let mut process = self.probe.process.lock().unwrap();
        if process.terminate_error {
            return Err(OperationError::new("SyntheticTreeTerminateFailure"));
        }
        if !process.ignore_terminate {
            process.code.get_or_insert(1);
            process.active = 0;
        }
        Ok(())
    }

    fn read(&mut self, stream: Stream, buffer: &mut [u8]) -> Result<PipeRead, OperationError> {
        let mut process = self.probe.process.lock().unwrap();
        if process.read_error {
            return Err(OperationError::new("SyntheticReadFailure"));
        }
        let index = match stream { Stream::Stdout => 0, Stream::Stderr => 1 };
        let data = &mut process.data[index];
        let count = buffer.len().min(data.len());
        if count != 0 {
            buffer[..count].copy_from_slice(&data[..count]);
            data.drain(..count);
            return Ok(PipeRead::Data(count));
        }
        Ok(if process.code.is_some() && !process.pending_pipe { PipeRead::Eof } else { PipeRead::Pending })
    }

    fn write_input(&mut self, line: &[u8], _: Instant) -> InputOutcome {
        let mut process = self.probe.process.lock().unwrap();
        let Some(outcome) = process.input_result else { return InputOutcome::NotStarted };
        process.input_writes.push(line.to_vec());
        if outcome == InputOutcome::Sent {
            process.data[0].extend_from_slice(line);
        }
        outcome
    }

    fn close_handles(&mut self) -> Result<(), OperationError> {
        let (panic_on_close, close_error) = {
            let process = self.probe.process.lock().unwrap();
            (process.panic_on_close, process.close_error)
        };
        assert!(!panic_on_close, "synthetic post-monitor panic");
        if close_error {
            Err(OperationError::new("SyntheticHandleCloseFailure"))
        } else {
            Ok(())
        }
    }

    fn discard(&mut self) -> Result<(), OperationError> {
        self.probe.discards.fetch_add(1, Ordering::SeqCst);
        if self.fail_cleanup {
            Err(OperationError::new("SyntheticDiscardFailure"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn validated_command_and_canonical_identity() {
    let plain = command(1, "a");
    let normalized = LaunchCommand::new(
        "c:/SYNTHETIC/tool.EXE".into(), vec!["a".into()], "c:/synthetic".into(),
        1.0, 128, id(3),
    ).unwrap();
    assert_eq!(plain.fingerprint(), br#"["c:\\synthetic\\tool.exe",["a"],"c:\\synthetic"]"#);
    assert_eq!(plain.fingerprint(), normalized.fingerprint());
    assert_ne!(plain.fingerprint(), command(2, "A").fingerprint());
    let unicode = LaunchCommand::new(
        "C:/Straße/TOOL.EXE".into(), vec!["雪".into(), "".into()], "C:/É".into(),
        1.0, 128, id(4),
    ).unwrap();
    assert_eq!(
        unicode.fingerprint(),
        r#"["c:\\strasse\\tool.exe",["雪",""],"c:\\é"]"#.as_bytes(),
    );
    for (executable, cwd, arg, timeout, limit, request, expected) in [
        ("tool.exe", r"C:\synthetic", "a", 1.0, 128, id(2), RunnerError::InvalidCommand),
        (r"C:\tool.exe", r"C:\..\bad", "a", 1.0, 128, id(2), RunnerError::InvalidCommand),
        (r"C:\tool.exe", r"C:\synthetic", "a\0", 1.0, 128, id(2), RunnerError::InvalidCommand),
        (r"C:\tool.exe", r"C:\synthetic", "a", f64::NAN, 128, id(2), RunnerError::InvalidCommand),
        (r"C:\tool.exe", r"C:\synthetic", "a", 1.0, 127, id(2), RunnerError::InvalidCommand),
        (r"C:\tool.exe", r"C:\synthetic", "a", 1.0, 128, "A".repeat(32), RunnerError::InvalidRequestId),
    ] {
        assert_eq!(
            LaunchCommand::new(executable.into(), vec![arg.into()], cwd.into(), timeout, limit, request).err(),
            Some(expected),
        );
    }
}

#[test]
fn environment_copies_only_python_allowlist() {
    let entries = [("Path", "synthetic"), ("HOME", "fixture"), ("AUTH_TOKEN", "test"),
        ("systemRoot", "fixture"), ("SORA_RUST_B4_FIXTURE", "outside"), ("=C:", "fixture")];
    let actual = native::child_environment(entries.map(|(key, value)| (key.into(), value.into())));
    assert_eq!(actual.keys().map(String::as_str).collect::<Vec<_>>(), ["HOME", "PATH", "SYSTEMROOT"]);
    assert_eq!(actual["PATH"], "synthetic");
}

#[test]
fn review_refuses_before_reservation_and_before_resume() {
    let path = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess::default());
    let mut fake = Fake::new(&probe);
    let retired = live_watch();
    let stale = approved(command(1, "one"), &retired);
    retired.close_for_test();
    let watch = live_watch();
    fake.retire_on_assign = Some(watch.clone());
    let mut runner = JobManager::with_spawner(open(&path), Box::new(fake));
    assert_eq!(runner.start(stale), review_retired());
    assert_eq!(row(&path, &id(1)), None);
    assert_eq!(Probe::count(&probe.spawns), 0);
    assert_eq!(runner.start(approved(command(2, "two"), &watch)), review_retired());
    assert_eq!(row(&path, &id(2)).as_deref(), Some("NOT_STARTED"));
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(Probe::count(&probe.discards), 1);
}

#[test]
fn ledger_reservations_refuse_spent_ids_conflicts_and_prior_unknowns() {
    let path = fixture().join(LEDGER_NAME);
    let mut previous = open(&path);
    for (seq, arg) in [(1, "one"), (2, "two")] {
        assert_eq!(previous.reserve(&id(seq), &command(seq, arg).fingerprint(), "Tool.exe"), Ok(ReserveOutcome::New));
    }
    drop(previous);
    let mut ledger = open(&path);
    assert_eq!(ledger.reserve(&id(3), &command(3, "three").fingerprint(), "Tool.exe"), Ok(ReserveOutcome::New));
    let probe = Probe::new(FakeProcess::default());
    let mut runner = JobManager::with_spawner(ledger, Box::new(Fake::new(&probe)));
    let watch = live_watch();
    for (seq, arg, status, error) in [
        (1, "one", "DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInEarlierRun"),
        (2, "changed", "DENY_DUPLICATE_CONFLICT", "RequestIdConflict"),
        (3, "three", "DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInThisRun"),
        (4, "one", "DENY_DUPLICATE_UNKNOWN", "PossibleDuplicateLaunchOutcomeUnknown"),
    ] {
        assert_eq!(runner.start(approved(command(seq, arg), &watch)), refused(status, error));
    }
    assert_eq!(row(&path, &id(4)), None);
    assert_eq!(Probe::count(&probe.spawns), 0);
    durability(&runner.durability).ledger.close();
    assert_eq!(runner.start(approved(command(5, "other"), &watch)), guard_full());
    assert_eq!(row(&path, &id(5)), None);
}

#[test]
fn injection_at_every_spawn_phase_keeps_ledger_and_replay_guards() {
    use LaunchPhase::*;
    for phase in [PreSpawn, Spawning, SpawnedSuspended, Resuming, Resumed, Supervised] {
        let path = fixture().join(LEDGER_NAME);
        let watch = live_watch();
        let probe = Probe::new(FakeProcess::default());
        let mut fake = Fake::new(&probe);
        fake.fail_at = Some(phase);
        let mut runner = JobManager::with_spawner(open(&path), Box::new(fake));
        let error = OperationError::new(phase.as_str());
        let result = runner.start(approved(command(1, "one"), &watch));
        let not_started = matches!(phase, PreSpawn | SpawnedSuspended);
        if not_started {
            assert_eq!(result, StartOutcome::LaunchNotStarted { phase, error, ledger_error: None });
            assert_eq!(row(&path, &id(1)).as_deref(), Some("NOT_STARTED"));
            assert_eq!(runner.status(&id(1)), Ok(RequestStatus::Unknown));
            assert_eq!(
                runner.start(approved(command(1, "one"), &watch)),
                refused("DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInThisRun"),
            );
        } else {
            assert_eq!(result, StartOutcome::LaunchOutcomeUnknown { phase, error, cleanup_error: None });
            assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
            assert_eq!(runner.status(&id(1)), Ok(RequestStatus::OutcomeUnknown { launch_phase: Some(phase) }));
            assert_eq!(
                runner.start(approved(command(1, "one"), &watch)),
                refused("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown"),
            );
            assert_eq!(
                runner.start(approved(command(2, "one"), &watch)),
                refused("DENY_DUPLICATE_UNKNOWN", "PossibleDuplicateLaunchOutcomeUnknown"),
            );
            assert_eq!(row(&path, &id(2)), None);
        }
        assert_eq!(Probe::count(&probe.spawns), usize::from(phase != PreSpawn));
        assert_eq!(Probe::count(&probe.discards), usize::from(phase != PreSpawn));
    }
}

#[test]
fn batch_commands_require_explicit_interpreter_before_spawn() {
    for executable in [r"C:\Synthetic\Tool.BaT", r"C:\Synthetic\Tool.cMd"] {
        let command = LaunchCommand::new(
            executable.into(), vec!["safe".into()], r"C:\Synthetic".into(), 60.0, 65_536, id(1),
        ).expect("synthetic batch command");
        assert_preparation_refused(command, "BatchInterpreterRequired");
    }
}

#[test]
fn utf16_command_line_limit_refuses_before_spawn() {
    let executable = r"C:\Synthetic\Tool.exe";
    // Supplementary characters take two UTF-16 units each. The NUL is unit 32,768.
    let mut argv = vec!["\u{1f980}".repeat(8_183); 2];
    argv.push("abc".into());
    assert_eq!(native::command_line(executable, &argv).len(), 32_768);
    let command = LaunchCommand::new(
        executable.into(), argv, r"C:\Synthetic".into(), 60.0, 65_536, id(1),
    ).expect("synthetic command with individually bounded arguments");
    assert_preparation_refused(command, "CommandLineTooLong");
}

fn assert_preparation_refused(command: LaunchCommand, operation: &'static str) {
    struct PreparationOnly;
    impl Spawner for PreparationOnly {
        fn prepare(&self, command: &LaunchCommand) -> Result<Box<dyn Child>, OperationError> {
            // Even if native preparation succeeds, the runner cannot receive a child to spawn.
            let Err(error) = native::WindowsSpawner::default().prepare(command) else {
                panic!("expected native preparation to refuse the synthetic command");
            };
            Err(error)
        }
    }

    let path = fixture().join(LEDGER_NAME);
    let mut runner = JobManager::with_spawner(open(&path), Box::new(PreparationOnly));
    let request_id = command.request_id.clone();
    assert_eq!(
        runner.start(approved(command, &live_watch())),
        StartOutcome::LaunchNotStarted {
            phase: LaunchPhase::PreSpawn, error: OperationError::new(operation), ledger_error: None,
        },
    );
    assert_eq!(row(&path, &request_id).as_deref(), Some("NOT_STARTED"));
    assert!(runner.jobs.is_empty());
}

#[test]
fn session_id_collision_is_proven_not_started() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess { active: 1, ..Default::default() });
    let mut fake = Fake::new(&probe);
    fake.session_id = Some(SessionId([1; 24]));
    let mut runner = JobManager::with_spawner(open(&path), Box::new(fake));
    let session = running(runner.start(approved(command(1, "one"), &watch)));

    assert_eq!(
        runner.start(approved(command(2, "two"), &watch)),
        StartOutcome::LaunchNotStarted {
            phase: LaunchPhase::PreSpawn, error: OperationError::new("SessionIdCollision"), ledger_error: None,
        },
    );
    assert_eq!(row(&path, &id(2)).as_deref(), Some("NOT_STARTED"));
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    assert_eq!(
        runner.start(approved(command(1, "one"), &watch)),
        StartOutcome::Running { session, reused_session: true },
    );
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(Probe::count(&probe.discards), 0);
    {
        let mut process = probe.process.lock().unwrap();
        process.code = Some(0);
        process.active = 0;
    }
    join_completed(&mut runner, session);
    assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));
}

#[test]
fn failed_supervisor_handoff_keeps_resumed_launch_unknown() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess::default());
    let mut fake = Fake::new(&probe);
    fake.drop_supervisor_receiver = true;
    let mut runner = JobManager::with_spawner(open(&path), Box::new(fake));

    assert_eq!(
        runner.start(approved(command(1, "one"), &watch)),
        StartOutcome::LaunchOutcomeUnknown {
            phase: LaunchPhase::Supervised, error: OperationError::new("SupervisorHandoff"), cleanup_error: None,
        },
    );
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    assert_eq!(
        runner.status(&id(1)),
        Ok(RequestStatus::OutcomeUnknown { launch_phase: Some(LaunchPhase::Supervised) }),
    );
    assert_eq!(
        runner.start(approved(command(1, "one"), &watch)),
        refused("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown"),
    );
    assert_eq!(
        runner.start(approved(command(2, "one"), &watch)),
        refused("DENY_DUPLICATE_UNKNOWN", "PossibleDuplicateLaunchOutcomeUnknown"),
    );
    assert_eq!(row(&path, &id(2)), None);
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(Probe::count(&probe.resumes), 1);
    assert_eq!(Probe::count(&probe.discards), 1);
}

#[test]
fn failed_suspended_cleanup_holds_new_admissions_and_close_reports_it() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess::default());
    let mut fake = Fake::new(&probe);
    fake.fail_at = Some(LaunchPhase::SpawnedSuspended);
    fake.fail_cleanup = true;
    let mut runner = JobManager::with_spawner(open(&path), Box::new(fake));
    let fault = OperationError::new("SyntheticDiscardFailure");
    assert!(matches!(
        runner.start(approved(command(1, "one"), &watch)),
        StartOutcome::LaunchOutcomeUnknown { phase: LaunchPhase::SpawnedSuspended, cleanup_error: Some(error), .. }
            if error == fault
    ));
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    assert_eq!(runner.start(approved(command(2, "two"), &watch)), guard_full());
    assert_eq!(row(&path, &id(2)), None);
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(runner.close(), Err(vec![CloseError::StartupCleanup(fault)]));
}

#[test]
fn retained_replay_conflict_retirement_and_replay_limit() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess { code: Some(0), ..Default::default() });
    let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
    let session = running(runner.start(approved(command(1, "one"), &watch)));
    assert_eq!(
        runner.start(approved(command(1, "one"), &watch)),
        StartOutcome::Running { session, reused_session: true },
    );
    assert_eq!(
        runner.start(approved(command(1, "changed"), &watch)),
        refused("DENY_DUPLICATE_CONFLICT", "RequestIdConflict"),
    );
    runner.retired.extend((2..=REPLAY_LIMIT as u32).map(id));
    assert_eq!(
        runner.start(approved(command(2, "two"), &watch)),
        refused("DENY_DUPLICATE_EXPIRED", "RequestIdRetired"),
    );
    assert_eq!(runner.status(&id(2)), Ok(RequestStatus::OutcomeUnknown { launch_phase: None }));
    assert_eq!(runner.start(approved(command(0, "other"), &watch)), guard_full());
    assert_eq!(row(&path, &id(0)), None);
    assert_eq!(Probe::count(&probe.spawns), 1);
    runner.close().unwrap();
    assert_eq!(runner.start(approved(command(0, "other"), &watch)), refused("ERROR", "JobManagerClosed"));
}

#[test]
fn concurrency_and_retained_capacity_do_not_reserve_refused_ids() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess { active: 1, ..Default::default() });
    let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
    let mut sessions = Vec::new();
    for seq in 1..=CONCURRENCY as u32 {
        sessions.push(running(runner.start(approved(command(seq, "job"), &watch))));
    }
    assert_eq!(
        runner.start(approved(command(5, "job"), &watch)), refused("BUSY", "ConcurrencyLimit"),
    );
    assert_eq!(row(&path, &id(5)), None);
    assert_eq!(Probe::count(&probe.spawns), CONCURRENCY);
    {
        let mut process = probe.process.lock().unwrap();
        process.code = Some(0);
        process.active = 0;
    }
    for session in sessions {
        join_completed(&mut runner, session);
    }
    for seq in (CONCURRENCY as u32 + 1)..=CAPACITY as u32 {
        let session = running(runner.start(approved(command(seq, "job"), &watch)));
        join_completed(&mut runner, session);
    }
    assert_eq!(
        runner.start(approved(command(65, "job"), &watch)), refused("BUSY", "SessionCapacity"),
    );
    assert_eq!(row(&path, &id(65)), None);
    assert_eq!(Probe::count(&probe.spawns), CAPACITY);
    runner.close().unwrap();
}

#[test]
fn terminal_ledger_requires_both_observations_including_while_cancelling() {
    for (code, active) in [(None, 0), (Some(0), 1)] {
        let path = fixture().join(LEDGER_NAME);
        let probe = Probe::new(FakeProcess { code, active, ignore_terminate: true, ..Default::default() });
        let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
        let session = running(runner.start(approved(command(1, "job"), &live_watch())));
        wait_until(|| Probe::count(&probe.queries) >= 2);
        assert_eq!(runner.wait_for(session, 0.0).unwrap().job.status, JobStatus::Running);
        assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
        assert_eq!(runner.stop(session).unwrap().status, JobStatus::Cancelling);
        assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
        {
            let mut process = probe.process.lock().unwrap();
            process.code = Some(0);
            process.active = 0;
        }
        let snapshot = wait_finished(&runner, session);
        assert_eq!(snapshot.terminal, Some(TerminalEvidence { exit_code: 0, active_processes: 0 }));
        assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));
        runner.close().unwrap();
    }
}

#[test]
fn session_journal_first_write_failure_discards_before_assignment_or_resume() {
    let path = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess::default());
    let writer_probe = Arc::clone(&probe);
    let journal = SessionJournal::synthetic(br#"{"version":1,"sessions":[]}"#, Box::new(move |raw| {
        let snapshot: serde_json::Value = serde_json::from_slice(raw).unwrap();
        assert_eq!(snapshot["sessions"][0]["status"], "RUNNING");
        assert_eq!(snapshot["sessions"][0]["pid"], 4242);
        assert_eq!(Probe::count(&writer_probe.spawns), 1);
        assert_eq!(Probe::count(&writer_probe.assigns), 0);
        assert_eq!(Probe::count(&writer_probe.resumes), 0);
        Err(JournalError::InvalidSnapshot)
    })).unwrap();
    let (mut runner, _drain) = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)))
        .with_journal(journal).unwrap();
    assert_eq!(runner.start(approved(command(1, "synthetic"), &live_watch())), StartOutcome::LaunchNotStarted {
        phase: LaunchPhase::SpawnedSuspended, error: OperationError::new("SessionJournalWrite"), ledger_error: None,
    });
    assert_eq!(row(&path, &id(1)).as_deref(), Some("NOT_STARTED"));
    assert_eq!(Probe::count(&probe.assigns), 0);
    assert_eq!(Probe::count(&probe.resumes), 0);
    assert_eq!(Probe::count(&probe.discards), 1);
    assert!(runner.list().is_empty());
    runner.close().unwrap();
}

#[test]
fn session_journal_final_write_preserves_the_observed_outcome_even_on_failure() {
    for fail_final in [false, true] {
        let path = fixture().join(LEDGER_NAME);
        let probe = Probe::new(FakeProcess { code: Some(0), ..Default::default() });
        let durable = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writes = Arc::new(AtomicUsize::new(0));
        let (writer_durable, writer_writes) = (Arc::clone(&durable), Arc::clone(&writes));
        let journal = SessionJournal::synthetic(br#"{"version":1,"sessions":[]}"#, Box::new(move |raw| {
            let attempt = writer_writes.fetch_add(1, Ordering::SeqCst);
            let snapshot: serde_json::Value = serde_json::from_slice(raw).unwrap();
            assert_eq!(snapshot["sessions"][0]["status"], if attempt == 0 { "RUNNING" } else { "COMPLETED" });
            if fail_final && attempt != 0 {
                return Err(JournalError::InvalidSnapshot);
            }
            *writer_durable.lock().unwrap() = raw.to_vec();
            Ok(())
        })).unwrap();
        let (mut runner, drain) = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)))
            .with_journal(journal).unwrap();
        let session = running(runner.start(approved(command(1, "synthetic"), &live_watch())));
        join_completed(&mut runner, session);
        drop(drain);
        assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));
        assert_eq!(Probe::count(&writes), 2);
        assert_eq!(Probe::count(&probe.resumes), 1);
        assert!(runner.previous_sessions().is_empty());
        let reopened = SessionJournal::synthetic(&durable.lock().unwrap(), Box::new(|_| Ok(()))).unwrap();
        let recovered = crate::session_journal::previous_reply(&reopened.previous);
        assert_eq!(recovered["sessions"][0]["session_id"], session.wire());
        assert_eq!(recovered["sessions"][0]["status"], if fail_final { "INTERRUPTED_UNKNOWN" } else { "COMPLETED" });
        assert_eq!(recovered["sessions"][0]["exit_code"], if fail_final { serde_json::Value::Null } else { serde_json::json!(0) });
        runner.close().unwrap();
    }
}

#[test]
fn session_journal_blocked_final_write_does_not_delay_job_close() {
    let path = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess { code: Some(0), ..Default::default() });
    let (writing, writer_started) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel::<()>();
    let mut attempts = 0;
    let journal = SessionJournal::synthetic(br#"{"version":1,"sessions":[]}"#, Box::new(move |_| {
        attempts += 1;
        if attempts == 2 {
            let _ = writing.send(());
            let _ = wait_for_release.recv();
        }
        Ok(())
    })).unwrap();
    let (mut runner, drain) = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)))
        .with_journal(journal).unwrap();
    // This endpoint always drops before the guard on a test failure.
    let release_writer = release;
    let session = running(runner.start(approved(command(1, "synthetic"), &live_watch())));
    let began = writer_started.recv_timeout(Duration::from_secs(5));
    let observed = runner.wait_for(session, 0.0);
    let closed = runner.close();

    let (draining, drain_started) = mpsc::channel();
    let (drained, drain_finished) = mpsc::channel();
    let shutdown = thread::spawn(move || {
        let _ = draining.send(());
        drop(drain);
        let _ = drained.send(());
    });
    let began_draining = drain_started.recv_timeout(Duration::from_secs(5));
    let while_blocked = drain_finished.recv_timeout(Duration::from_millis(100));
    drop(release_writer);
    shutdown.join().unwrap();

    began.unwrap();
    began_draining.unwrap();
    assert_eq!(observed.unwrap().job.status, JobStatus::Completed);
    assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));
    assert_eq!(closed, Ok(()));
    assert_eq!(while_blocked, Err(mpsc::RecvTimeoutError::Timeout));
    assert_eq!(drain_finished.try_recv(), Ok(()));
}

#[test]
fn unknown_supervisor_completion_keeps_durable_unknown() {
    for process in [
        FakeProcess { code: Some(0), active: 1, ignore_terminate: true, ..Default::default() },
        FakeProcess { code: Some(0), active: 1, terminate_error: true, ..Default::default() },
        FakeProcess { code: Some(0), close_error: true, ..Default::default() },
    ] {
        let path = fixture().join(LEDGER_NAME);
        let terminate_error = process.terminate_error;
        let probe = Probe::new(process);
        let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
        let watch = live_watch();
        let session = running(runner.start(approved(command(1, "job"), &watch)));
        let snapshot = wait_finished(&runner, session);
        assert_eq!(snapshot.status, JobStatus::OutcomeUnknown);
        if terminate_error {
            assert_eq!(snapshot.error, Some(OperationError::new("SyntheticTreeTerminateFailure")));
            assert_eq!(Probe::count(&probe.terminates), 1);
        }
        assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
        assert_eq!(
            runner.start(approved(command(1, "job"), &watch)),
            refused("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown"),
        );
        assert_eq!(runner.start(approved(command(2, "other"), &watch)), guard_full());
        assert_eq!(Probe::count(&probe.spawns), 1);
        assert!(matches!(&runner.close().unwrap_err()[..], [CloseError::Unconfirmed(_, _)]));
    }
}

#[test]
fn supervisor_post_monitor_panic_keeps_unknown_and_closes_admissions() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess { code: Some(0), panic_on_close: true, ..Default::default() });
    let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
    let launch = command(1, "job");
    let digest: [u8; 32] = Sha256::digest(launch.fingerprint()).into();
    let session = running(runner.start(approved(launch, &watch)));
    let snapshot = wait_finished(&runner, session);
    let error = OperationError::new("SupervisorPanicked");

    assert_eq!(Probe::count(&probe.queries), 1);
    assert_eq!(snapshot.status, JobStatus::OutcomeUnknown);
    assert_eq!(snapshot.error, Some(error));
    assert_eq!(snapshot.terminal, None);
    assert_eq!(snapshot.exit_code, None);
    assert!(snapshot.output_incomplete);
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    {
        let durable = durability(&runner.durability);
        assert!(durable.failed);
        assert!(durable.unknown_commands.contains(&digest));
    }
    assert_eq!(
        runner.start(approved(command(1, "job"), &watch)),
        refused("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown"),
    );
    assert_eq!(runner.start(approved(command(2, "other"), &watch)), guard_full());
    assert_eq!(row(&path, &id(2)), None);
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(Probe::count(&probe.terminates), 0);
    assert_eq!(runner.close(), Err(vec![CloseError::Unconfirmed(session, error)]));
}

#[test]
fn paged_capture_errors_and_confirmed_incomplete_output() {
    for (process, expected) in [
        (FakeProcess { code: Some(6), data: [vec![b'x'; 4300], vec![b'y'; 5]], ..Default::default() }, JobStatus::Failed),
        (FakeProcess { code: Some(0), pending_pipe: true, ..Default::default() }, JobStatus::OutputIncomplete),
        (FakeProcess { active: 1, read_error: true, ..Default::default() }, JobStatus::Error),
    ] {
        let path = fixture().join(LEDGER_NAME);
        let probe = Probe::new(process);
        let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
        let session = running(runner.start(approved(command(1, "job"), &live_watch())));
        let snapshot = wait_finished(&runner, session);
        assert_eq!(snapshot.status, expected);
        assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));
        assert_eq!(runner.wait_for(session, f64::INFINITY).err(), Some(RunnerError::InvalidWait));
        assert_eq!(runner.read(session, snapshot.captured_bytes + 1).err(), Some(RunnerError::InvalidOffset));
        assert_eq!(runner.read(SessionId([0xff; 24]), 0).err(), Some(RunnerError::UnknownSession));
        if expected == JobStatus::Failed {
            let first = runner.read(session, 0).unwrap();
            assert_eq!(first.next_offset, 4096);
            assert!(!first.end_of_capture);
            assert_eq!(first.stdout, vec![b'x'; 4096]);
            let rest = runner.read(session, first.next_offset).unwrap();
            assert_eq!((rest.next_offset, rest.end_of_capture), (4305, true));
            assert_eq!(rest.stdout, vec![b'x'; 204]);
            assert_eq!(rest.stderr, vec![b'y'; 5]);
        } else {
            assert!(snapshot.output_incomplete);
        }
        runner.close().unwrap();
    }
}

#[test]
fn stop_timeout_and_overflow_terminate_owned_tree() {
    for expected in [JobStatus::Cancelled, JobStatus::Timeout, JobStatus::OutputLimit] {
        let path = fixture().join(LEDGER_NAME);
        let mut process = FakeProcess { active: 3, ..Default::default() };
        if expected == JobStatus::OutputLimit {
            process.data[0] = vec![b'x'; 129];
        }
        let probe = Probe::new(process);
        let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
        let mut command = command(1, "job");
        command.output_limit = 128;
        if expected == JobStatus::Timeout {
            command.timeout = 0.02;
        }
        let session = running(runner.start(approved(command, &live_watch())));
        if expected == JobStatus::Cancelled {
            assert_eq!(runner.stop(session).unwrap().status, JobStatus::Cancelling);
        }
        let snapshot = wait_finished(&runner, session);
        assert_eq!(snapshot.status, expected);
        assert_eq!(snapshot.terminal.unwrap().active_processes, 0);
        assert_eq!(snapshot.overflow, expected == JobStatus::OutputLimit);
        assert_eq!(snapshot.captured_bytes, if snapshot.overflow { 128 } else { 0 });
        assert_eq!(Probe::count(&probe.terminates), 1);
        assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));
        runner.close().unwrap();
    }
}

#[test]
fn finish_failure_preserves_unknown_and_holds_new_admissions() {
    let path = fixture().join(LEDGER_NAME);
    let watch = live_watch();
    let probe = Probe::new(FakeProcess { active: 1, ..Default::default() });
    let mut runner = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)));
    let session = running(runner.start(approved(command(1, "job"), &watch)));
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    durability(&runner.durability).ledger.close();
    runner.stop(session).unwrap();
    let snapshot = wait_finished(&runner, session);
    assert_eq!(snapshot.status, JobStatus::Cancelled);
    assert_eq!(snapshot.terminal.unwrap().active_processes, 0);
    assert_eq!(snapshot.ledger_error, Some(LedgerError::Closed));
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    assert_eq!(runner.start(approved(command(2, "other"), &watch)), guard_full());
    assert_eq!(runner.close(), Err(vec![CloseError::Ledger(session, LedgerError::Closed)]));
}

#[test]
fn owner_console_requires_exact_line_and_only_resolves_previous_instances() {
    let path = fixture().join(LEDGER_NAME);
    let mut previous = open(&path);
    assert_eq!(previous.reserve(&id(1), b"fixture", "synthetic.exe"), Ok(ReserveOutcome::New));
    let mut out = Vec::new();
    assert_eq!(list_unknown(&previous, &mut out).unwrap(), 0);
    assert!(!resolve_unknown(&mut previous, &id(1), &b"yes\n"[..], &mut out).unwrap());
    drop(previous);

    let mut ledger = open(&path);
    assert_eq!(list_unknown(&ledger, &mut out).unwrap(), 1);
    let listed = std::str::from_utf8(&out).unwrap();
    let fields: Vec<_> = listed.split_whitespace().collect();
    assert_eq!(fields[0], id(1));
    assert!(fields[1].parse::<i64>().unwrap() > 0);
    assert_eq!(fields[2], "synthetic.exe");
    for answer in [b"".as_slice(), b"yes", b"Yes\n", b" yes\n", b"yes \n", b"yes-with-extra\n", b"\n"] {
        out.clear();
        assert!(!resolve_unknown(&mut ledger, &id(1), answer, &mut out).unwrap());
        assert!(std::str::from_utf8(&out).unwrap().contains(&id(1)));
        assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    }
    out.clear();
    assert!(!resolve_unknown(&mut ledger, &id(2), &b"yes\n"[..], &mut out).unwrap());
    assert!(out.is_empty());
    assert!(resolve_unknown(&mut ledger, &id(1), &b"yes\r\n"[..], &mut out).unwrap());
    assert_eq!(row(&path, &id(1)).as_deref(), Some("RESOLVED"));
    assert_eq!(list_unknown(&ledger, &mut out).unwrap(), 0);
}

fn archived_journal(
    fail_first: bool,
) -> (SessionJournal, Arc<Mutex<Vec<serde_json::Value>>>) {
    use crate::output_archive::OutputArchive;
    let stored = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&stored);
    let archive = OutputArchive::synthetic(None, Box::new(|| Ok(1_800_000_000)), Box::new(move |raw| {
        if fail_first {
            return Err(crate::output_archive::ArchiveError::Invalid);
        }
        sink.lock().unwrap().push(serde_json::from_slice(raw).unwrap());
        Ok(())
    })).unwrap();
    let mut journal = SessionJournal::synthetic(br#"{"version":1,"sessions":[]}"#, Box::new(|_| Ok(()))).unwrap();
    journal.archive = Some(archive);
    (journal, stored)
}

#[test]
fn interactive_cwd_spawn_path_and_recheck_follow_the_admitted_directory_identity() {
    let root = fixture();
    let executable = root.join("python.exe");
    fs::File::create(&executable).expect("create inert synthetic executable");
    let cwd = root.join("approved");
    let other = root.join("other");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(&other).unwrap();
    let roots = CommandRoots::from_paths(&[root.to_str().unwrap().into()], &[]).unwrap();
    let accepted = roots.open_cwd(cwd.to_str().unwrap()).unwrap();
    let accepted_name = fixed_volume_name(accepted.last().unwrap()).unwrap();
    let policy = Arc::new(BrokerPolicy::new(roots));
    let command = LaunchCommand::new(executable.to_str().unwrap().into(),
        INTERACTIVE_ARGV.iter().map(|arg| (*arg).into()).collect(), cwd.to_str().unwrap().into(),
        60.0, 8192, id(1)).unwrap().into_interactive();
    let python = InteractivePython::pin(&executable).unwrap();
    let mut permit = InteractiveLaunch::check(&command, true, python, policy.clone(),
        Instant::now() + Duration::from_secs(60)).unwrap();
    assert_eq!(permit.spawn_paths().0, command.executable());
    assert_eq!(permit.spawn_paths().1, accepted_name);
    assert!(permit.current());

    // Model a recheck resolving a different admitted object while the original remains pinned.
    permit.cwd.path = other.to_str().unwrap().into();
    assert!(policy.roots().check_cwd(&permit.cwd.path).is_ok());
    assert!(!permit.current());
}

fn interactive_image_mismatch(discard_fails: bool) {
    let root = fixture();
    let exe = root.join("python.exe");
    fs::File::create(&exe).expect("create inert synthetic executable");
    let cwd = root.to_str().unwrap();
    let ledger = root.join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess { code: Some(0), ..Default::default() });
    let mut fake = Fake::new(&probe);
    fake.fail_image = true;
    fake.fail_cleanup = discard_fails;
    let mut manager = JobManager::with_spawner(open(&ledger), Box::new(fake));
    let watch = live_watch();
    let attempt = || {
        let command = LaunchCommand::new(exe.to_str().unwrap().into(),
            INTERACTIVE_ARGV.iter().map(|arg| (*arg).into()).collect(), cwd.into(),
            60.0, 8192, id(1)).unwrap().into_interactive();
        let roots = CommandRoots::from_paths(&[cwd.into()], &[]).unwrap();
        let permit = InteractiveLaunch::check(&command, true, InteractivePython::pin(&exe).unwrap(),
            Arc::new(BrokerPolicy::new(roots)), Instant::now() + Duration::from_secs(60)).unwrap();
        let binding = ReviewBinding::new(watch.snapshot().unwrap()).unwrap();
        ApprovedLaunch::interactive(command, binding, permit, || true)
    };
    let phase = LaunchPhase::SpawnedSuspended;
    let error = OperationError::new("ImageMismatch");
    let outcome = manager.start(attempt());
    if discard_fails {
        assert_eq!(outcome, StartOutcome::LaunchOutcomeUnknown {
            phase, error, cleanup_error: Some(OperationError::new("SyntheticDiscardFailure")),
        });
        assert_eq!(row(&ledger, &id(1)).as_deref(), Some("UNKNOWN"));
    } else {
        assert_eq!(outcome, StartOutcome::LaunchNotStarted { phase, error, ledger_error: None });
        assert_eq!(row(&ledger, &id(1)).as_deref(), Some("NOT_STARTED"));
        assert_eq!(manager.start(attempt()), refused("DENY_DUPLICATE_UNKNOWN", "RequestIdUsedInThisRun"));
    }
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(Probe::count(&probe.assigns), 0);
    assert_eq!(Probe::count(&probe.resumes), 0);
    assert_eq!(Probe::count(&probe.discards), 1);
}

#[test]
fn interactive_image_mismatch_discards_before_assignment_and_spends_request_id() {
    interactive_image_mismatch(false);
}

#[test]
fn interactive_image_mismatch_with_failed_discard_stays_unknown() {
    interactive_image_mismatch(true);
}

#[test]
fn ordinary_command_does_not_check_the_suspended_image() {
    let ledger = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess { code: Some(0), ..Default::default() });
    let mut fake = Fake::new(&probe);
    fake.fail_image = true;
    let mut manager = JobManager::with_spawner(open(&ledger), Box::new(fake));
    let session = running(manager.start(approved(command(1, "ordinary"), &live_watch())));
    join_completed(&mut manager, session);
    assert_eq!(row(&ledger, &id(1)).as_deref(), Some("TERMINAL"));
    assert_eq!(Probe::count(&probe.spawns), 1);
    assert_eq!(Probe::count(&probe.assigns), 1);
    assert_eq!(Probe::count(&probe.resumes), 1);
    assert_eq!(Probe::count(&probe.discards), 0);
}

#[test]
fn interactive_runner_keeps_live_output_and_journal_metadata_outside_the_archive() {
    let root = fixture();
    let exe = root.join("python.exe");
    fs::File::create(&exe).expect("create inert synthetic executable");
    let cwd = root.to_str().unwrap().to_owned();
    let path = root.join(LEDGER_NAME);
    let (manager, probe) = interactive_io_test_manager(&path, InputOutcome::Sent);
    let (mut journal, archive) = archived_journal(false);
    let persisted = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let sink = Arc::clone(&persisted);
    journal.writer = crate::session_journal::JournalWriter::Synthetic(Box::new(move |raw| {
        sink.lock().unwrap().push(serde_json::from_slice(raw).unwrap());
        Ok(())
    }));
    let (mut manager, drain) = manager.with_journal(journal).unwrap();
    let launch = LaunchCommand::new(exe.to_str().unwrap().into(),
        INTERACTIVE_ARGV.iter().map(|arg| (*arg).into()).collect(), cwd.clone(), 60.0, 8192, id(1)).unwrap()
        .into_interactive();
    let roots = Arc::new(BrokerPolicy::new(crate::read_files::CommandRoots::from_paths(&[cwd], &[]).unwrap()));
    let python = InteractivePython::pin(&exe).unwrap();
    let permit = InteractiveLaunch::check(&launch, true, python, roots, Instant::now() + Duration::from_secs(60)).unwrap();
    let watch = live_watch();
    let binding = ReviewBinding::new(watch.snapshot().unwrap()).unwrap();
    let session = running(manager.start(ApprovedLaunch::interactive(launch, binding, permit, || true)));
    assert_eq!(row(&path, &id(1)).as_deref(), Some("UNKNOWN"));
    assert!(archive.lock().unwrap().is_empty(), "interactive first checkpoint leaked to archive");
    let view = manager.view(session).unwrap();
    assert_eq!(view.write_input(b"123456\n".to_vec(), || false), InputOutcome::NotStarted);
    assert!(probe.input_writes().is_empty());
    assert_eq!(view.write_input(b"987654\n".to_vec(), || true), InputOutcome::Sent);
    wait_until(|| manager.read(session, 0).is_ok_and(|page| page.stdout == b"987654\n"));
    probe.finish();
    join_completed(&mut manager, session);
    let raw = view.read(0).unwrap();
    assert!(raw.chunks.iter().any(|chunk| chunk.stream == "stdout" && chunk.bytes == b"987654\n"));
    assert!(raw.chunks.iter().any(|chunk| chunk.stream == "stderr" && chunk.bytes == b">>> "));
    assert_eq!(row(&path, &id(1)).as_deref(), Some("TERMINAL"));

    probe.0.process.lock().unwrap().data[0] = b"ordinary output".to_vec();
    let ordinary = running(manager.start(approved(command(2, "ordinary"), &watch)));
    assert_eq!(manager.view(ordinary).unwrap().write_input(b"111111\n".to_vec(), || true), InputOutcome::NotStarted);
    join_completed(&mut manager, ordinary);
    drop(drain);
    let stored = archive.lock().unwrap();
    let rows = stored.last().unwrap()["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["session_id"], ordinary.wire());
    assert_eq!(rows[0]["status"], "COMPLETED");
    assert!(stored.iter().all(|checkpoint| !checkpoint.to_string().contains(&session.wire())));
    let persisted = persisted.lock().unwrap();
    let rows = persisted.last().unwrap()["sessions"].as_array().unwrap();
    assert!(rows.iter().any(|entry| entry["session_id"] == session.wire() && entry["status"] == "COMPLETED"));
    assert!(persisted.iter().all(|checkpoint| !checkpoint.to_string().contains("987654")));
    assert_eq!(probe.input_writes(), vec![b"987654\n".to_vec()]);
    manager.close().unwrap();
}

#[test]
fn output_archive_first_checkpoint_failure_discards_before_resume() {
    let path = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess::default());
    let (journal, _) = archived_journal(true);
    let (mut runner, _drain) = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)))
        .with_journal(journal).unwrap();
    assert!(runner.previous_outputs().is_some_and(<[_]>::is_empty));
    assert_eq!(runner.start(approved(command(1, "synthetic"), &live_watch())), StartOutcome::LaunchNotStarted {
        phase: LaunchPhase::SpawnedSuspended, error: OperationError::new("OutputArchiveWrite"), ledger_error: None,
    });
    assert_eq!(row(&path, &id(1)).as_deref(), Some("NOT_STARTED"));
    assert_eq!(Probe::count(&probe.assigns), 0);
    assert_eq!(Probe::count(&probe.resumes), 0);
    assert_eq!(Probe::count(&probe.discards), 1);
    runner.close().unwrap();
}

#[test]
fn output_archive_records_running_then_the_observed_result_and_output() {
    let path = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess { code: Some(0), data: [b"hello".to_vec(), b"oops".to_vec()], ..Default::default() });
    let (journal, stored) = archived_journal(false);
    let (mut runner, drain) = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)))
        .with_journal(journal).unwrap();
    let session = running(runner.start(approved(command(1, "synthetic"), &live_watch())));
    join_completed(&mut runner, session);
    drop(drain);
    let stored = stored.lock().unwrap();
    let first = &stored[0]["results"][0];
    assert_eq!((first["status"].as_str(), first["captured_bytes"].as_u64()), (Some("RUNNING"), Some(0)));
    assert_eq!(first["request_id"], id(1));
    let last = &stored.last().unwrap()["results"][0];
    assert_eq!(last["session_id"], session.wire());
    assert_eq!(last["status"], "COMPLETED");
    assert_eq!(last["exit_code"], 0);
    assert_eq!(last["captured_bytes"], 9);
    let mut output = Vec::new();
    for chunk in last["chunks"].as_array().unwrap() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        output.push((chunk["stream"].as_str().unwrap().to_owned(),
            String::from_utf8(STANDARD.decode(chunk["data_base64"].as_str().unwrap()).unwrap()).unwrap()));
    }
    output.sort();
    assert_eq!(output, [("stderr".to_owned(), "oops".to_owned()), ("stdout".to_owned(), "hello".to_owned())]);
    runner.close().unwrap();
}

#[test]
fn without_the_owner_opt_in_nothing_is_archived() {
    let path = fixture().join(LEDGER_NAME);
    let probe = Probe::new(FakeProcess { code: Some(0), data: [b"hello".to_vec(), Vec::new()], ..Default::default() });
    let journal = SessionJournal::synthetic(br#"{"version":1,"sessions":[]}"#, Box::new(|_| Ok(()))).unwrap();
    let (mut runner, drain) = JobManager::with_spawner(open(&path), Box::new(Fake::new(&probe)))
        .with_journal(journal).unwrap();
    assert!(runner.previous_outputs().is_none());
    let session = running(runner.start(approved(command(1, "synthetic"), &live_watch())));
    join_completed(&mut runner, session);
    drop(drain);
    runner.close().unwrap();
}
