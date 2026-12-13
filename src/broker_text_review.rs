//! Offline DEV text-review requests. These plans have no transport or writer.
use super::{ExchangeError, InvalidCall, MAX_REPLY, Observation, PreparedCall, ReadCall, VERSION, encode_frame,
    file_intent_digest, lower_hex_id, write_string};
use crate::read_files::{FullAccessRoots, hex_digest, edit_preview::{canonical, source_path}};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{future::Future, time::Duration};
use tokio::time::Instant;

const MAX_CONTENT_BYTES: usize = 65_536;
const MAX_REVIEW_BYTES: usize = 32_768;

pub const MAX_SOURCE_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SourceAction {
    Create,
    Patch,
    Status,
    Cancel,
}

#[derive(Clone, Copy)]
pub(crate) enum SourceEdit<'a> {
    Create { content: &'a str },
    Patch { old_text: &'a str, new_text: &'a str, old_sha256: &'a str },
}

#[derive(Clone, Copy)]
pub(crate) struct SourceSubmission<'a> {
    pub(crate) path: &'a str,
    pub(crate) new_sha256: &'a str,
    pub(crate) edit: SourceEdit<'a>,
}

impl SourceAction {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Create => "request_source_create",
            Self::Patch => "request_source_patch",
            Self::Status => "source_review_status",
            Self::Cancel => "cancel_source_review",
        }
    }

    pub const fn is_effect(self) -> bool { !matches!(self, Self::Status) }

    pub(crate) const fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Create => &["path", "content", "expected_new_sha256", "request_id"],
            Self::Patch => &["path", "old_text", "new_text", "expected_sha256", "expected_new_sha256", "request_id"],
            Self::Status | Self::Cancel => &["request_id"],
        }
    }

    pub(crate) fn accepts(self, args: &Map<String, Value>) -> bool {
        args.len() == self.fields().len() && self.fields().iter().all(|key| {
            string(args, key).is_some_and(|value| match *key {
                "expected_sha256" | "expected_new_sha256" => lower_hex_id(value, 64),
                "request_id" => lower_hex_id(value, 32),
                "path" => !value.is_empty() && !value.contains('\0'),
                "old_text" => !value.is_empty() && value.len() <= MAX_SOURCE_BYTES,
                _ => value.len() <= MAX_SOURCE_BYTES,
            })
        })
    }

    pub(crate) fn submission(self, args: &Map<String, Value>) -> Option<SourceSubmission<'_>> {
        let edit = match self {
            Self::Create => SourceEdit::Create { content: string(args, "content")? },
            Self::Patch => SourceEdit::Patch {
                old_text: string(args, "old_text")?,
                new_text: string(args, "new_text")?,
                old_sha256: string(args, "expected_sha256")?,
            },
            Self::Status | Self::Cancel => return None,
        };
        Some(SourceSubmission {
            path: string(args, "path")?, new_sha256: string(args, "expected_new_sha256")?, edit,
        })
    }
}

pub fn source_error(status: &str, error: &str, request_id: Option<&str>) -> Value {
    let mut reply = json!({"status":status,"error":error,"auto_retry":false});
    if let Some(request_id) = request_id.filter(|id| lower_hex_id(id, 32)) {
        reply["request_id"] = json!(request_id);
    }
    if status == "OUTCOME_UNKNOWN" {
        reply["outcome"] = json!("UNKNOWN");
    }
    reply
}

pub struct SourcePlan {
    action: SourceAction,
    call_id: String,
    arguments: Map<String, Value>,
    frame: Vec<u8>,
}

impl SourcePlan {
    pub fn new(action: SourceAction, call_id: String, arguments: Map<String, Value>) -> Result<Self, Value> {
        let id = string(&arguments, "request_id");
        if !action.accepts(&arguments) || !lower_hex_id(&call_id, 32) {
            return Err(source_error("DENIED", "InvalidBrokerArguments", id));
        }
        let frame = encode_frame(&json!({
            "v":VERSION,"action":action.name(),"call_id":call_id,"arguments":arguments,
        }), MAX_REPLY).map_err(|_| source_error("DENIED", "InvalidBrokerArguments", id))?;
        Ok(Self { action, call_id, arguments, frame })
    }

    pub fn frame(&self) -> &[u8] { &self.frame }

    pub fn is_effect(&self) -> bool { self.action.is_effect() }

    pub fn finish(&self, reply: Result<&[u8], ExchangeError>) -> Value {
        let request_id = string(&self.arguments, "request_id").expect("validated request ID");
        let before_send = matches!(reply, Err(ExchangeError::BeforeSend));
        let result = reply.ok().and_then(|frame| PreparedCall::reply_for(
            frame, self.action.name(), &self.call_id, "request_id", request_id,
        )).filter(|result| valid_source_reply(self.action, &self.arguments, result));
        if let Some(result) = result {
            return Value::Object(result);
        }
        if !self.is_effect() || before_send {
            source_error("UNAVAILABLE", "ProtectedBrokerUnavailable", Some(request_id))
        } else {
            source_error("OUTCOME_UNKNOWN", "BrokerReplyUnconfirmed", Some(request_id))
        }
    }
}

pub(crate) fn valid_source_reply(action: SourceAction, args: &Map<String, Value>, result: &Map<String, Value>) -> bool {
    let field = |key| string(result, key);
    if result.get("auto_retry") != Some(&Value::Bool(false))
        || field("request_id").is_none_or(|id| !lower_hex_id(id, 32) || Some(id) != string(args, "request_id"))
    {
        return false;
    }
    let pending = result.contains_key("pending_id");
    if pending && !field("pending_id").is_some_and(|id| lower_hex_id(id, 32)) {
        return false;
    }
    let base = 3 + usize::from(pending);
    let exact = |additional| result.len() == base + additional;
    let submission = action.submission(args);
    let hash = |key| field(key).is_some_and(|value| lower_hex_id(value, 64));
    let not_started = field("outcome") == Some("NOT_STARTED");
    match (field("status"), field("error")) {
        (Some("REVIEW"), None) => {
            let patch = result.contains_key("old_sha256");
            pending && exact(1 + usize::from(patch)) && hash("new_sha256") && (!patch || hash("old_sha256"))
                && submission.is_none_or(|submitted| field("new_sha256") == Some(submitted.new_sha256)
                    && match submitted.edit {
                        SourceEdit::Create { .. } => !patch,
                        SourceEdit::Patch { old_sha256, .. } => field("old_sha256") == Some(old_sha256),
                    })
        }
        (Some("VERIFIED_LOCAL_DEV"), None) => pending && exact(2) && hash("sha256")
            && matches!(field("operation"), Some("create" | "patch"))
            && submission.is_none_or(|submitted| {
                field("sha256") == Some(submitted.new_sha256)
                    && field("operation") == Some(match submitted.edit {
                        SourceEdit::Create { .. } => "create",
                        SourceEdit::Patch { .. } => "patch",
                    })
            }),
        (Some("UNKNOWN"), None) => !pending && exact(0) && submission.is_none(),
        (Some("BUSY"), None) => !pending && exact(1) && submission.is_some() && not_started,
        (Some("CANCELLED" | "DENIED"), None) => pending && exact(1) && not_started,
        (Some("DENIED"), Some("RequestConflict" | "ReviewAdmissionStoppedOrFull")) => {
            !pending && exact(1) && submission.is_some()
        }
        (Some("DENIED"), Some("ActionNotAllowed" | "DuplicateBrokerCall" | "BrokerCallGuardFull")) => {
            !pending && exact(1)
        }
        (Some("REJECTED"), Some("DevOperationFailed")) => exact(3) && not_started
            && result.get("retry_allowed") == Some(&Value::Bool(false)) && (pending || submission.is_some()),
        (Some("TIMED_OUT"), None) => pending && exact(5) && field("stage") == Some("FILE_GUI")
            && super::timeout_proven(result),
        (Some("UNAVAILABLE"), Some("ProtectedBrokerUnavailable")) => exact(1),
        (Some("ERROR"), Some("ReviewUnavailable" | "ReviewStartFailed")) => pending && exact(3)
            && field("write_outcome") == Some("NOT_STARTED") && field("required_action") == Some("REPORT_AND_WAIT"),
        (Some("OUTCOME_UNKNOWN"), Some("DevOperationFailed")) => pending && exact(3)
            && field("outcome") == Some("UNKNOWN") && result.get("retry_allowed") == Some(&Value::Bool(false)),
        (Some("OUTCOME_UNKNOWN"), Some("BrokerBackendFailed" | "BrokerBackendReplyInvalid" | "BrokerReplyTooLarge")) => {
            !pending && exact(2) && field("outcome") == Some("UNKNOWN") && action.is_effect()
        }
        _ => false,
    }
}

struct TextReviewPlan<'a> {
    message: PreparedCall<'a>,
    expected_sha256: String,
    original_sha256: Option<String>,
}

pub struct TextCreatePlan<'a>(TextReviewPlan<'a>);
pub struct TextEditPlan<'a>(TextReviewPlan<'a>);

pub enum TextEditPreparation<'a> {
    Unchanged { old_sha256: String },
    Review(TextEditPlan<'a>),
}

pub enum TextReviewOutcome {
    Pending(PendingTextReview),
    Terminal(Value),
}

pub struct PendingTextReview {
    id: String,
    result: Value,
    live: Option<LiveReview>,
}

struct LiveReview {
    request_id: String,
    success: &'static str,
    sha256: String,
}

impl TextReviewOutcome {
    pub fn into_value(self) -> Value {
        match self {
            Self::Pending(review) => review.result,
            Self::Terminal(result) => result,
        }
    }
}

impl PendingTextReview {
    /// Consume one observation of this existing review. Only a PENDING reply
    /// permits the same typed state to continue. The callback receives a read.
    pub fn observe_once(
        mut self, call_id: &str, exchange: impl FnOnce(PreparedCall<'_>) -> Observation,
    ) -> Result<TextReviewOutcome, InvalidCall> {
        let call = PreparedCall::new(call_id, ReadCall::EditReviewStatus(&self.id))?;
        let observation = exchange(call);
        if self.live.is_some() {
            return Ok(self.finish_live_observation(observation));
        }
        let output = match observation {
            Observation::Reply(result) => Value::Object(result),
            Observation::Unavailable => json!({
                "status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","auto_retry":false,
            }),
            Observation::OutcomeUnknown => json!({
                "status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","auto_retry":false,
            }),
        };
        let mut output = output;
        output["pending_id"] = json!(&self.id);
        if output["status"] == "PENDING" {
            self.result = output;
            Ok(TextReviewOutcome::Pending(self))
        } else {
            Ok(TextReviewOutcome::Terminal(output))
        }
    }
}

pub fn check_live_root(roots: &FullAccessRoots, root: &str) -> Result<(), &'static str> {
    roots.check_cwd(root)
}

fn check_create(roots: &FullAccessRoots, root: &str, path: &str, content: &str) -> Result<(), &'static str> {
    if content.len() > MAX_CONTENT_BYTES {
        return Err("InvalidCreateRequest");
    }
    let mut review = String::new();
    write_string(&mut review, content);
    if review.len() > MAX_REVIEW_BYTES {
        return Err("IncompleteCreateReview");
    }
    roots.check_disposable_text_create(path, root)
}

fn check_edit(
    roots: &FullAccessRoots, root: &str, path: &str, content: &str, expected: &str,
) -> Result<Option<String>, &'static str> {
    if !lower_hex_id(expected, 64) || content.len() > MAX_CONTENT_BYTES {
        return Err("InvalidEditRequest");
    }
    let preview = roots.preview_disposable_text_edit(path, root, content, expected)?;
    if preview["diff_truncated"].as_bool() != Some(false) {
        return Err("IncompleteEditReview");
    }
    match preview["changed"].as_bool() {
        Some(false) => Ok(None),
        Some(true) => preview["new_sha256"].as_str().map(|sha| Some(sha.to_owned())).ok_or("InvalidEditPreview"),
        None => Err("InvalidEditPreview"),
    }
}

impl<'a> TextCreatePlan<'a> {
    /// The review root must be configured independently from the request.
    /// The backend still has to revalidate the target and display Owner review.
    pub fn prepare(
        roots: &FullAccessRoots, disposable_root: &str, call_id: &'a str,
        path: &str, content: &str,
    ) -> Result<Self, &'static str> {
        if !lower_hex_id(call_id, 32) {
            return Err("InvalidCreateRequest");
        }
        check_create(roots, disposable_root, path, content)?;
        let expected = hex_digest(&Sha256::digest(content.as_bytes()));
        TextReviewPlan::new("request_text_create", call_id,
            json!({"path":path,"content":content,"request_id":call_id}), expected, None).map(Self)
    }

    pub fn frame(&self) -> &[u8] {
        &self.0.message.frame
    }

    pub fn finish(self, reply: Result<&[u8], ExchangeError>) -> Value {
        self.finish_for_wait(reply).into_value()
    }

    pub fn finish_for_wait(self, reply: Result<&[u8], ExchangeError>) -> TextReviewOutcome {
        self.0.finish_for_wait(reply)
    }
}

impl<'a> TextEditPlan<'a> {
    pub fn prepare(
        roots: &FullAccessRoots, disposable_root: &str, call_id: &'a str,
        path: &str, content: &str, expected_sha256: &str,
    ) -> Result<TextEditPreparation<'a>, &'static str> {
        if !lower_hex_id(call_id, 32) {
            return Err("InvalidEditRequest");
        }
        let Some(expected) = check_edit(roots, disposable_root, path, content, expected_sha256)? else {
            return Ok(TextEditPreparation::Unchanged { old_sha256: expected_sha256.to_owned() });
        };
        let arguments = json!({"path":path,"content":content,"expected_sha256":expected_sha256,"request_id":call_id});
        let plan = TextReviewPlan::new("request_text_edit", call_id, arguments,
            expected, Some(expected_sha256.to_owned()))?;
        Ok(TextEditPreparation::Review(Self(plan)))
    }

    pub fn frame(&self) -> &[u8] {
        &self.0.message.frame
    }

    pub fn finish(self, reply: Result<&[u8], ExchangeError>) -> Value {
        self.finish_for_wait(reply).into_value()
    }

    pub fn finish_for_wait(self, reply: Result<&[u8], ExchangeError>) -> TextReviewOutcome {
        self.0.finish_for_wait(reply)
    }
}

impl<'a> TextReviewPlan<'a> {
    fn new(
        action: &'static str, call_id: &'a str, arguments: Value,
        expected_sha256: String, original_sha256: Option<String>,
    ) -> Result<Self, &'static str> {
        let frame = text_frame(action, call_id, arguments)?;
        let message = PreparedCall { action, call_id, field: "call_id", original_id: call_id, frame };
        Ok(Self { message, expected_sha256, original_sha256 })
    }

    // REVIEW binds an Owner decision in progress, never completion of a write.
    fn finish_for_wait(self, reply: Result<&[u8], ExchangeError>) -> TextReviewOutcome {
        if let Err(ExchangeError::BeforeSend) = reply {
            return TextReviewOutcome::Terminal(json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","auto_retry":false}));
        }
        if let Some(result) = reply.ok().and_then(|frame| self.message.observe_reply(frame)) {
            match result.get("status").and_then(Value::as_str) {
                Some("BUSY") if result.len() == 1 => return TextReviewOutcome::Terminal(json!({"status":"BUSY","auto_retry":false})),
                Some("UNCHANGED") if result.len() == 2 && self.original_sha256.is_some()
                    && result.get("old_sha256").and_then(Value::as_str) == self.original_sha256.as_deref() =>
                    return TextReviewOutcome::Terminal(Value::Object(result)),
                Some("REVIEW") if result.len() == 3 + usize::from(self.original_sha256.is_some())
                    && result.get("new_sha256").and_then(Value::as_str) == Some(&self.expected_sha256)
                    && result.get("old_sha256").and_then(Value::as_str) == self.original_sha256.as_deref() => {
                    if let Some(id) = result.get("pending_id").and_then(Value::as_str)
                        .filter(|id| lower_hex_id(id, 32))
                    {
                        return TextReviewOutcome::Pending(PendingTextReview {
                            id: id.to_owned(), result: Value::Object(result), live: None,
                        });
                    }
                }
                _ => {}
            }
        }
        TextReviewOutcome::Terminal(json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
               "call_id":self.message.call_id,"auto_retry":false}))
    }
}

fn text_frame(action: &str, call_id: &str, arguments: Value) -> Result<Vec<u8>, &'static str> {
    encode_frame(&json!({
        "v":VERSION,"action":action,"call_id":call_id,"arguments":arguments,
    }), MAX_REPLY).map_err(|_| "InvalidTextReviewFrame")
}

pub enum LiveTextPreparation {
    Unchanged,
    Review(LiveTextPlan),
}

/// A text submission with checked local scope. No transport is used during preparation.
pub struct LiveTextPlan {
    action: &'static str,
    call_id: String,
    request_id: String,
    intent: String,
    frame: Vec<u8>,
    new_sha256: String,
    old_sha256: Option<String>,
}

impl LiveTextPlan {
    pub fn prepare(
        roots: &FullAccessRoots, root: &str, call_id: &str, request_id: &str,
        path: &str, content: &str, expected: Option<&str>,
    ) -> Result<LiveTextPreparation, &'static str> {
        let new_sha256 = if let Some(expected) = expected {
            let Some(new_sha256) = check_edit(roots, root, path, content, expected)? else {
                return Ok(LiveTextPreparation::Unchanged);
            };
            new_sha256
        } else {
            check_create(roots, root, path, content)?;
            hex_digest(&Sha256::digest(content.as_bytes()))
        };
        Self::checked(call_id, request_id, path, content, expected, new_sha256).map(LiveTextPreparation::Review)
    }

    fn checked(
        call_id: &str, request_id: &str, path: &str, content: &str,
        expected: Option<&str>, new_sha256: String,
    ) -> Result<Self, &'static str> {
        if !lower_hex_id(call_id, 32) || !lower_hex_id(request_id, 32) {
            return Err("InvalidTextReviewFrame");
        }
        let path = canonical(&source_path(path)?);
        let intent = file_intent_digest(&path, expected, content);
        let mut arguments = json!({"path":path,"content":content,"request_id":request_id});
        let action = if let Some(expected) = expected {
            arguments["expected_sha256"] = json!(expected);
            "request_text_edit"
        } else {
            "request_text_create"
        };
        Ok(Self {
            action, call_id: call_id.to_owned(), request_id: request_id.to_owned(), intent,
            frame: text_frame(action, call_id, arguments)?, new_sha256, old_sha256: expected.map(str::to_owned),
        })
    }

    pub fn frame(&self) -> &[u8] { &self.frame }
    pub fn intent(&self) -> &str { &self.intent }

    pub fn finish(self, reply: Result<&[u8], ExchangeError>) -> TextReviewOutcome {
        let mut result = match reply {
            Err(ExchangeError::BeforeSend) => json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable"}),
            other => other.ok().and_then(|frame| PreparedCall::reply_for(
                frame, self.action, &self.call_id, "request_id", &self.request_id,
            )).filter(|result| self.valid_submission_reply(result)).map(Value::Object)
                .unwrap_or_else(|| json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","call_id":self.call_id})),
        };
        result["request_id"] = json!(&self.request_id);
        result["auto_retry"] = json!(false);
        if result["status"] == "REVIEW" {
            let id = result["pending_id"].as_str().expect("verified pending ID").to_owned();
            let success = if self.old_sha256.is_some() { "REPLACED_LOCAL_DEV" } else { "CREATED_LOCAL_DEV" };
            return TextReviewOutcome::Pending(PendingTextReview {
                id, result, live: Some(LiveReview { request_id: self.request_id, success, sha256: self.new_sha256 }),
            });
        }
        TextReviewOutcome::Terminal(result)
    }

    fn valid_submission_reply(&self, result: &Map<String, Value>) -> bool {
        let status = string(result, "status");
        let error = string(result, "error");
        let edit = self.old_sha256.is_some();
        let correlated = string(result, "request_id") == Some(&self.request_id);
        let pending = string(result, "pending_id").is_some_and(|id| lower_hex_id(id, 32));
        let no_retry = result.get("auto_retry").and_then(Value::as_bool) == Some(false);
        match (status, error) {
            (Some("REVIEW"), None) => correlated && pending && result.len() == 4 + usize::from(edit)
                && string(result, "new_sha256") == Some(&self.new_sha256)
                && if edit { string(result, "old_sha256") == self.old_sha256.as_deref() }
                    else { !result.contains_key("old_sha256") },
            (Some("DUPLICATE"), None) => correlated && pending && no_retry && result.len() == 5
                && is_stored_status(string(result, "original_status")),
            (Some("ERROR"), Some("RequestIntentMismatch")) => correlated && no_retry && result.len() == 4,
            (Some("ERROR"), Some("CREATE_REJECTED")) => !edit && result.len() == 2,
            (Some("ERROR"), Some("EDIT_REJECTED" | "STALE_SHA256")) => edit && result.len() == 2,
            (Some("ERROR"), Some("ReviewStartFailed")) => result.len() == 2,
            (Some("UNAVAILABLE"), Some("ReviewCapacityExhausted")) => no_retry && result.len() == 3,
            (Some("BUSY"), None) => result.len() == 1,
            (Some("UNCHANGED"), None) => edit && result.len() == 2
                && string(result, "old_sha256") == self.old_sha256.as_deref(),
            _ => false,
        }
    }
}

#[cfg(test)]
pub(crate) fn synthetic_edit_plan(call_id: &str, request_id: &str) -> LiveTextPlan {
    LiveTextPlan::checked(call_id, request_id, r"D:\Synthetic\owner-edit-pilot-test.txt",
        "fixture\n", Some(&"1".repeat(64)), "2".repeat(64)).unwrap()
}

fn string<'a>(result: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    result.get(field).and_then(Value::as_str)
}

fn is_stored_status(status: Option<&str>) -> bool {
    matches!(status, Some("PENDING" | "DENIED" | "TIMED_OUT" | "ERROR" | "CREATED_LOCAL_DEV" | "REPLACED_LOCAL_DEV"))
}

pub fn valid_edit_request_status(result: &Map<String, Value>, request_id: &str) -> bool {
    if string(result, "status") == Some("UNKNOWN") {
        return result.len() == 1;
    }
    is_stored_status(string(result, "status"))
        && string(result, "request_id") == Some(request_id)
        && string(result, "pending_id").is_some_and(|id| lower_hex_id(id, 32))
}

impl PendingTextReview {
    pub fn pending_id(&self) -> &str { &self.id }

    fn outstanding(&self) -> Value {
        let live = self.live.as_ref().expect("live review required");
        json!({"status":"PENDING","pending_id":self.id,"request_id":live.request_id,"auto_retry":false})
    }

    fn status_unavailable(&self) -> Value {
        let live = self.live.as_ref().expect("live review required");
        json!({"status":"ERROR","error":"EditStatusUnavailable","pending_id":self.id,
            "request_id":live.request_id,"auto_retry":false})
    }

    pub async fn wait<F: Future<Output = Option<TextReviewOutcome>>>(
        mut self, wait: Duration, mut observe: impl FnMut(Self) -> F,
    ) -> Value {
        let deadline = Instant::now() + wait;
        loop {
            let failure = self.status_unavailable();
            self = match observe(self).await {
                Some(TextReviewOutcome::Pending(review)) => review,
                Some(TextReviewOutcome::Terminal(reply)) => return reply,
                None => return failure,
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { return self.outstanding(); }
            tokio::time::sleep(left.min(Duration::from_millis(100))).await;
        }
    }

    fn finish_live_observation(self, observation: Observation) -> TextReviewOutcome {
        let live = self.live.as_ref().expect("live review required");
        let Observation::Reply(result) = observation else {
            return TextReviewOutcome::Terminal(self.status_unavailable());
        };
        if string(&result, "request_id") != Some(&live.request_id)
            || result.get("pending_id").is_some_and(|id| id.as_str() != Some(&self.id))
        {
            return TextReviewOutcome::Terminal(self.status_unavailable());
        }
        let status = string(&result, "status");
        if status == Some("PENDING") {
            return TextReviewOutcome::Pending(self);
        }
        let started_failed = status == Some("ERROR") && string(&result, "error") == Some("ReviewStartFailed");
        let has_pending = result.contains_key("pending_id");
        let confirmed = if started_failed {
            result.len() == 3 + usize::from(has_pending)
        } else if !has_pending {
            false
        } else {
            match status {
                Some("DENIED") => result.len() == 3,
                Some("TIMED_OUT") => result.len() == 9 && super::timeout_proven(&result)
                    && string(&result, "stage") == Some("FILE_GUI"),
                Some("ERROR") => valid_worker_error(&result),
                Some(status) if status == live.success => result.len() == 4
                    && string(&result, "sha256") == Some(&live.sha256),
                _ => false,
            }
        };
        if !confirmed {
            return TextReviewOutcome::Terminal(self.status_unavailable());
        }
        let mut reply = Value::Object(result);
        reply["pending_id"] = json!(self.id);
        reply["auto_retry"] = json!(false);
        TextReviewOutcome::Terminal(reply)
    }
}

fn valid_worker_error(result: &Map<String, Value>) -> bool {
    if string(result, "recovery") != Some("MANUAL_REVIEW_REQUIRED")
        || result.get("auto_retry").and_then(Value::as_bool) != Some(false)
        || result.get("auto_rollback").and_then(Value::as_bool) != Some(false)
    {
        return false;
    }
    match string(result, "error") {
        Some("WriteNotStarted" | "ReviewBindingMismatch" | "ReviewUnavailable") =>
            result.len() == 8 && string(result, "write_outcome") == Some("NOT_STARTED"),
        Some("WriteOutcomeUnknown" | "PostWriteVerificationFailed") => result.len() == 7,
        _ => false,
    }
}


#[cfg(test)]
mod tests {
    use super::super::{MAX_REQUEST, decode_frame};
    use super::*;

    const CALL: &str = "00000000000000000000000000000001";
    const POLL: &str = "00000000000000000000000000000002";
    const NEXT_POLL: &str = "00000000000000000000000000000003";
    const PENDING: &str = "11111111111111111111111111111111";
    const REQUEST: &str = "22222222222222222222222222222222";
    const PATH: &str = r"D:\Synthetic\owner-edit-pilot-test.txt";
    const ALIAS: &str = "d:/SYNTHETIC/owner-edit-pilot-TEST.txt";
    const CONTENT: &str = "π\n";

    fn source_arguments(action: SourceAction) -> Map<String, Value> {
        let args = match action {
            SourceAction::Create => json!({"path":PATH,"content":"content","expected_new_sha256":"b".repeat(64),"request_id":REQUEST}),
            SourceAction::Patch => json!({"path":PATH,"old_text":"anchor","new_text":"content","expected_sha256":"a".repeat(64),
                "expected_new_sha256":"b".repeat(64),"request_id":REQUEST}),
            SourceAction::Status | SourceAction::Cancel => json!({"request_id":REQUEST}),
        };
        args.as_object().unwrap().clone()
    }

    #[test]
    fn source_review_plan_enforces_exact_types_and_per_field_utf8_limits() {
        for action in [SourceAction::Create, SourceAction::Patch, SourceAction::Status, SourceAction::Cancel] {
            let args = source_arguments(action);
            for key in action.fields() {
                let mut missing = args.clone();
                missing.remove(*key);
                assert!(SourcePlan::new(action, CALL.into(), missing).is_err());
                let mut wrong_type = args.clone();
                wrong_type.insert((*key).into(), json!(true));
                assert!(SourcePlan::new(action, CALL.into(), wrong_type).is_err());
            }
            let mut extra = args;
            extra.insert("approve".into(), json!("yes"));
            assert!(SourcePlan::new(action, CALL.into(), extra).is_err());
        }
        for (action, field) in [(SourceAction::Create, "content"),
            (SourceAction::Patch, "old_text"), (SourceAction::Patch, "new_text")]
        {
            let mut args = source_arguments(action);
            let text = "é".repeat(MAX_SOURCE_BYTES / 2);
            args.insert(field.into(), json!(text));
            let large = SourcePlan::new(action, CALL.into(), args.clone()).unwrap();
            assert!(large.frame().len() > MAX_REQUEST);
            assert_eq!(decode_frame(large.frame(), MAX_REPLY).unwrap()["arguments"][field], text);
            args.insert(field.into(), json!(format!("{text}a")));
            assert!(SourcePlan::new(action, CALL.into(), args).is_err());
        }
        let mut escaped = source_arguments(SourceAction::Patch);
        escaped.insert("new_text".into(), json!("\u{1}".repeat(MAX_SOURCE_BYTES)));
        escaped.insert("old_text".into(), json!("\u{1}".repeat(MAX_SOURCE_BYTES)));
        let plan = SourcePlan::new(SourceAction::Patch, CALL.into(), escaped).unwrap();
        assert!(plan.frame().len() > MAX_SOURCE_BYTES * 2);
        assert!(decode_frame(plan.frame(), MAX_REPLY).is_ok());

        for (field, invalid) in [
            ("path", json!("")), ("path", json!("name\0.rs")), ("old_text", json!("")),
            ("request_id", json!("A".repeat(32))), ("request_id", json!("a".repeat(33))),
            ("expected_sha256", json!("a".repeat(63))), ("expected_sha256", json!("A".repeat(64))),
            ("expected_new_sha256", json!("b".repeat(65))), ("expected_new_sha256", json!("B".repeat(64))),
        ] {
            let mut args = source_arguments(SourceAction::Patch);
            args.insert(field.into(), invalid);
            assert!(SourcePlan::new(SourceAction::Patch, CALL.into(), args).is_err());
        }
    }

    #[test]
    fn source_review_plan_validates_the_reply_body_and_wire_correlation() {
        let action = SourceAction::Patch;
        let plan = SourcePlan::new(action, CALL.into(), source_arguments(action)).unwrap();
        let reply = json!({"status":"REVIEW","request_id":REQUEST,"pending_id":PENDING,"auto_retry":false,
            "old_sha256":"a".repeat(64),"new_sha256":"b".repeat(64)});
        let bytes = |result| fixture_frame(action.name(), CALL, result);
        assert_eq!(plan.finish(Ok(&bytes(reply.clone()))), reply);
        for (field, bad) in [
            ("request_id", json!(PENDING)), ("pending_id", json!(null)), ("new_sha256", json!("c".repeat(64))),
            ("old_sha256", json!("c".repeat(64))), ("path", json!("unexpected")), ("auto_retry", json!(true)),
        ] {
            let mut invalid = reply.clone();
            invalid[field] = bad;
            assert_eq!(plan.finish(Ok(&bytes(invalid)))["status"], "OUTCOME_UNKNOWN");
        }
        for (name, id) in [(SourceAction::Create.name(), CALL), (action.name(), POLL)] {
            assert_eq!(plan.finish(Ok(&fixture_frame(name, id, reply.clone())))["status"], "OUTCOME_UNKNOWN");
        }
        assert_eq!(plan.finish(Err(ExchangeError::BeforeSend))["status"], "UNAVAILABLE");
        assert_eq!(plan.finish(Err(ExchangeError::Unconfirmed))["status"], "OUTCOME_UNKNOWN");

        let action = SourceAction::Status;
        let plan = SourcePlan::new(action, CALL.into(), source_arguments(action)).unwrap();
        assert_eq!(plan.finish(Ok(&fixture_frame(action.name(), CALL, reply.clone()))), reply);
        assert_eq!(plan.finish(Ok(&fixture_frame(action.name(), POLL, reply)))["status"], "UNAVAILABLE");
        assert_eq!(plan.finish(Err(ExchangeError::Unconfirmed))["status"], "UNAVAILABLE");
    }

    fn fixture_plan(edit: bool) -> LiveTextPlan {
        let old = "ab".repeat(32);
        LiveTextPlan::checked(CALL, REQUEST, ALIAS, CONTENT, edit.then_some(old.as_str()), "cd".repeat(32)).unwrap()
    }

    fn fixture_frame(action: &str, call: &str, result: Value) -> Vec<u8> {
        encode_frame(&json!({"v":VERSION,"action":action,"call_id":call,"result":result}), MAX_REPLY).unwrap()
    }

    fn fixture_review(edit: bool) -> Value {
        let mut reply = json!({"status":"REVIEW","pending_id":PENDING,"request_id":REQUEST,"new_sha256":"cd".repeat(32)});
        if edit { reply["old_sha256"] = json!("ab".repeat(32)); }
        reply
    }

    fn accepted_edit() -> PendingTextReview {
        let frame = fixture_frame("request_text_edit", CALL, fixture_review(true));
        let TextReviewOutcome::Pending(review) = fixture_plan(true).finish(Ok(&frame)) else {
            panic!("expected verified REVIEW");
        };
        review
    }

    #[test]
    fn host_intent_matches_the_broker_case_and_separator_vectors() {
        let old = "ab".repeat(32);
        for (edit, expected) in [
            (false, "eb506ba9133105859cdeaf3a7e592d8ee649a1b47e5a97d302ed306b76d0b095"),
            (true, "30f6afde17ba00e8e633a4147b265456f013b1ca1ed5ff0ce2cf099f4f0fb914"),
        ] {
            let plan = fixture_plan(edit);
            let broker_path = canonical(&source_path(PATH).unwrap());
            let broker_intent = file_intent_digest(&broker_path, edit.then_some(old.as_str()), CONTENT);
            assert_eq!(plan.intent(), expected);
            assert_eq!(plan.intent(), broker_intent);
            let frame = decode_frame(plan.frame(), MAX_REQUEST).unwrap();
            assert_eq!(frame["call_id"], CALL);
            assert_eq!(frame["arguments"]["request_id"], REQUEST);
        }
    }

    #[test]
    fn live_submission_projects_only_exact_correlated_broker_shapes() {
        let mut cases = vec![
            (true, fixture_review(true), "old_sha256", json!("0".repeat(64))),
            (false, fixture_review(false), "new_sha256", json!("0".repeat(64))),
            (false, json!({"status":"ERROR","error":"CREATE_REJECTED"}), "error", json!("EDIT_REJECTED")),
            (true, json!({"status":"ERROR","error":"EDIT_REJECTED"}), "error", json!("CREATE_REJECTED")),
            (true, json!({"status":"ERROR","error":"STALE_SHA256"}), "error", json!("StaleSHA256")),
            (true, json!({"status":"ERROR","error":"ReviewStartFailed"}), "error", json!("Other")),
            (false, json!({"status":"ERROR","error":"RequestIntentMismatch","request_id":REQUEST,"auto_retry":false}),
                "request_id", json!("3".repeat(32))),
            (true, json!({"status":"UNAVAILABLE","error":"ReviewCapacityExhausted","auto_retry":false}),
                "auto_retry", json!(true)),
            (false, json!({"status":"BUSY"}), "request_id", json!(REQUEST)),
            (true, json!({"status":"UNCHANGED","old_sha256":"ab".repeat(32)}), "old_sha256", json!("0".repeat(64))),
        ];
        for status in ["PENDING", "DENIED", "TIMED_OUT", "ERROR", "CREATED_LOCAL_DEV", "REPLACED_LOCAL_DEV"] {
            cases.push((true, json!({"status":"DUPLICATE","request_id":REQUEST,"pending_id":PENDING,
                "original_status":status,"auto_retry":false}), "original_status", json!("UNKNOWN")));
        }
        let unknown = json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","call_id":CALL,
            "request_id":REQUEST,"auto_retry":false});
        for (edit, valid, field, replacement) in cases {
            let action = fixture_plan(edit).action;
            let mut projected = valid.clone();
            projected["request_id"] = json!(REQUEST);
            projected["auto_retry"] = json!(false);
            let finish = |action, call, reply| fixture_plan(edit)
                .finish(Ok(&fixture_frame(action, call, reply))).into_value();
            assert_eq!(finish(action, CALL, valid.clone()), projected);
            assert_eq!(finish("wrong_action", CALL, valid.clone()), unknown);
            assert_eq!(finish(action, POLL, valid.clone()), unknown);
            let mut near_miss = valid.clone();
            near_miss[field] = replacement;
            assert_eq!(finish(action, CALL, near_miss), unknown);
            let mut extra = valid;
            extra["extra"] = json!(true);
            assert_eq!(finish(action, CALL, extra), unknown);
        }
        assert_eq!(fixture_plan(true).finish(Err(ExchangeError::Unconfirmed)).into_value(), unknown);
        assert_eq!(fixture_plan(true).finish(Ok(b"broken")).into_value(), unknown);
        assert_eq!(fixture_plan(false).finish(Err(ExchangeError::BeforeSend)).into_value(),
            json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","request_id":REQUEST,"auto_retry":false}));
    }

    fn observe_fixture(
        review: PendingTextReview, call_id: &str, result: Result<Value, ExchangeError>,
    ) -> TextReviewOutcome {
        review.observe_once(call_id, |call| call.exchange_once(|frame| {
            let request = decode_frame(frame, MAX_REQUEST).unwrap();
            assert_eq!(request["action"], "edit_review_status");
            assert_eq!(request["arguments"], json!({"pending_id":PENDING}));
            result.map(|result| fixture_frame("edit_review_status", call_id, result))
        })).unwrap()
    }

    #[tokio::test]
    async fn verified_edit_wait_observes_the_same_review_until_replaced() {
        let mut polls = [
            (POLL, json!({"status":"PENDING","request_id":REQUEST})),
            (NEXT_POLL, json!({"status":"REPLACED_LOCAL_DEV","request_id":REQUEST,"pending_id":PENDING,
                "sha256":"cd".repeat(32)})),
        ].into_iter();
        let mut sends = 0;
        let review = {
            sends += 1;
            accepted_edit()
        };
        let result = review.wait(Duration::from_secs(2), |review| {
            let (call_id, status) = polls.next().unwrap();
            std::future::ready(Some(observe_fixture(review, call_id, Ok(status))))
        }).await;
        assert_eq!(sends, 1);
        assert!(polls.next().is_none());
        assert_eq!(result, json!({"status":"REPLACED_LOCAL_DEV","request_id":REQUEST,"pending_id":PENDING,
            "sha256":"cd".repeat(32),"auto_retry":false}));
    }

    #[test]
    fn live_observation_preserves_proven_terminal_outcomes_and_refuses_uncorrelated_replies() {
        let mut timeout = json!({"status":"TIMED_OUT","stage":"FILE_GUI","reason":"EXPIRED","approval_state":"EXPIRED",
            "write_outcome":"NOT_STARTED","auto_retry":false,"required_action":"REPORT_AND_WAIT"});
        let expired = timeout.clone();
        timeout["reason"] = json!("CLOSED");
        let mut write_error = json!({"status":"ERROR","error":"WriteNotStarted","recovery":"MANUAL_REVIEW_REQUIRED",
            "auto_retry":false,"auto_rollback":false,"write_outcome":"NOT_STARTED"});
        let not_started = write_error.clone();
        write_error["error"] = json!("WriteOutcomeUnknown");
        write_error.as_object_mut().unwrap().remove("write_outcome");
        for mut result in [expired, timeout, not_started, write_error, json!({"status":"DENIED"}),
            json!({"status":"ERROR","error":"ReviewStartFailed"})] {
            result["request_id"] = json!(REQUEST);
            result["pending_id"] = json!(PENDING);
            let observed = observe_fixture(accepted_edit(), POLL, Ok(result.clone())).into_value();
            result["auto_retry"] = json!(false);
            assert_eq!(observed, result);
        }
        let short_error = json!({"status":"ERROR","error":"ReviewStartFailed","request_id":REQUEST});
        assert_eq!(observe_fixture(accepted_edit(), POLL, Ok(short_error)).into_value(),
            json!({"status":"ERROR","error":"ReviewStartFailed","request_id":REQUEST,"pending_id":PENDING,"auto_retry":false}));
        let unavailable = accepted_edit().status_unavailable();
        for wrong in [
            json!({"status":"PENDING","pending_id":"4".repeat(32),"request_id":REQUEST}),
            json!({"status":"PENDING","request_id":"4".repeat(32)}),
            json!({"status":"DENIED","request_id":REQUEST}),
            json!({"status":"REPLACED_LOCAL_DEV","request_id":REQUEST,"pending_id":PENDING,"sha256":"0".repeat(64)}),
            json!({"status":"CREATED_LOCAL_DEV","request_id":REQUEST,"pending_id":PENDING,"sha256":"cd".repeat(32)}),
            json!({"status":"UNKNOWN"}),
        ] {
            assert_eq!(observe_fixture(accepted_edit(), POLL, Ok(wrong)).into_value(), unavailable);
        }
        assert_eq!(observe_fixture(accepted_edit(), POLL, Err(ExchangeError::BeforeSend)).into_value(), unavailable);
        assert_eq!(observe_fixture(accepted_edit(), POLL, Err(ExchangeError::Unconfirmed)).into_value(), unavailable);
    }

    #[test]
    fn accepted_create_and_edit_receipts_only_allow_same_id_observations() {
        for (action, old) in [
            ("request_text_create", None), ("request_text_edit", Some("2".repeat(64))),
        ] {
            let new = "3".repeat(64);
            let plan = || TextReviewPlan::new(action, CALL, json!({}), new.clone(), old.clone()).unwrap();
            let initial = |result| encode_frame(&json!({
                "v":VERSION, "action":action,"call_id":CALL,"result":result,
            }), MAX_REPLY).unwrap();
            let mut accepted = json!({"status":"REVIEW","pending_id":PENDING,"new_sha256":new});
            if let Some(ref old) = old { accepted["old_sha256"] = json!(old); }
            let mut wrong = accepted.clone();
            if old.is_some() {
                wrong["old_sha256"] = json!("0".repeat(64));
            } else {
                wrong["new_sha256"] = json!("0".repeat(64));
            }
            assert!(matches!(plan().finish_for_wait(Ok(&initial(wrong))),
                TextReviewOutcome::Terminal(result) if result["status"] == "OUTCOME_UNKNOWN"));
            assert!(matches!(plan().finish_for_wait(Err(ExchangeError::Unconfirmed)), TextReviewOutcome::Terminal(_)));

            for (terminal, status) in [
                (Ok(json!({"status":"DENIED"})), "DENIED"),
                (Ok(json!({"status":"PENDING","pending_id":"4".repeat(32)})), "OUTCOME_UNKNOWN"),
                (Err(ExchangeError::Unconfirmed), "OUTCOME_UNKNOWN"),
                (Err(ExchangeError::BeforeSend), "UNAVAILABLE"),
            ] {
                let TextReviewOutcome::Pending(review) = plan().finish_for_wait(Ok(&initial(accepted.clone()))) else {
                    panic!("expected pending receipt");
                };
                let reply = |call_id, request: &[u8], result| {
                    let request = decode_frame(request, MAX_REQUEST).unwrap();
                    assert_eq!(request, json!({
                        "v":VERSION,"action":"edit_review_status","call_id":call_id,"arguments":{"pending_id":PENDING},
                    }));
                    encode_frame(&json!({
                        "v":VERSION,"action":"edit_review_status","call_id":call_id,"result":result,
                    }), MAX_REPLY)
                };
                let TextReviewOutcome::Pending(review) = review.observe_once(POLL, |call|
                    call.exchange_once(|frame| Ok(reply(POLL, frame, json!({"status":"PENDING"})).unwrap()))).unwrap() else {
                    panic!("PENDING must preserve observation of the same review");
                };
                let observed = review.observe_once(NEXT_POLL, |call| call.exchange_once(|frame| {
                    let response = terminal.map(|result| reply(NEXT_POLL, frame, result).unwrap());
                    assert_eq!(decode_frame(frame, MAX_REQUEST).unwrap()["arguments"]["pending_id"], PENDING);
                    response
                })).unwrap();
                let TextReviewOutcome::Terminal(result) = observed else { panic!("no further observation state") };
                assert_eq!(result["status"], status);
                assert_eq!(result["pending_id"], PENDING);
                if matches!(status, "OUTCOME_UNKNOWN" | "UNAVAILABLE") { assert_eq!(result["auto_retry"], false); }
            }
        }
    }
}
