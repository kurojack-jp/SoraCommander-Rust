use std::{sync::Arc, time::{Duration, Instant}};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

use crate::{
    broker_files::{self, Operation, pilot::{self, Pilot}, source_review},
    activity::{self, ObservationError, Query, Record},
    broker_policy::{BrokerPolicy, Decision},
    broker_runner::{InteractiveLaunch, InteractivePython, JobOutput, JobView, LaunchCommand, RequestStatus, RunnerError, SessionId},
    interactive_input::InputEnvelope,
    command_receipts::{Receipt, live::Ingress},
    owner_review::OwnerReview,
    owner_storage::{StorageError, fixed_volume_name, open_plain_leaf, pin_executable_directory_chain},
    read_files::{DosPath, Walk},
    output_archive::previous_output_reply,
    session_journal::{ArchiveView, SessionRow, previous_reply, recovery_reply},
};

use super::{review::{Dispatcher, error}, schema::Action, window_action::{Host, Pilot as WindowPilot}};
use crate::broker_wire::window_action as wire_action;

pub(super) struct Backend {
    policy: Arc<BrokerPolicy>,
    reviews: Dispatcher,
    pilot: Option<Arc<Pilot>>,
    source_review: Option<Arc<source_review::SourceReview>>,
    interactive_python: Option<Arc<InteractivePython>>,
    window_action: Option<WindowPilot>,
    command_receipts: Option<Ingress>,
    #[cfg(test)]
    pub(super) test_receipt_lookup: Option<Box<dyn Fn(&str) -> Result<Option<Receipt>, ()> + Send + Sync>>,
}

impl Backend {
    pub(super) fn new(policy: BrokerPolicy, review: OwnerReview) -> Self {
        Self { policy: Arc::new(policy), reviews: Dispatcher::new(review), pilot: None, source_review: None,
            interactive_python: None, window_action: None, command_receipts: None,
            #[cfg(test)]
            test_receipt_lookup: None }
    }

    pub(super) fn set_command_receipts(&mut self, ingress: Ingress) -> bool {
        let Some(review) = Arc::get_mut(&mut self.reviews.review) else { return false };
        {
            let Ok(mut jobs) = review.jobs().lock() else { return false };
            jobs.set_command_receipts(ingress.clone());
        }
        review.set_command_receipts(ingress.clone());
        self.command_receipts = Some(ingress);
        true
    }

    fn receipt_lookup(&self, id: &str) -> Option<Result<Option<Receipt>, ()>> {
        #[cfg(test)]
        if let Some(lookup) = &self.test_receipt_lookup { return Some(lookup(id)); }
        self.command_receipts.as_ref().map(|source| source.lookup(id))
    }

    pub(super) fn enable_window_action(&mut self, app: String, owner: crate::broker_link::OwnerEvidence,
        log: Option<crate::window_action_log::Sink>, receipts: Option<crate::window_action_receipts::WindowIngress>,
    ) {
        self.window_action=Some(WindowPilot::new(app,owner,Arc::clone(&self.reviews.review),log,receipts));
    }

    pub(super) fn enable_interactive(&mut self, python: Arc<InteractivePython>) {
        self.interactive_python = Some(python);
    }

    pub(super) fn enable_text_pilot(&mut self, root: &str, create: bool) -> bool {
        if let Ok(path) = DosPath::parse(root) {
            if self.policy.roots().check_cwd(root).is_ok() {
                self.pilot = Some(Arc::new(Pilot::new(path, create,
                    Arc::clone(&self.reviews.review), Arc::clone(&self.reviews.activity))));
                return true;
            }
        }
        false
    }

    pub(super) fn shutdown(&self) -> Result<(), ()> {
        self.retire_reviews();
        let pilot = self.pilot.as_ref().map_or(Ok(()), |pilot| pilot.shutdown());
        let source = self.source_review.as_ref().map_or(Ok(()), |review| review.shutdown());
        let window = self.window_action.as_ref().map_or(Ok(()), |review| review.shutdown());
        self.reviews.shutdown().and(pilot).and(source).and(window)
    }

    pub(super) fn enable_source_review(&mut self) {
        self.source_review = Some(Arc::new(source_review::SourceReview::new(Arc::clone(&self.reviews.review))));
    }

    pub(super) fn retire_reviews(&self) {
        if let Some(review) = &self.window_action { review.retire(); }
        if let Some(review) = &self.source_review {
            review.retire();
        }
        if let Some(pilot) = &self.pilot {
            pilot.retire();
        }
        self.reviews.retire_reviews();
    }

    #[cfg(test)]
    pub(super) fn set_receipt_origin(&mut self,origin:crate::command_receipts::synthetic::Origin) {
        self.reviews.receipt_origin=origin;
    }

    pub(super) fn request_id_for(&self, id: &str) -> Option<String> {
        self.reviews.request_id_for(id)
    }

    pub(super) fn call(&self, action: Action, args: &Map<String, Value>, host: Option<Host>) -> Result<Value, ()> {
        use Action::*;
        match action {
            WindowAction(action) => {
                let id=wire_action::action_id(args).ok_or(())?;
                let Some(pilot)=&self.window_action else {return Ok(wire_action::refused(Some(id),"WindowActionOff"));};
                match action {
                    wire_action::WindowAction::Request=>pilot.request(args,host),
                    wire_action::WindowAction::Status=>pilot.status(id,wire_action::status_wait(args).ok_or(())?),
                }
            }
            Run => self.run(args, args["background"].as_bool().ok_or(())?),
            SendInput => self.send_input(args),
            RunWait => {
                let Some(deadline) = wait_deadline(args) else { return Ok(error("InvalidWaitSeconds")) };
                let result = self.run(args, true)?;
                if result["status"] != "REVIEW" {
                    return Ok(result);
                }
                self.await_review(result["pending_id"].as_str().ok_or(())?, deadline)
            }
            AwaitCommand => {
                let id = args["pending_id"].as_str().ok_or(())?;
                if id.len() != 32 { return Ok(error("InvalidPendingId")); }
                let Some(deadline) = wait_deadline(args) else { return Ok(error("InvalidWaitSeconds")) };
                self.await_review(id, deadline)
            }
            Review => self.reviews.status(args["pending_id"].as_str().ok_or(())?, Instant::now()),
            Request => self.request_status(args["request_id"].as_str().ok_or(())?),
            Read | AwaitOutput | Stop | StopWait => self.session_action(action, args),
            List => self.list(),
            PreviousList => {
                let jobs = self.reviews.review.jobs().lock().map_err(|_| ())?;
                Ok(previous_reply(jobs.previous_sessions()))
            }
            Recovery => {
                // Even archive request IDs stay hidden unless the Owner is verified.
                let verified = self.archive_enabled()? && self.reviews.review.owner_verified();
                let jobs = self.reviews.review.jobs().lock().map_err(|_| ())?;
                let archive = match jobs.previous_outputs() {
                    None => ArchiveView::NotEnabled,
                    Some(rows) if verified => ArchiveView::Available(rows),
                    Some(_) => ArchiveView::OwnerAuthorizationRequired,
                };
                let current = jobs.list().into_iter().map(|(job, pid)| {
                    (SessionRow::from_job(&job, pid), job.request_id)
                });
                Ok(recovery_reply(jobs.previous_sessions(), current, archive))
            }
            PreviousOutput => {
                if !self.archive_enabled()? {
                    return Ok(json!({"status": "DENY", "error": "ArchiveNotEnabled"}));
                }
                // Saved output may hold secrets; a session ID is no permission.
                // Verify the local Owner on every read, index included.
                if !self.reviews.review.owner_verified() {
                    return Ok(json!({"status": "DENY", "error": "OwnerAuthorizationRequired"}));
                }
                let jobs = self.reviews.review.jobs().lock().map_err(|_| ())?;
                let rows = jobs.previous_outputs().ok_or(())?;
                Ok(previous_output_reply(rows, args.get("session_id").and_then(Value::as_str)))
            }
            Status => Ok(json!({"status": "OK", "scaffold": true, "remote_ready": false,
                "approval": "LOCAL_DEMO_ONLY", "sessions": "IN_MEMORY",
                "process_descendants": "WINDOWS_JOB_OBJECT", "rust_gates": "NOT_ACCEPTED"})),
            Activity => {
                let query = Query::parse(args).ok_or(())?;
                let pending = self.reviews.review.pending_store();
                let jobs = self.reviews.review.jobs();
                Ok(activity::observe(&self.reviews.activity, query,
                    || pending.activity_snapshot().map_err(|_| ObservationError::Unavailable),
                    || self.reviews.activity_snapshot(),
                    |identities| {
                        let mut rows = jobs.lock().map_err(|_| ObservationError::Unavailable)?.activity_snapshot(identities)?;
                        if let Some(pilot) = &self.pilot {
                            rows.extend(pilot.activity_snapshot(identities)?);
                        }
                        Ok(rows)
                    },
                ))
            }
            CreateDirectory => Ok(self.file_operation(Operation::Directory(args["path"].as_str().ok_or(())?))),
            CreateFile => Ok(self.file_operation(Operation::Create {
                path: args["path"].as_str().ok_or(())?, content: args["content"].as_str().ok_or(())?,
            })),
            MoveFile => Ok(self.file_operation(Operation::Move {
                source: args["source"].as_str().ok_or(())?, destination: args["destination"].as_str().ok_or(())?,
            })),
            SourcePatch => Ok(broker_files::apply_patch(
                self.policy.roots(), &self.reviews.review, args["path"].as_str().ok_or(())?,
                args["old_text"].as_str().ok_or(())?, args["new_text"].as_str().ok_or(())?,
                args["expected_sha256"].as_str().ok_or(())?,
            )),
            TextEdit | TextCreate => {
                let Some(pilot) = &self.pilot else { return Ok(pilot::refused(action == TextCreate)) };
                let expected = if action == TextEdit { Some(args["expected_sha256"].as_str().ok_or(())?) } else { None };
                pilot.request_with_policy(Arc::clone(&self.policy), pilot::Request {
                    request_id: args["request_id"].as_str().ok_or(())?,
                    path: args["path"].as_str().ok_or(())?, content: args["content"].as_str().ok_or(())?,
                    expected,
                })
            }
            EditReview => self.pilot.as_ref().ok_or(())?.status(args["pending_id"].as_str().ok_or(())?),
            EditRequest => {
                let Some(pilot) = &self.pilot else { return Ok(super::unknown("BrokerBackendFailed", None)) };
                pilot.request_status(args["request_id"].as_str().ok_or(())?)
            }
            SourceReview(action) => {
                use crate::broker_wire::text_review::{SourceAction, source_error};
                let request_id = args["request_id"].as_str().ok_or(())?;
                let Some(review) = &self.source_review else {
                    return Ok(source_error("DENIED", "ActionNotAllowed", Some(request_id)));
                };
                match action {
                    SourceAction::Status => review.status(request_id),
                    SourceAction::Cancel => review.cancel(request_id),
                    SourceAction::Create | SourceAction::Patch => {
                        review.submit(Arc::clone(&self.policy), args, action.submission(args).ok_or(())?)
                    }
                }
            }
        }
    }

    fn file_operation(&self, operation: Operation<'_>) -> Value {
        broker_files::apply(self.policy.roots(), &self.reviews.review, operation)
    }

    fn archive_enabled(&self) -> Result<bool, ()> {
        Ok(self.reviews.review.jobs().lock().map_err(|_| ())?.previous_outputs().is_some())
    }

    fn run(&self, args: &Map<String, Value>, background: bool) -> Result<Value, ()> {
        let interactive = args.get("interactive").and_then(Value::as_bool) == Some(true);
        if interactive && self.interactive_python.is_none() {
            return Ok(json!({"status":"DENY","error":"DevInteractiveOnly"}));
        }
        let timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(5.0);
        let output_limit = args.get("output_limit").map_or(Some(8192), Value::as_u64);
        let Some(output_limit) = output_limit.and_then(|limit| u32::try_from(limit).ok()) else {
            return Ok(error("ValueError"));
        };
        let executable = args["executable"].as_str().ok_or(())?;
        let cwd = args["cwd"].as_str().ok_or(())?;
        let request_id = args["request_id"].as_str().ok_or(())?;
        let argv = args["argv"].as_array().ok_or(())?.iter().map(|arg| arg.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>().ok_or(())?;
        let lower_executable = executable.to_ascii_lowercase();
        if [".bat", ".cmd"].iter().any(|suffix| lower_executable.ends_with(*suffix)) {
            if argv.iter().any(|arg| arg.contains(['&', '|', '<', '>', '^', '%', '!', '"', '\r', '\n', '\0'])) {
                return Ok(error("BatchArgumentMetacharacterRejected"));
            }
        }
        let Ok(command) = LaunchCommand::new(executable.to_owned(), argv, cwd.to_owned(), timeout, output_limit, request_id.to_owned()) else {
            return Ok(error("ValueError"));
        };
        if interactive {
            let Some(python) = self.interactive_python.clone() else { return Err(()) };
            let command = command.into_interactive();
            let Some(launch) = InteractiveLaunch::check(&command, background, python, self.policy.clone(),
                Instant::now() + Duration::from_secs(60))
            else {
                return Ok(json!({"status":"DENY","error":"InvalidInteractiveLaunch"}));
            };
            return self.offer_command(command, background, Some(launch));
        }
        self.reviews.activity.publish(Record::command_reply(request_id, None, None, "PENDING"));
        let result = self.offer_command(command, background, None);
        let (pending, session, state) = match &result {
            Ok(reply) => (reply["pending_id"].as_str(), reply["session_id"].as_str(), reply["status"].as_str()),
            Err(()) => (None, None, Some("OUTCOME_UNKNOWN")),
        };
        if let Some(state) = state {
            self.reviews.activity.publish(Record::command_reply(request_id, pending, session, state));
        } else {
            self.reviews.activity.invalidate();
        }
        result
    }

    fn offer_command(&self, command: LaunchCommand, background: bool, launch: Option<InteractiveLaunch>) -> Result<Value, ()> {
        if launch.is_none() && !valid_executable_path(command.executable()) {
            return Ok(error("ValueError"));
        }
        if !background && command.timeout() > 30.0 {
            return Ok(error("LongCommandRequiresBackground"));
        }
        if self.policy.classify(&command) == Decision::Deny {
            return Ok(json!({"status": "DENY"}));
        }
        let blocked = self.reviews.review.jobs().lock().map_err(|_| ())?.blocked_before_review(&command);
        match blocked {
            Err(()) => Ok(json!({"status": "DENY_REPLAY_GUARD_FULL", "error": "ProtectedBrokerLedgerRequired"})),
            Ok(true) => Ok(json!({"status": "DENY_DUPLICATE_UNKNOWN", "error": "PossibleDuplicateLaunchOutcomeUnknown"})),
            Ok(false) => match launch {
                Some(launch) => self.reviews.offer_with_launch(command, Some(launch)),
                None => self.reviews.offer(command),
            },
        }
    }

    fn send_input(&self, args: &Map<String, Value>) -> Result<Value, ()> {
        if self.interactive_python.is_none() {
            return Ok(json!({"status":"DENY","error":"DevInteractiveOnly"}));
        }
        let deny = || Ok(super::denied("DevInputDenied"));
        let id = args["session_id"].as_str().ok_or(())?;
        let input_id = args["input_id"].as_str().ok_or(())?;
        let line = args["input_text"].as_str().ok_or(())?;
        let Ok(input) = InputEnvelope::check(id, input_id, line) else { return deny() };
        if input.check_numeric().is_err() {
            return deny();
        }
        let session = SessionId::parse_wire(input.session_id()).ok_or(())?;
        let Ok(view) = self.view(session)? else { return deny() };
        self.reviews.send_input(&input, view)
    }

    fn await_review(&self, id: &str, deadline: Instant) -> Result<Value, ()> {
        let mut review = self.reviews.status(id, deadline)?;
        if review["status"] == "RUNNING" {
            let session = review["session_id"].as_str().and_then(SessionId::parse_wire).ok_or(())?;
            let mut result = match self.view(session)? {
                Ok(view) => output(view.wait(deadline.saturating_duration_since(Instant::now())), 0),
                Err(error) => runner_error(error),
            };
            result["pending_id"] = json!(id);
            result["decision"] = json!("REVIEW");
            for key in ["stage", "reason", "approval_state", "launch_outcome", "launch_phase", "error"] {
                if let Some(value) = review.get(key) {
                    result[key] = value.clone();
                }
            }
            return Ok(result);
        }
        review["pending_id"] = json!(id);
        Ok(review)
    }

    fn request_status(&self, id: &str) -> Result<Value, ()> {
        let jobs = self.reviews.review.jobs().lock().map_err(|_| ())?.status(id);
        match jobs {
            Ok(RequestStatus::Retained(job)) => Ok(json!({"request_id": id, "session_id": job.session.wire(),
                "status": job.status.as_str(), "exit_code": job.exit_code,
                "captured_bytes": job.captured_bytes, "output_incomplete": job.output_incomplete})),
            Ok(RequestStatus::OutcomeUnknown { launch_phase }) => {
                let mut result = json!({"request_id": id, "status": "OUTCOME_UNKNOWN"});
                if let Some(phase) = launch_phase {
                    result["launch_phase"] = json!(phase.as_str());
                }
                Ok(result)
            }
            Ok(RequestStatus::Unknown) => {
                let pending = self.reviews.review.pending_store().recent(|p| p.command().request_id() == id).map_err(|_| ())?;
                let mut result = if let Some(pending) = pending {
                    let mut result = self.reviews.status(pending.pending_id(), Instant::now())?;
                    result["pending_id"] = json!(pending.pending_id());
                    result
                } else {
                    match self.receipt_lookup(id) {
                        None => json!({"status": "UNKNOWN"}),
                        Some(Ok(None)) => json!({"status": "UNKNOWN", "receipt": "NOT_FOUND"}),
                        Some(Err(())) => json!({"status": "UNKNOWN", "receipt": "UNAVAILABLE"}),
                        Some(Ok(Some(receipt))) => json!({
                            "status": "RECORDED", "recorded_outcome": receipt.outcome(),
                            "observed_at_utc": receipt.observed_at_utc(), "source": "RECEIPT",
                            "origin_verified": false, "auto_retry": false
                        }),
                    }
                };
                result["request_id"] = json!(id);
                Ok(result)
            }
            Err(error) => Ok(runner_error(error)),
        }
    }

    fn view(&self, session: SessionId) -> Result<Result<JobView, RunnerError>, ()> {
        Ok(self.reviews.review.jobs().lock().map_err(|_| ())?.view(session))
    }

    fn session_action(&self, action: Action, args: &Map<String, Value>) -> Result<Value, ()> {
        let duration = match action {
            Action::AwaitOutput | Action::StopWait => match wait_duration(args) {
                Some(duration) => duration,
                None if action == Action::StopWait => return Ok(error("InvalidWaitSeconds")),
                None => return Ok(error("ValueError")),
            },
            _ => Duration::ZERO,
        };
        let id = args["session_id"].as_str().ok_or(())?;
        let session = SessionId::parse_wire(id).ok_or(())?;
        let view = match self.view(session)? {
            Ok(view) => view,
            Err(error) => return Ok(runner_error(error)),
        };
        let result = match action {
            Action::Read => {
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or_default();
                let Ok(offset) = usize::try_from(offset) else { return Ok(error("ValueError")) };
                match view.read(offset) {
                    Ok(snapshot) => output(snapshot, offset),
                    Err(error) => runner_error(error),
                }
            }
            Action::AwaitOutput => output(view.wait(duration), 0),
            Action::Stop | Action::StopWait => {
                let (job, finished) = view.stop();
                if action == Action::StopWait && job.status.as_str() != "ERROR" {
                    let mut result = output(view.wait(duration), 0);
                    result["stop_request_status"] = json!(job.status.as_str());
                    result
                } else {
                    let mut result = json!({"status": job.status.as_str(), "session_id": id});
                    if finished { result["already_finished"] = json!(true); }
                    result
                }
            }
            _ => return Err(()),
        };
        Ok(result)
    }

    fn list(&self) -> Result<Value, ()> {
        let jobs = self.reviews.review.jobs().lock().map_err(|_| ())?.list();
        let sessions: Vec<Value> = jobs.into_iter().map(|(job, pid)| {
            json!({"session_id": job.session.wire(), "status": job.status.as_str(), "pid": pid,
                "exit_code": job.exit_code, "captured_bytes": job.captured_bytes,
                "output_incomplete": job.output_incomplete})
        }).collect();
        Ok(json!({"count": sessions.len(), "sessions": sessions}))
    }
}

// The anchored walk rejects paths whose spelling doesn't agree with their
// opened name and refuses reparse points. Non-strict Python resolution also
// permits missing paths. File identity through spawn remains open for B7.
pub(super) fn valid_executable_path(path: &str) -> bool {
    let Ok(path) = DosPath::parse(path) else { return false };
    let Some((leaf, parents)) = path.parts.split_last() else { return false };
    let Ok(anchor) = Walk::new(&path) else { return false };
    let parents = match pin_executable_directory_chain(&anchor, parents) {
        Ok(parents) => parents,
        Err(StorageError::Missing) => return true,
        Err(_) => return false,
    };
    let Some(parent) = parents.last() else { return false };
    let Some(parent_name) = fixed_volume_name(parent) else { return false };
    open_plain_leaf(parent, &parent_name, leaf,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).is_ok()
}

fn wait_duration(args: &Map<String, Value>) -> Option<Duration> {
    let seconds = args.get("wait_seconds").and_then(Value::as_f64).unwrap_or(50.0);
    (0.0..=90.0).contains(&seconds).then(|| Duration::from_secs_f64(seconds))
}

fn wait_deadline(args: &Map<String, Value>) -> Option<Instant> {
    Some(Instant::now() + wait_duration(args)?)
}

fn runner_error(failure: RunnerError) -> Value {
    error(match failure {
        RunnerError::UnknownSession => "UnknownSession",
        RunnerError::InvalidRequestId => "InvalidRequestId",
        RunnerError::InvalidCommand | RunnerError::InvalidOffset | RunnerError::InvalidWait => "ValueError",
    })
}

fn output(output: JobOutput, offset: usize) -> Value {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let chunks: Vec<Value> = output.chunks.iter().map(|chunk| {
        let target = if chunk.stream == "stdout" { &mut stdout } else { &mut stderr };
        target.extend_from_slice(&chunk.bytes);
        json!({"offset": chunk.offset, "stream": chunk.stream, "data_base64": STANDARD.encode(&chunk.bytes)})
    }).collect();
    let job = output.snapshot;
    json!({"request_id": job.request_id, "session_id": job.session.wire(), "status": job.status.as_str(),
        "pid": output.pid, "exit_code": job.exit_code,
        "stdout": String::from_utf8_lossy(&stdout), "stderr": String::from_utf8_lossy(&stderr),
        "offset": offset, "next_offset": job.captured_bytes, "captured_bytes": job.captured_bytes,
        "returned_bytes": stdout.len() + stderr.len(), "truncated": job.overflow,
        "overflow": job.overflow, "output_incomplete": job.output_incomplete, "chunks": chunks})
}
