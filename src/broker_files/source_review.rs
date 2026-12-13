//! Volatile source reviews. An accepted request consumes one dialog opportunity.
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
    thread,
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    broker_policy::BrokerPolicy,
    broker_server::ReviewBinding,
    broker_wire::text_review::{SourceEdit, SourceSubmission, source_error},
    owner_review::{DialogSlot, FileProposal, FileReview, OwnerReview, random_review_id},
    read_files::{
        broker_file_boundary::{ReplaceFailure, TextReplacement, TextSnapshot, WritePath},
        edit_preview::{canonical, source_path},
        hex_digest,
    },
};

use super::{Files, patch::{TextFiles, preview}, rejected, review_unavailable, timed_out, unknown};

const MAX_RECORDS: usize = 64;

pub(crate) struct SourceReview {
    review: Arc<OwnerReview>,
    state: Mutex<State>,
    drain_result: Mutex<Result<(), ()>>,
}

#[derive(Default)]
struct State {
    retired: bool,
    held: bool,
    active: bool,
    records: HashMap<String, Record>,
    worker: Option<thread::JoinHandle<()>>,
}

struct Record {
    intent: [u8; 32],
    phase: Phase,
    reply: Value,
}

#[derive(PartialEq, Eq)]
enum Phase { Pending, Writing, Final }

impl Record {
    fn finish(&mut self, mut result: Value) {
        result["request_id"] = self.reply["request_id"].clone();
        result["pending_id"] = self.reply["pending_id"].clone();
        result["auto_retry"] = json!(false);
        self.phase = Phase::Final;
        self.reply = result;
    }
}

impl State {
    fn refusal(&self, request_id: &str, intent: &[u8; 32]) -> Option<Value> {
        if let Some(record) = self.records.get(request_id) {
            return Some(if &record.intent == intent { record.reply.clone() }
                else { source_error("DENIED", "RequestConflict", Some(request_id)) });
        }
        if self.retired || self.held || self.records.len() >= MAX_RECORDS {
            return Some(source_error("DENIED", "ReviewAdmissionStoppedOrFull", Some(request_id)));
        }
        self.active.then(|| correlate(json!({"status":"BUSY","outcome":"NOT_STARTED"}), request_id))
    }
}

impl SourceReview {
    pub(crate) fn new(review: Arc<OwnerReview>) -> Self {
        Self { review, state: Mutex::default(), drain_result: Mutex::new(Ok(())) }
    }

    pub(crate) fn submit(
        self: &Arc<Self>, policy: Arc<BrokerPolicy>, args: &Map<String, Value>, submission: SourceSubmission<'_>,
    ) -> Result<Value, ()> {
        self.request(policy, BrokerPolicy::roots, args, submission)
    }

    fn request<S, F>(
        self: &Arc<Self>, source: Arc<S>, files: fn(&S) -> &F, args: &Map<String, Value>,
        submission: SourceSubmission<'_>,
    ) -> Result<Value, ()>
    where
        S: Send + Sync + 'static,
        F: Files + TextFiles + 'static,
        F::Identity: Send + 'static,
        F::Version: Send + 'static,
    {
        let request_id = args["request_id"].as_str().ok_or(())?;
        // The action's validated exact field set distinguishes create and patch.
        let intent = Sha256::digest(serde_json::to_vec(args).map_err(|_| ())?).into();
        if let Some(reply) = self.state.lock().map_err(|_| ())?.refusal(request_id, &intent) {
            return Ok(reply);
        }
        let prepared = prepare(files(&source), submission);
        let binding = self.review.offer_binding();
        let mut state = self.state.lock().map_err(|_| ())?;
        if let Some(reply) = state.refusal(request_id, &intent) {
            return Ok(reply);
        }
        let Some(prepared) = prepared else { return Ok(correlate(rejected(), request_id)); };
        let Ok(slot) = self.review.reserve_dialog() else {
            return Ok(correlate(json!({"status":"BUSY","outcome":"NOT_STARTED"}), request_id));
        };
        let Some(binding) = binding else { return Ok(unavailable(request_id)); };
        let Ok(pending_id) = random_review_id::<16>() else { return Ok(unavailable(request_id)); };
        if state.records.values().any(|entry| entry.reply["pending_id"] == pending_id) {
            return Ok(unavailable(request_id));
        }
        // Only the worker clears active, at its last use of the state lock.
        if let Some(worker) = state.worker.take() {
            worker.join().map_err(|_| ())?;
        }
        let mut reply = correlate(json!({
            "status":"REVIEW","pending_id":pending_id,"new_sha256":submission.new_sha256,
        }), request_id);
        if let SourceEdit::Patch { old_sha256, .. } = submission.edit {
            reply["old_sha256"] = json!(old_sha256);
        }
        state.records.insert(request_id.to_owned(), Record { intent, phase: Phase::Pending, reply: reply.clone() });
        state.active = true;
        let review = Arc::clone(self);
        let worker_id = request_id.to_owned();
        let worker = thread::Builder::new().name("sora-source-review".into()).spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                review.execute(&worker_id, files(&source), slot, binding, prepared)
            }));
            review.finish(&worker_id, result.ok());
        });
        match worker {
            Ok(worker) => state.worker = Some(worker),
            Err(_) => {
                let record = state.records.get_mut(request_id).ok_or(())?;
                let mut error = review_unavailable();
                error["error"] = json!("ReviewStartFailed");
                record.finish(error);
                let reply = record.reply.clone();
                state.active = false;
                state.held = true;
                return Ok(reply);
            }
        }
        Ok(reply)
    }

    pub(crate) fn status(&self, id: &str) -> Result<Value, ()> {
        let state = self.state.lock().map_err(|_| ())?;
        Ok(state.records.get(id).map_or_else(|| missing(id), |record| record.reply.clone()))
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<Value, ()> {
        let mut state = self.state.lock().map_err(|_| ())?;
        let Some(record) = state.records.get_mut(id) else { return Ok(missing(id)); };
        if record.phase == Phase::Pending {
            record.finish(json!({"status":"CANCELLED","outcome":"NOT_STARTED"}));
        }
        // The UI owns the reserved slot until it exits, including on cancellation.
        Ok(record.reply.clone())
    }

    pub(crate) fn retire(&self) {
        if let Ok(mut state) = self.state.lock() { state.retired = true; }
    }

    pub(crate) fn shutdown(&self) -> Result<(), ()> {
        self.retire();
        let mut result = self.drain_result.lock().map_err(|_| ())?;
        let worker = match self.state.lock() {
            Ok(mut state) => state.worker.take(),
            Err(poisoned) => {
                *result = Err(());
                poisoned.into_inner().worker.take()
            }
        };
        if let Some(worker) = worker {
            *result = result.and(worker.join().map_err(|_| ()));
        }
        *result
    }

    fn pending(&self, id: &str) -> bool {
        self.state.lock().is_ok_and(|state| !state.retired
            && state.records.get(id).is_some_and(|entry| entry.phase == Phase::Pending))
    }

    fn begin_write(&self, id: &str) -> bool {
        let Ok(mut state) = self.state.lock() else { return false; };
        if state.retired { return false; }
        let Some(record) = state.records.get_mut(id) else { return false; };
        if record.phase != Phase::Pending { return false; }
        // Cancel and this transition share the mutex. Release it before writing.
        record.phase = Phase::Writing;
        true
    }

    fn finish(&self, id: &str, result: Option<Value>) {
        let Ok(mut state) = self.state.lock() else { return; };
        let retired = state.retired;
        let Some(record) = state.records.get_mut(id) else { return; };
        if record.phase != Phase::Final {
            let reply = if retired && record.phase == Phase::Pending {
                unavailable(id)
            } else {
                result.unwrap_or_else(|| if record.phase == Phase::Writing { unknown() } else { review_unavailable() })
            };
            let hold = matches!(reply["status"].as_str(), Some("ERROR" | "OUTCOME_UNKNOWN"));
            record.finish(reply);
            state.held |= hold;
        }
        state.active = false;
    }

    fn execute<F: Files + TextFiles>(
        self: &Arc<Self>, id: &str, files: &F, slot: DialogSlot, binding: ReviewBinding,
        prepared: Prepared<F::Identity, F::Version>,
    ) -> Value {
        let Prepared { target, before, proposal, content, new_sha256 } = prepared;
        if !self.pending(id) || !before.is_current(files, &target) {
            return rejected();
        }
        let worker = Arc::clone(self);
        let worker_id = id.to_owned();
        let approval = match self.review.review_reserved_file_while(slot, proposal, Some(binding), move || worker.pending(&worker_id)) {
            Ok(FileReview::Approved(approval)) => approval,
            Ok(FileReview::Denied) => return json!({"status":"DENIED","outcome":"NOT_STARTED"}),
            Ok(FileReview::Expired) => return timed_out("EXPIRED"),
            Ok(FileReview::Closed) => return timed_out("CLOSED"),
            Err(_) => return review_unavailable(),
        };
        if !self.pending(id) || digest(&content) != new_sha256 {
            return rejected();
        }
        let current = || self.review.file_approval_current(&approval);
        match before {
            Before::Create { parent } => {
                let Ok((held, identity)) = files.absent(&target) else { return rejected(); };
                if identity != parent || !current() || !self.begin_write(id) || !current() {
                    return rejected();
                }
                match files.create_file(&held, content.as_bytes(), &new_sha256) {
                    Ok(()) => verified("create", &new_sha256),
                    Err(_) => unknown(),
                }
            }
            Before::Patch { snapshot, old_sha256 } => {
                if !files.snapshot_text(&target).is_ok_and(|latest| latest == snapshot && digest(&latest.content) == old_sha256)
                    || !current() || !self.begin_write(id)
                {
                    return rejected();
                }
                let replacement = TextReplacement {
                    content: content.as_bytes(), old_sha256: &old_sha256, new_sha256: &new_sha256,
                };
                match files.replace_text(&target, &snapshot.version, &replacement, current) {
                    Ok(()) => verified("patch", &new_sha256),
                    Err(ReplaceFailure::NotStarted) => rejected(),
                    Err(ReplaceFailure::OutcomeUnknown | ReplaceFailure::VerificationFailed) => unknown(),
                }
            }
        }
    }
}

enum Before<I, V> {
    Create { parent: I },
    Patch { snapshot: TextSnapshot<V>, old_sha256: String },
}

impl<I: Eq, V: Eq> Before<I, V> {
    fn is_current(&self, files: &(impl Files<Identity = I> + TextFiles<Version = V>), target: &WritePath) -> bool {
        match self {
            Self::Create { parent } => files.absent(target).is_ok_and(|(_, identity)| &identity == parent),
            Self::Patch { snapshot, .. } => files.snapshot_text(target).is_ok_and(|latest| &latest == snapshot),
        }
    }
}

struct Prepared<I, V> {
    target: WritePath,
    before: Before<I, V>,
    proposal: FileProposal,
    content: String,
    new_sha256: String,
}

fn prepare<F: Files + TextFiles>(
    files: &F, submission: SourceSubmission<'_>,
) -> Option<Prepared<F::Identity, F::Version>> {
    let target = WritePath::parse(submission.path).ok()?;
    let path = canonical(&source_path(submission.path).ok()?);
    let new_sha256 = submission.new_sha256.to_owned();
    let (before, proposal, content) = match submission.edit {
        SourceEdit::Create { content } => {
            let (_, parent) = files.absent(&target).ok()?;
            (Before::Create { parent }, FileProposal::Create { path, content: content.to_owned(), sha256: new_sha256.clone() },
                content.to_owned())
        }
        SourceEdit::Patch { old_text, new_text, old_sha256 } => {
            let patch = preview(files, &target, &path, old_text, new_text, old_sha256).ok()?;
            if patch.before.content == patch.content {
                return None;
            }
            let before = Before::Patch { snapshot: patch.before, old_sha256: old_sha256.to_owned() };
            let proposal = FileProposal::Edit {
                path, old_sha256: old_sha256.to_owned(), new_sha256: new_sha256.clone(), diff: patch.diff,
            };
            (before, proposal, patch.content)
        }
    };
    if content.contains('\0') || digest(&content) != new_sha256 {
        return None;
    }
    Some(Prepared { target, before, proposal, content, new_sha256 })
}

fn digest(content: &str) -> String { hex_digest(&Sha256::digest(content.as_bytes())) }

fn correlate(mut reply: Value, id: &str) -> Value {
    reply["request_id"] = json!(id);
    reply["auto_retry"] = json!(false);
    reply
}

fn missing(id: &str) -> Value { correlate(json!({"status":"UNKNOWN"}), id) }

fn unavailable(id: &str) -> Value { source_error("UNAVAILABLE", "ProtectedBrokerUnavailable", Some(id)) }

fn verified(operation: &str, sha256: &str) -> Value {
    json!({"status":"VERIFIED_LOCAL_DEV","operation":operation,"sha256":sha256})
}

#[cfg(test)]
#[path = "source_review_tests.rs"]
mod tests;
