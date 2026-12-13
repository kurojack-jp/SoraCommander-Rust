use std::{
    collections::HashSet,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
    thread,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity::{ActivityStore, ObservationError, Record},
    broker_policy::BrokerPolicy,
    broker_server::ReviewBinding,
    broker_wire::{file_intent_digest, write_string},
    owner_review::{DialogSlot, FileProposal, FileReview, OwnerReview, random_review_id},
    read_files::{
        DosPath, MAX_READ_BYTES, hex_digest,
        broker_file_boundary::{ReplaceFailure, TextReplacement, TextSnapshot, WritePath},
        edit_preview::{canonical, edit_value, source_path},
    },
};

use super::{Files, patch::TextFiles, timed_out};

const MAX_RESULTS: usize = 256;
// Python's disposable create pilot admits only a complete JSON-escaped review.
const MAX_CREATE_REVIEW: usize = 32_768;

pub(crate) struct Pilot {
    root: DosPath,
    create_enabled: bool,
    review: Arc<OwnerReview>,
    activity: Arc<ActivityStore>,
    state: Mutex<State>,
    drain_result: Mutex<Result<(), ()>>,
    #[cfg(test)]
    fail_start: bool,
}

#[derive(Default)]
struct State {
    closed: bool,
    active: Option<String>,
    worker: Option<thread::JoinHandle<()>>,
    results: Vec<Entry>,
}

impl State {
    fn admission_refusal(&self, request_id: &str, intent: &str) -> Option<Value> {
        let original = if let Some(entry) = self.results.iter().find(|entry| entry.request_id == request_id) {
            if entry.intent != intent {
                return Some(json!({"status":"ERROR","error":"RequestIntentMismatch",
                    "request_id":request_id,"auto_retry":false}));
            }
            Some(entry)
        } else {
            self.results.iter().find(|entry| entry.intent == intent)
        };
        if let Some(entry) = original {
            return Some(json!({"status":"DUPLICATE","request_id":request_id,"pending_id":entry.id,
                "original_status":entry.state,"auto_retry":false}));
        }
        (self.results.len() >= MAX_RESULTS).then(||
            json!({"status":"UNAVAILABLE","error":"ReviewCapacityExhausted","auto_retry":false}))
    }
}

struct Entry {
    id: String,
    request_id: String,
    intent: String,
    create: bool,
    state: &'static str,
    reply: Value,
}

pub(crate) struct Request<'a> {
    pub request_id: &'a str,
    pub path: &'a str,
    pub content: &'a str,
    pub expected: Option<&'a str>,
}

pub(crate) fn refused(create: bool) -> Value {
    error(if create { "CREATE_REJECTED" } else { "EDIT_REJECTED" })
}

fn error(code: &'static str) -> Value { json!({"status":"ERROR","error":code}) }

impl Pilot {
    pub(crate) fn new(root: DosPath, create_enabled: bool, review: Arc<OwnerReview>, activity: Arc<ActivityStore>) -> Self {
        Self {
            root, create_enabled, review, activity, state: Mutex::default(), drain_result: Mutex::new(Ok(())),
            #[cfg(test)]
            fail_start: false,
        }
    }

    pub(crate) fn request_with_policy(self: &Arc<Self>, policy: Arc<BrokerPolicy>, request: Request<'_>) -> Result<Value, ()> {
        self.request(policy, BrokerPolicy::roots, request)
    }

    pub(super) fn request<S, F>(
        self: &Arc<Self>, source: Arc<S>, files: fn(&S) -> &F, request: Request<'_>,
    ) -> Result<Value, ()>
    where S: Send + Sync + 'static, F: Files + TextFiles + 'static, F::Identity: Send + 'static, F::Version: Send + 'static,
    {
        let create = request.expected.is_none();
        if (create && !self.create_enabled) || request.content.len() > MAX_READ_BYTES
            || !self.disposable_target(request.path, create)
        {
            return Ok(refused(create));
        }
        let (Ok(target), Ok(path)) = (WritePath::parse(request.path), source_path(request.path)) else {
            return Ok(refused(create));
        };
        let path = canonical(&path);
        let intent = file_intent_digest(&path, request.expected, request.content);
        if let Some(reply) = self.state.lock().map_err(|_| ())?.admission_refusal(request.request_id, &intent) {
            return Ok(reply);
        }
        let prepared = prepare(files(&source), &target, &path, request.content, request.expected);
        // Another request may have been admitted during preview. Resolve duplicates
        // before applying any preview result or reserving the review slot.
        let mut state = self.state.lock().map_err(|_| ())?;
        if let Some(reply) = state.admission_refusal(request.request_id, &intent) {
            return Ok(reply);
        }
        let reviewed = match prepared {
            Ok(prepared) => prepared,
            Err(PreviewError::Stale) => return Ok(error("STALE_SHA256")),
            Err(PreviewError::Refused) => return Ok(refused(create)),
        };
        if let (Some(expected), Version::Edit { before, .. }) = (request.expected, &reviewed.version) {
            if before.content == request.content {
                return Ok(json!({"status":"UNCHANGED","old_sha256":expected}));
            }
        }
        if state.closed || state.active.is_some() {
            return Ok(json!({"status":"BUSY"}));
        }
        let Ok(slot) = self.review.reserve_dialog() else { return Ok(json!({"status":"BUSY"})) };
        let Ok(id) = random_review_id::<16>() else { return Ok(error("ReviewStartFailed")) };
        if state.results.iter().any(|entry| entry.id == id) {
            return Ok(error("ReviewStartFailed"));
        }
        let binding = self.review.offer_binding();

        let mut pending = json!({"status":"PENDING","target":path,"old_sha256":request.expected,
            "new_sha256":reviewed.sha256,"request_id":request.request_id});
        let mut reply = json!({"status":"REVIEW","pending_id":id,"new_sha256":reviewed.sha256,"request_id":request.request_id});
        if let Some(expected) = request.expected {
            reply["old_sha256"] = json!(expected);
        } else {
            pending["operation"] = json!("create");
        }
        state.active = Some(id.clone());
        state.results.push(Entry {
            id: id.clone(), request_id: request.request_id.to_owned(), intent, create, state: "PENDING", reply: pending,
        });
        self.activity.publish(Record::edit(&id, create, "PENDING"));

        let pilot = Arc::clone(self);
        let worker_id = id.clone();
        let content = request.content.to_owned();
        let expected = request.expected.map(str::to_owned);
        let worker = self.launch(move || {
            let active = || pilot.pending(&worker_id);
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let job = Job { target: &target, path: &path, content: &content, expected: expected.as_deref() };
                execute(files(&source), &pilot.review, slot, binding, active, job, reviewed)
            })).unwrap_or(Outcome::Error("WriteOutcomeUnknown", false));
            pilot.finish(&worker_id, outcome);
        });
        let Some(worker) = worker else {
            let entry = state.results.last_mut().ok_or(())?;
            let failure = error("ReviewStartFailed");
            entry.state = "ERROR";
            entry.reply = failure.clone();
            entry.reply["request_id"] = json!(entry.request_id);
            self.activity.publish(Record::edit(&id, create, "ERROR"));
            state.active = None;
            return Ok(failure);
        };
        // A previous worker could release admission only after finishing its
        // effect, verification and result publication under this state lock.
        state.worker = Some(worker);
        Ok(reply)
    }

    fn launch(&self, worker: impl FnOnce() + Send + 'static) -> Option<thread::JoinHandle<()>> {
        #[cfg(test)]
        if self.fail_start { return None; }
        thread::Builder::new().name("sora-text-pilot".into()).spawn(worker).ok()
    }

    #[cfg(test)]
    pub(super) fn with_start_failure(mut self) -> Self {
        self.fail_start = true;
        self
    }

    fn disposable_target(&self, path: &str, create: bool) -> bool {
        let Ok(mut parent) = DosPath::parse(path) else { return false };
        let Some(leaf) = parent.parts.pop() else { return false };
        if parent == self.root {
            let label = leaf.strip_prefix("owner-edit-pilot-").and_then(|name| name.strip_suffix(".txt"));
            return label.is_some_and(|label| !create || !label.is_empty()
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')));
        }
        !create && leaf == "counter.py" && parent.parts.pop().as_deref() == Some("edit-e2e") && parent == self.root
    }

    fn pending(&self, id: &str) -> bool {
        self.state.lock().is_ok_and(|state| !state.closed && state.active.as_deref() == Some(id)
            && state.results.iter().any(|entry| entry.id == id && entry.state == "PENDING"))
    }

    pub(crate) fn retire(&self) {
        let mut state = self.state.lock();
        if let Ok(state) = &mut state {
            state.closed = true;
        }
        self.review.shutdown_handle().request();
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
        // The worker may already have passed the final write gate. Let it
        // finish verification and publish the result before releasing the lease.
        if let Some(worker) = worker {
            *result = result.and(worker.join().map_err(|_| ()));
        }
        *result
    }

    fn finish(&self, id: &str, outcome: Outcome) {
        let Ok(mut state) = self.state.lock() else { self.activity.invalidate(); return };
        if state.active.as_deref() != Some(id) {
            self.activity.invalidate();
            return;
        }
        let Some(entry) = state.results.iter_mut().find(|entry| entry.id == id && entry.state == "PENDING") else {
            self.activity.invalidate();
            return;
        };
        let (status, mut reply, hold) = outcome.reply();
        reply["pending_id"] = json!(id);
        reply["request_id"] = json!(entry.request_id);
        entry.state = status;
        entry.reply = reply;
        self.activity.publish(Record::edit(id, entry.create, status));
        if !hold {
            state.active = None;
        }
    }

    pub(crate) fn status(&self, id: &str) -> Result<Value, ()> {
        if id.len() != 32 { return Ok(error("InvalidPendingId")); }
        let state = self.state.lock().map_err(|_| ())?;
        Ok(state.results.iter().find(|entry| entry.id == id)
            .map_or_else(|| json!({"status":"UNKNOWN"}), |entry| entry.reply.clone()))
    }

    /// Look up by request ID. The reply always carries the pending ID, so a
    /// caller that lost the admission reply can recover it.
    pub(crate) fn request_status(&self, id: &str) -> Result<Value, ()> {
        let state = self.state.lock().map_err(|_| ())?;
        Ok(state.results.iter().find(|entry| entry.request_id == id).map_or_else(|| json!({"status":"UNKNOWN"}), |entry| {
            let mut reply = entry.reply.clone();
            reply["pending_id"] = json!(entry.id);
            reply
        }))
    }

    pub(crate) fn activity_snapshot(&self, identities: &HashSet<String>) -> Result<Vec<Record>, ObservationError> {
        let state = self.state.lock().map_err(|_| ObservationError::Unavailable)?;
        Ok(state.results.iter().filter(|entry| identities.contains(&entry.id))
            .map(|entry| Record::edit(&entry.id, entry.create, entry.state)).collect())
    }
}

#[derive(PartialEq, Eq)]
struct Prepared<I, V> {
    version: Version<I, V>,
    sha256: String,
}

#[derive(PartialEq, Eq)]
enum Version<I, V> {
    Create { parent: I },
    Edit { before: TextSnapshot<V>, diff: String },
}

enum PreviewError { Refused, Stale }

fn prepare<F: Files + TextFiles>(
    files: &F, target: &WritePath, path: &str, content: &str, expected: Option<&str>,
) -> Result<Prepared<F::Identity, F::Version>, PreviewError> {
    match expected {
        None => {
            let mut escaped = String::new();
            write_string(&mut escaped, content);
            if escaped.len() > MAX_CREATE_REVIEW {
                return Err(PreviewError::Refused);
            }
            let (_, parent) = files.absent(target).map_err(|_| PreviewError::Refused)?;
            Ok(Prepared { version: Version::Create { parent }, sha256: hex_digest(&Sha256::digest(content.as_bytes())) })
        }
        Some(expected) => {
            let before = files.snapshot_text(target).map_err(|_| PreviewError::Refused)?;
            if hex_digest(&Sha256::digest(before.content.as_bytes())) != expected {
                return Err(PreviewError::Stale);
            }
            let preview = edit_value(path, &before.content, content, expected).map_err(|_| PreviewError::Refused)?;
            if preview["diff_truncated"] != false {
                return Err(PreviewError::Refused);
            }
            let sha256 = preview["new_sha256"].as_str().ok_or(PreviewError::Refused)?.into();
            let diff = preview["diff"].as_str().ok_or(PreviewError::Refused)?.into();
            Ok(Prepared { version: Version::Edit { before, diff }, sha256 })
        }
    }
}

struct Job<'a> {
    target: &'a WritePath,
    path: &'a str,
    content: &'a str,
    expected: Option<&'a str>,
}

fn execute<F: Files + TextFiles>(
    files: &F, review: &OwnerReview, slot: DialogSlot, binding: Option<ReviewBinding>, active: impl Fn() -> bool,
    job: Job<'_>, reviewed: Prepared<F::Identity, F::Version>,
) -> Outcome {
    let Job { target, path, content, expected } = job;
    let same_preview = || matches!(prepare(files, target, path, content, expected), Ok(current) if current == reviewed);
    if !active() || !same_preview() {
        return Outcome::Error("WriteNotStarted", true);
    }
    let proposal = match (&reviewed.version, expected) {
        (Version::Create { .. }, None) => FileProposal::Create {
            path: path.into(), content: content.into(), sha256: reviewed.sha256.clone(),
        },
        (Version::Edit { diff, .. }, Some(old)) => FileProposal::Edit {
            path: path.into(), old_sha256: old.into(), new_sha256: reviewed.sha256.clone(), diff: diff.clone(),
        },
        _ => return Outcome::Error("ReviewBindingMismatch", true),
    };
    let approval = match review.review_reserved_file(slot, proposal, binding) {
        Ok(FileReview::Approved(approval)) => approval,
        Ok(FileReview::Denied) => return Outcome::Denied,
        Ok(FileReview::Expired) => return Outcome::TimedOut("EXPIRED"),
        Ok(FileReview::Closed) => return Outcome::TimedOut("CLOSED"),
        Err(_) => return Outcome::Error("ReviewUnavailable", true),
    };
    let current = || active() && review.file_approval_current(&approval);
    if !current() || !same_preview() {
        return Outcome::Error("WriteNotStarted", true);
    }
    match (&reviewed.version, expected) {
        (Version::Create { parent }, None) => {
            let Ok((held, identity)) = files.absent(target) else { return Outcome::Error("WriteNotStarted", true) };
            if &identity != parent || !current() {
                return Outcome::Error("WriteNotStarted", true);
            }
            match files.create_file(&held, content.as_bytes(), &reviewed.sha256) {
                Ok(()) => Outcome::Success("CREATED_LOCAL_DEV", reviewed.sha256),
                Err(_) => Outcome::Error("WriteOutcomeUnknown", false),
            }
        }
        (Version::Edit { before, .. }, Some(old)) => {
            let replacement = TextReplacement { content: content.as_bytes(), old_sha256: old, new_sha256: &reviewed.sha256 };
            if !current() {
                return Outcome::Error("WriteNotStarted", true);
            }
            match files.replace_text(target, &before.version, &replacement, current) {
                Ok(()) => Outcome::Success("REPLACED_LOCAL_DEV", reviewed.sha256),
                Err(ReplaceFailure::NotStarted) => Outcome::Error("WriteNotStarted", true),
                Err(ReplaceFailure::OutcomeUnknown) => Outcome::Error("WriteOutcomeUnknown", false),
                Err(ReplaceFailure::VerificationFailed) => Outcome::Error("PostWriteVerificationFailed", false),
            }
        }
        _ => Outcome::Error("ReviewBindingMismatch", true),
    }
}

enum Outcome {
    Denied,
    TimedOut(&'static str),
    Success(&'static str, String),
    Error(&'static str, bool),
}

impl Outcome {
    fn reply(self) -> (&'static str, Value, bool) {
        match self {
            Self::Denied => ("DENIED", json!({"status":"DENIED"}), false),
            Self::TimedOut(reason) => ("TIMED_OUT", timed_out(reason), false),
            Self::Success(status, sha256) => (status, json!({"status":status,"sha256":sha256}), false),
            Self::Error(code, not_started) => {
                let mut reply = json!({"status":"ERROR","error":code,"recovery":"MANUAL_REVIEW_REQUIRED",
                    "auto_retry":false,"auto_rollback":false});
                if not_started {
                    reply["write_outcome"] = json!("NOT_STARTED");
                }
                ("ERROR", reply, true)
            }
        }
    }
}
