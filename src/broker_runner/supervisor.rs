use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc},
};

use crate::{broker_server::ReviewBinding, output_archive::{self, Record}};

use super::{
    Child, Durability, FinishStatus, Instant, LedgerError, OperationError, POLL, PipeRead,
    RETENTION, RunnerError, SessionId, Stream, durability, thread, Duration,
};

const PAGE_SIZE: usize = 4096;
const EXIT_DRAIN: Duration = Duration::from_millis(250);
const STOP_DRAIN: Duration = Duration::from_millis(500);
const INPUT_HANDOFF: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Cancelling,
    Completed,
    Failed,
    OutputLimit,
    Timeout,
    Cancelled,
    OutputIncomplete,
    OutcomeUnknown,
    Error,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Cancelling => "CANCELLING",
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
            Self::OutputLimit => "OUTPUT_LIMIT",
            Self::Timeout => "TIMEOUT",
            Self::Cancelled => "CANCELLED",
            Self::OutputIncomplete => "OUTPUT_INCOMPLETE",
            Self::OutcomeUnknown => "OUTCOME_UNKNOWN",
            Self::Error => "ERROR",
        }
    }

    pub(super) fn is_confirmed_completion(self) -> bool {
        !matches!(self, Self::Running | Self::Cancelling | Self::OutcomeUnknown)
    }
}

/// Observations from the process handle and the Job Object respectively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalEvidence {
    pub exit_code: u32,
    pub active_processes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSnapshot {
    pub session: SessionId,
    pub request_id: String,
    pub status: JobStatus,
    pub exit_code: Option<u32>,
    pub terminal: Option<TerminalEvidence>,
    pub captured_bytes: usize,
    pub overflow: bool,
    pub output_incomplete: bool,
    pub error: Option<OperationError>,
    pub cleanup_error: Option<OperationError>,
    pub ledger_error: Option<LedgerError>,
}

/// Offsets count raw bytes in observed capture order across both streams.
#[derive(PartialEq, Eq)]
pub struct JobPage {
    pub job: JobSnapshot,
    pub offset: usize,
    pub next_offset: usize,
    pub end_of_capture: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) struct JobChunk {
    pub(crate) offset: usize,
    pub(crate) stream: &'static str,
    pub(crate) bytes: Vec<u8>,
}

/// A consistent full-output snapshot for the B6 wire response. B4 callers
/// continue to use JobPage and its original 4096-byte bound.
pub(crate) struct JobOutput {
    pub(crate) snapshot: JobSnapshot,
    pub(crate) pid: u32,
    pub(crate) chunks: Vec<JobChunk>,
}

#[derive(Clone)]
pub(crate) struct JobView(pub(super) Arc<Job>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputOutcome { Sent, NotStarted, Unknown }

struct InputAttempt {
    ticket: Arc<()>,
    work: InputWork,
    result: mpsc::SyncSender<InputOutcome>,
}

enum InputWork {
    Probe,
    Write { line: Vec<u8>, active: Box<dyn Fn() -> bool + Send + Sync> },
}

impl JobView {
    pub(crate) fn stop(&self) -> (JobSnapshot, bool) {
        self.0.request_stop()
    }

    pub(crate) fn read(&self, offset: usize) -> Result<JobOutput, RunnerError> {
        let data = self.0.lock();
        if offset > data.snapshot.captured_bytes {
            return Err(RunnerError::InvalidOffset);
        }
        let chunks = data.chunks.iter().filter_map(|chunk| {
            let start = offset.max(chunk.start);
            (start < chunk.start + chunk.bytes.len()).then(|| JobChunk {
                offset: start,
                stream: match chunk.stream { Stream::Stdout => "stdout", Stream::Stderr => "stderr" },
                bytes: chunk.bytes[start - chunk.start..].to_vec(),
            })
        }).collect();
        Ok(JobOutput { snapshot: data.snapshot.clone(), pid: self.0.pid, chunks })
    }

    pub(crate) fn wait(&self, duration: Duration) -> JobOutput {
        self.0.wait(duration);
        self.read(0).expect("zero offset is always valid")
    }

    pub(crate) fn input_active(&self) -> bool {
        self.0.input_active(&self.0.lock())
    }

    pub(crate) fn probe_input(&self) -> bool {
        self.dispatch_input(InputWork::Probe) == InputOutcome::Sent
    }

    pub(crate) fn write_input(
        &self, line: Vec<u8>, active: impl Fn() -> bool + Send + Sync + 'static,
    ) -> InputOutcome {
        self.dispatch_input(InputWork::Write { line, active: Box::new(active) })
    }

    fn dispatch_input(&self, work: InputWork) -> InputOutcome {
        let writes = matches!(&work, InputWork::Write { .. });
        let (result, reply) = mpsc::sync_channel(1);
        let ticket = Arc::new(());
        {
            let mut data = self.0.lock();
            if data.input.is_some() || !self.0.input_active(&data) {
                return InputOutcome::NotStarted;
            }
            data.input = Some(InputAttempt { ticket: ticket.clone(), work, result });
        }
        reply.recv_timeout(if writes { INPUT_HANDOFF } else { Duration::from_millis(250) }).unwrap_or_else(|_| {
            let unadmitted = {
                let mut data = self.0.lock();
                let queued = data.input.as_ref().is_some_and(|input| Arc::ptr_eq(&input.ticket, &ticket));
                if queued {
                    data.input.take();
                }
                queued
            };
            if writes && !unadmitted {
                self.stop();
                InputOutcome::Unknown
            } else {
                InputOutcome::NotStarted
            }
        })
    }
}

struct Chunk {
    start: usize,
    stream: Stream,
    bytes: Vec<u8>,
}

struct Data {
    snapshot: JobSnapshot,
    chunks: Vec<Chunk>,
    finished: Option<Instant>,
    input: Option<InputAttempt>,
}

pub(super) struct Job {
    data: Mutex<Data>,
    changed: Condvar,
    output_limit: usize,
    pub(super) pid: u32,
    input_owner: Option<ReviewBinding>,
    input_deadline: OnceLock<Instant>,
    // Set once when the Owner archive is on; called outside the data lock.
    on_output: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Job {
    pub(super) fn new(
        session: SessionId, request_id: String, output_limit: usize, pid: u32,
        input_owner: Option<ReviewBinding>,
    ) -> Self {
        Self {
            data: Mutex::new(Data {
                snapshot: JobSnapshot {
                    session, request_id, status: JobStatus::Running, exit_code: None,
                    terminal: None, captured_bytes: 0, overflow: false, output_incomplete: false,
                    error: None, cleanup_error: None, ledger_error: None,
                },
                chunks: Vec::new(),
                finished: None,
                input: None,
            }),
            changed: Condvar::new(),
            output_limit,
            pid,
            input_owner,
            input_deadline: OnceLock::new(),
            on_output: OnceLock::new(),
        }
    }

    pub(super) fn interactive(&self) -> bool { self.input_owner.is_some() }

    pub(super) fn set_input_deadline(&self, deadline: Instant) {
        let _ = self.input_deadline.set(deadline);
    }

    fn input_active(&self, data: &Data) -> bool {
        if data.snapshot.status != JobStatus::Running || data.snapshot.overflow
            || !self.input_owner.as_ref().is_some_and(ReviewBinding::still_valid)
            || !self.input_deadline.get().is_some_and(|end| Instant::now() < *end)
        {
            return false;
        }
        // A quiet REPL emits only its prompts on stderr. Preserve child output
        // for observers, and refuse a new write after other diagnostics.
        let mut stderr = data.chunks.iter().filter(|chunk| matches!(chunk.stream, Stream::Stderr))
            .flat_map(|chunk| chunk.bytes.iter().copied());
        while let Some(prefix) = stderr.next() {
            if !matches!(prefix, b'>' | b'.') || stderr.next() != Some(prefix)
                || stderr.next() != Some(prefix) || stderr.next() != Some(b' ')
            {
                return false;
            }
        }
        true
    }

    fn finish_input(data: &mut Data) {
        if let Some(input) = data.input.take() {
            let _ = input.result.send(InputOutcome::NotStarted);
        }
    }

    pub(super) fn notify_output(&self, notify: Box<dyn Fn() + Send + Sync>) {
        let _ = self.on_output.set(notify);
    }

    pub(super) fn archive_record(&self, saved_at: u64) -> Record {
        let data = self.lock();
        Record::from_job(&data.snapshot, data.chunks.iter()
            .map(|chunk| (matches!(chunk.stream, Stream::Stdout), chunk.bytes.as_slice())), saved_at)
    }

    fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn snapshot(&self) -> JobSnapshot {
        self.lock().snapshot.clone()
    }

    pub(super) fn receipt_outcome(&self) -> Option<crate::command_receipts::Outcome> {
        let data=self.data.lock().ok()?;
        let snapshot=&data.snapshot;
        let confirmed=snapshot.terminal.is_some_and(|proof|
            proof.active_processes==0 && snapshot.exit_code==Some(proof.exit_code))
            && snapshot.cleanup_error.is_none();
        map_receipt_outcome(snapshot.status,data.finished.is_some(),
            confirmed,snapshot.ledger_error.is_none())
    }

    pub(super) fn activity_status(&self) -> Result<JobStatus, crate::activity::InvalidMetadata> {
        self.data.lock().map(|data| data.snapshot.status).map_err(|_| crate::activity::InvalidMetadata)
    }

    pub(super) fn stop(&self) -> JobSnapshot {
        self.request_stop().0
    }

    fn request_stop(&self) -> (JobSnapshot, bool) {
        let mut data = self.lock();
        let already_finished = data.finished.is_some();
        if !already_finished {
            data.snapshot.status = JobStatus::Cancelling;
        }
        (data.snapshot.clone(), already_finished)
    }

    pub(super) fn wait(&self, duration: Duration) {
        drop(self.changed.wait_timeout_while(self.lock(), duration, |data| data.finished.is_none()));
    }

    pub(super) fn can_prune(&self) -> bool {
        let data = self.lock();
        data.snapshot.status.is_confirmed_completion()
            && data.snapshot.terminal.is_some() && data.snapshot.ledger_error.is_none()
            && data.finished.is_some_and(|finished| finished.elapsed() >= RETENTION)
    }

    pub(super) fn page(&self, offset: usize) -> Result<JobPage, RunnerError> {
        let data = self.lock();
        let captured = data.snapshot.captured_bytes;
        if offset > captured {
            return Err(RunnerError::InvalidOffset);
        }
        let end = captured.min(offset + PAGE_SIZE);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        for chunk in &data.chunks {
            if chunk.start >= end {
                break;
            }
            let start = offset.max(chunk.start);
            let finish = end.min(chunk.start + chunk.bytes.len());
            if start < finish {
                let target = match chunk.stream {
                    Stream::Stdout => &mut stdout,
                    Stream::Stderr => &mut stderr,
                };
                target.extend_from_slice(&chunk.bytes[start - chunk.start..finish - chunk.start]);
            }
        }
        Ok(JobPage {
            job: data.snapshot.clone(), offset, next_offset: end, end_of_capture: captured == end,
            stdout, stderr,
        })
    }

    fn capture(&self, stream: Stream, bytes: &[u8]) -> bool {
        let mut data = self.lock();
        let start = data.snapshot.captured_bytes;
        let count = bytes.len().min(self.output_limit - start);
        if count != 0 {
            data.chunks.push(Chunk { start, stream, bytes: bytes[..count].to_vec() });
            data.snapshot.captured_bytes += count;
        }
        data.snapshot.overflow |= count < bytes.len();
        let overflow = data.snapshot.overflow;
        drop(data);
        // Only output that grows the archived prefix needs a checkpoint;
        // the final checkpoint records later byte counts.
        if count != 0 && start < output_archive::MAX_CAPTURE {
            if let Some(notify) = self.on_output.get() {
                notify();
            }
        }
        overflow
    }

    fn cancelling(&self) -> bool {
        self.lock().snapshot.status == JobStatus::Cancelling
    }
}

struct Observation {
    status: JobStatus,
    exit_code: Option<u32>,
    terminal: Option<TerminalEvidence>,
    output_incomplete: bool,
}

pub(super) fn supervise(
    child: Box<dyn Child>, job: &Job, durable: &Mutex<Durability>, deadline: Instant,
    fingerprint: [u8; 32],
) {
    let result = catch_unwind(AssertUnwindSafe(move || {
        supervise_inner(child, job, durable, deadline, fingerprint);
    }));
    if result.is_ok() {
        return;
    }

    {
        let mut durable = durability(durable);
        durable.failed = true;
        durable.unknown_commands.insert(fingerprint);
    }
    let mut data = job.lock();
    data.snapshot.status = JobStatus::OutcomeUnknown;
    data.snapshot.exit_code = None;
    data.snapshot.terminal = None;
    data.snapshot.output_incomplete = true;
    data.snapshot.error = Some(OperationError::new("SupervisorPanicked"));
    data.snapshot.cleanup_error = None;
    data.snapshot.ledger_error = None;
    data.finished = Some(Instant::now());
    Job::finish_input(&mut data);
    job.changed.notify_all();
}

fn supervise_inner(
    mut child: Box<dyn Child>, job: &Job, durable: &Mutex<Durability>, deadline: Instant,
    fingerprint: [u8; 32],
) {
    let mut termination_attempted = false;
    let mut error = None;
    let mut cleanup_error = None;
    let mut observation = match monitor(child.as_mut(), job, deadline, &mut termination_attempted) {
        Ok(observation) => observation,
        Err(fault) => {
            error = Some(fault);
            // Observe an already attempted termination without issuing it again.
            let termination = if termination_attempted { Ok(()) } else { child.terminate() };
            let terminal = termination
                .and_then(|()| wait_for_terminal(child.as_mut(), Instant::now() + STOP_DRAIN));
            cleanup_error = terminal.as_ref().err().copied();
            let terminal = terminal.ok();
            Observation {
                status: if terminal.is_some() { JobStatus::Error } else { JobStatus::OutcomeUnknown },
                exit_code: terminal.map(|proof| proof.exit_code),
                terminal,
                output_incomplete: true,
            }
        }
    };
    if let Err(fault) = child.close_handles() {
        cleanup_error.get_or_insert(fault);
        observation.status = JobStatus::OutcomeUnknown;
        observation.output_incomplete = true;
    }
    drop(child);
    let request_id = job.lock().snapshot.request_id.clone();
    let finished = Instant::now();
    // Complete child callbacks and owned cleanup before the terminal update.
    let ledger_error = {
        let mut durable = durability(durable);
        if observation.status.is_confirmed_completion() && observation.terminal.is_some() {
            let error = durable.ledger.finish(&request_id, FinishStatus::Terminal).err();
            durable.failed |= error.is_some();
            error
        } else {
            durable.unknown_commands.insert(fingerprint);
            // Loss of terminal proof means a previous tree could still own a slot.
            durable.failed = true;
            None
        }
    };
    let mut data = job.lock();
    let snapshot = &mut data.snapshot;
    snapshot.status = observation.status;
    snapshot.exit_code = observation.exit_code;
    snapshot.terminal = observation.terminal;
    snapshot.output_incomplete = observation.output_incomplete;
    snapshot.error = error;
    snapshot.cleanup_error = cleanup_error;
    snapshot.ledger_error = ledger_error;
    data.finished = Some(finished);
    Job::finish_input(&mut data);
    job.changed.notify_all();
}

fn monitor(
    child: &mut dyn Child, job: &Job, deadline: Instant, termination_attempted: &mut bool,
) -> Result<Observation, OperationError> {
    let mut streams = [true; 2];
    let mut buffer = [0; PAGE_SIZE];
    let mut stop = None;
    let mut exit_drain = None;
    let mut output_incomplete = false;

    loop {
        let code = child.exit_code()?;
        let now = Instant::now();
        if code.is_none() && stop.is_none() {
            if job.cancelling() {
                stop = Some((JobStatus::Cancelled, now + STOP_DRAIN));
            } else if now >= deadline {
                stop = Some((JobStatus::Timeout, now + STOP_DRAIN));
            }
        }
        if code.is_some() {
            exit_drain.get_or_insert(now + EXIT_DRAIN);
        }
        let drain = match (exit_drain, stop) {
            (Some(exit), Some((_, stop))) => Some(exit.min(stop)),
            (Some(exit), None) => Some(exit),
            (None, Some((_, stop))) => Some(stop),
            (None, None) => None,
        };
        for (open, stream) in streams.iter_mut().zip([Stream::Stdout, Stream::Stderr]) {
            if !*open {
                continue;
            }
            match child.read(stream, &mut buffer)? {
                PipeRead::Eof => *open = false,
                PipeRead::Pending => {}
                PipeRead::Data(size) if (1..=buffer.len()).contains(&size) => {
                    if job.capture(stream, &buffer[..size]) {
                        stop.get_or_insert((JobStatus::OutputLimit, now + STOP_DRAIN));
                    }
                }
                PipeRead::Data(_) => return Err(OperationError::new("InvalidPipeRead")),
            }
        }
        let active = child.active_processes()?;
        if job.interactive() {
            let input = {
                let mut data = job.lock();
                // Claim under the same job lock used by stop and handoff cancellation.
                // A stop before this claim denies the write. A stop after it retires
                // the session while this bounded single attempt is reconciled.
                data.input.take().map(|input| {
                    let eligible = code.is_none() && active != 0 && stop.is_none() && streams[1]
                        && job.input_active(&data);
                    (input, eligible)
                })
            };
            if let Some((input, eligible)) = input {
                let mut termination = Ok(());
                let outcome = match input.work {
                    InputWork::Probe if eligible => InputOutcome::Sent,
                    InputWork::Write { line, active } if eligible && active() => {
                        let write_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
                        child.write_input(&line, write_deadline)
                    }
                    _ => InputOutcome::NotStarted,
                };
                if outcome == InputOutcome::Unknown {
                    job.request_stop();
                    stop = Some((JobStatus::Cancelled, Instant::now() + STOP_DRAIN));
                    *termination_attempted = true;
                    termination = child.terminate();
                }
                let _ = input.result.send(outcome);
                termination?;
            }
        }
        if !*termination_attempted && active != 0 && (stop.is_some() || code.is_some()) {
            *termination_attempted = true;
            child.terminate()?;
        }
        let drained = streams == [false; 2];
        if let Some(exit_code) = code {
            if active == 0 && (drained || drain.is_some_and(|end| now >= end)) {
                output_incomplete |= !drained;
                let status = stop.map(|(reason, _)| reason).unwrap_or_else(|| {
                    if output_incomplete {
                        JobStatus::OutputIncomplete
                    } else if exit_code == 0 {
                        JobStatus::Completed
                    } else {
                        JobStatus::Failed
                    }
                });
                return Ok(Observation {
                    status, exit_code: code, output_incomplete,
                    terminal: Some(TerminalEvidence { exit_code, active_processes: active }),
                });
            }
        }
        if drain.is_some_and(|end| now >= end) {
            output_incomplete |= !drained;
            streams = [false; 2];
            let proof_deadline = stop.map_or_else(
                || exit_drain.expect("exit drain armed") + (STOP_DRAIN - EXIT_DRAIN),
                |(_, stop)| stop,
            );
            if now >= proof_deadline {
                return Ok(Observation {
                    status: JobStatus::OutcomeUnknown, exit_code: code, terminal: None,
                    output_incomplete: true,
                });
            }
        }
        thread::sleep(POLL);
    }
}

pub(super) fn wait_for_terminal(
    child: &mut dyn Child, deadline: Instant,
) -> Result<TerminalEvidence, OperationError> {
    loop {
        if let Some(exit_code) = child.exit_code()? {
            let active_processes = child.active_processes()?;
            if active_processes == 0 {
                return Ok(TerminalEvidence { exit_code, active_processes });
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(OperationError::new("TerminalEvidenceDeadline"));
        }
        thread::sleep(remaining.min(POLL));
    }
}

fn map_receipt_outcome(
    status: JobStatus, finished: bool, terminal_confirmed: bool, ledger_clean: bool,
) -> Option<crate::command_receipts::Outcome> {
    use crate::command_receipts::Outcome;
    if !finished || !ledger_clean {
        return None;
    }
    if status == JobStatus::OutcomeUnknown {
        return Some(Outcome::OutcomeUnknown);
    }
    if !terminal_confirmed {
        return None;
    }
    match status {
        JobStatus::Completed => Some(Outcome::Completed),
        JobStatus::Failed => Some(Outcome::Failed),
        JobStatus::OutputLimit => Some(Outcome::OutputLimit),
        JobStatus::Timeout => Some(Outcome::Timeout),
        JobStatus::Cancelled => Some(Outcome::Cancelled),
        JobStatus::OutputIncomplete => Some(Outcome::OutputIncomplete),
        JobStatus::Running | JobStatus::Cancelling | JobStatus::OutcomeUnknown | JobStatus::Error => None,
    }
}

#[test]
fn command_receipts_runner_requires_terminal_evidence_and_clean_ledger() {
    use crate::command_receipts::Outcome;
    use JobStatus::*;
    for (state, expected) in [
        (Completed, Outcome::Completed), (Failed, Outcome::Failed),
        (Timeout, Outcome::Timeout), (Cancelled, Outcome::Cancelled),
        (OutputLimit, Outcome::OutputLimit), (OutputIncomplete, Outcome::OutputIncomplete),
        (OutcomeUnknown, Outcome::OutcomeUnknown),
    ] {
        assert_eq!(map_receipt_outcome(state, true, true, true), Some(expected));
        assert_eq!(map_receipt_outcome(state, false, true, true), None);
        assert_eq!(map_receipt_outcome(state, true, true, false), None);
        assert_eq!(map_receipt_outcome(state, true, false, true),
            (state == OutcomeUnknown).then_some(Outcome::OutcomeUnknown));
    }
    for state in [Running, Cancelling, Error] {
        assert_eq!(map_receipt_outcome(state, true, true, true), None);
    }
}
