//! Library-only wire dispatch for the local, identity-checked Broker pipe.

mod backend;
mod review;
mod schema;
mod window_action;
#[cfg(test)]
mod tests;

use std::{collections::HashSet, panic::{AssertUnwindSafe, catch_unwind}, sync::Mutex};

use serde_json::{Map, Value, json};

use crate::{
    activity::{self, Query},
    broker_policy::BrokerPolicy,
    broker_wire::{MAX_REPLY, VERSION, decode_frame, encode_frame, lower_hex_id,
        text_review::{SourceAction, source_error, valid_source_reply}, window_action as wire_action},
    owner_review::OwnerReview,
};

use backend::Backend;
use schema::Action;

const MAX_SEEN_CALLS: usize = 65_536;

pub(crate) struct Request {
    pub(crate) action: String,
    pub(crate) call_id: String,
    arguments: Map<String, Value>,
}

impl Request {
    pub(crate) fn parse(frame: &[u8]) -> Option<Self> {
        let Value::Object(mut fields) = decode_frame(frame, MAX_REPLY).ok()? else { return None };
        if fields.len() != 4 || fields.remove("v")?.as_u64() != Some(VERSION) {
            return None;
        }
        let Value::String(action) = fields.remove("action")? else { return None };
        let Value::String(call_id) = fields.remove("call_id")? else { return None };
        let Value::Object(arguments) = fields.remove("arguments")? else { return None };
        lower_hex_id(&call_id, 32).then_some(Self { action, call_id, arguments })
    }

    fn source_request_id(&self) -> Option<&str> {
        self.arguments.get("request_id").and_then(Value::as_str).filter(|id| lower_hex_id(id, 32))
    }
}

#[derive(Default)]
struct SeenCalls(Mutex<HashSet<String>>);

impl SeenCalls {
    fn claim(&self, id: &str) -> Result<(), &'static str> {
        let mut seen = self.0.lock().map_err(|_| "BrokerCallGuardFull")?;
        if seen.contains(id) {
            return Err("DuplicateBrokerCall");
        }
        if seen.len() >= MAX_SEEN_CALLS {
            return Err("BrokerCallGuardFull");
        }
        seen.insert(id.to_owned());
        Ok(())
    }
}

pub struct BrokerService {
    backend: Backend,
    seen: SeenCalls,
}

impl BrokerService {
    pub fn new(policy: BrokerPolicy, review: OwnerReview) -> Self {
        Self { backend: Backend::new(policy, review), seen: SeenCalls::default() }
    }

    pub(crate) fn enable_text_pilot(&mut self, root: &str, create: bool) -> bool {
        self.backend.enable_text_pilot(root, create)
    }

    pub(crate) fn set_command_receipts(&mut self, ingress: crate::command_receipts::live::Ingress) -> bool {
        self.backend.set_command_receipts(ingress)
    }

    pub(crate) fn enable_source_review(&mut self) {
        self.backend.enable_source_review()
    }

    pub(crate) fn enable_interactive(&mut self, python: std::sync::Arc<crate::broker_runner::InteractivePython>) {
        self.backend.enable_interactive(python);
    }

    pub(crate) fn enable_window_action(&mut self, app: String, owner: crate::broker_link::OwnerEvidence,
        log: Option<crate::window_action_log::Sink>, receipts: Option<crate::window_action_receipts::WindowIngress>,
    ) {
        self.backend.enable_window_action(app, owner, log, receipts);
    }

    /// Raw wire adapter. The pipe authenticates and independently disconnects
    /// malformed transport frames before invoking the service.
    pub fn handle(&self, frame: &[u8]) -> Vec<u8> {
        Request::parse(frame).map_or_else(invalid_request, |request| self.dispatch(request))
    }

    pub(crate) fn dispatch(&self, request: Request) -> Vec<u8> {
        self.dispatch_with_host(request, None)
    }

    pub(crate) fn dispatch_with_host(&self, request: Request, host: Option<std::os::windows::io::OwnedHandle>) -> Vec<u8> {
        self.seen.respond(request, |pending_id| self.backend.request_id_for(pending_id),
            |action, arguments| self.backend.call(action, arguments, host.map(window_action::Host::new)))
    }

    pub(crate) fn retire_reviews(&self) { self.backend.retire_reviews() }

    pub(crate) fn shutdown(&self) -> Result<(), ()> { self.backend.shutdown() }
}

impl SeenCalls {
    fn respond(
        &self, request: Request, resolve_pending: impl FnOnce(&str) -> Option<String>,
        backend: impl FnOnce(Action, &Map<String, Value>) -> Result<Value, ()>,
    ) -> Vec<u8> {
        let mut request_id = request.source_request_id().map(str::to_owned);
        let schema = schema::get(&request.action);
        let source = match schema.map(|schema| schema.action) {
            Some(Action::SourceReview(action)) => Some(action),
            _ => None,
        };
        let window = match schema.map(|s|s.action) {
            Some(Action::WindowAction(action)) => Some(action),
            _ => None,
        };
        let action_id=wire_action::action_id(&request.arguments).map(str::to_owned);
        let refusal = |error, id| if window.is_some() { wire_action::refused(action_id.as_deref(),error) }
            else if source.is_some() { source_error("DENIED", error, id) }
            else { denied(error) };
        let failure = |error, id| if let Some(a)=window {wire_action::failure(a,action_id.as_deref())}
            else {source.map_or_else(|| unknown(error, id),|action| source_failure(action, error, id))};
        let result = match schema {
            None => denied("ActionNotAllowed"),
            Some(schema) if !schema.accepts(&request.arguments) => {
                if schema.action == Action::Activity { activity::error_reply(None, "InvalidArguments") }
                else if window.is_some() { refusal("InvalidArguments", None) }
                else { refusal("InvalidBrokerArguments", request_id.as_deref()) }
            }
            Some(schema) => match self.claim(&request.call_id) {
                Err(error) => refusal(error, request_id.as_deref()),
                Ok(()) => {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        if schema.action == Action::AwaitCommand {
                            request_id = request.arguments["pending_id"].as_str().filter(|id| id.len() == 32)
                                .and_then(resolve_pending);
                        }
                        backend(schema.action, &request.arguments)
                    }));
                    match result {
                        Ok(Ok(result)) => validate_reply(schema.action, &request.arguments, result, request_id.as_deref()),
                        Ok(Err(())) | Err(_) => failure("BrokerBackendFailed", request_id.as_deref()),
                    }
                }
            },
        };
        let mut result = result;
        if matches!(request.action.as_str(), "run_command" | "run_command_wait" | "await_command_result") {
            if let (Some(id), Some(result)) = (request_id.as_deref(), result.as_object_mut()) {
                result.entry("request_id").or_insert_with(|| json!(id));
            }
        }
        let frame = |result| encode_frame(&json!({ "v": VERSION, "action": request.action,
            "call_id": request.call_id, "result": result }), MAX_REPLY);
        let result_id = result.get("request_id").and_then(Value::as_str).map(str::to_owned);
        frame(result).or_else(|_| frame(failure("BrokerReplyTooLarge", result_id.as_deref())))
            .unwrap_or_else(|_| invalid_request())
    }
}

fn invalid_request() -> Vec<u8> {
    encode_frame(&json!({"v": VERSION, "action": "invalid", "call_id": "0".repeat(32),
        "result": denied("InvalidBrokerRequest")}), MAX_REPLY).expect("fixed invalid frame")
}

fn denied(error: &'static str) -> Value { json!({"status": "DENIED", "error": error}) }

fn unknown(error: &'static str, request_id: Option<&str>) -> Value {
    let mut result = json!({"status": "OUTCOME_UNKNOWN", "error": error, "auto_retry": false});
    if let Some(id) = request_id {
        result["request_id"] = json!(id);
    }
    result
}

fn source_failure(action: SourceAction, error: &'static str, request_id: Option<&str>) -> Value {
    if action.is_effect() { source_error("OUTCOME_UNKNOWN", error, request_id) }
    else { source_error("UNAVAILABLE", "ProtectedBrokerUnavailable", request_id) }
}

fn validate_reply(action: Action, arguments: &Map<String, Value>, mut result: Value, request_id: Option<&str>) -> Value {
    if let Action::WindowAction(action) = action {
        let id=wire_action::action_id(arguments);
        return if action.validates_reply(&result,id) {result} else {wire_action::failure(action,id)};
    }
    if let Action::SourceReview(action) = action {
        return if result.as_object().is_some_and(|reply| valid_source_reply(action, arguments, reply)) { result }
            else { source_failure(action, "BrokerBackendReplyInvalid", request_id) };
    }
    if action == Action::Activity {
        let query = Query::parse(arguments).expect("validated activity arguments");
        return if activity::validate_reply(&result, query).is_ok() { result }
            else { activity::error_reply(Some(query), "InvalidMetadata") };
    }
    if matches!(action, Action::List | Action::PreviousList) && result.get("status").is_none()
        && result.get("sessions").is_some_and(Value::is_array)
    {
        result["status"] = json!("OK");
    }
    let Some(status) = result.get("status").and_then(Value::as_str) else {
        return unknown("BrokerBackendReplyInvalid", request_id);
    };
    if action == Action::SendInput {
        return if crate::broker_wire::effect_plan::valid_input_submission_reply(result.as_object().expect("object with status")) {
            result
        } else {
            unknown("BrokerBackendReplyInvalid", None)
        };
    }
    if matches!(action, Action::Review | Action::AwaitCommand)
        && (result.get("stage").and_then(Value::as_str) == Some("INPUT_GUI") || status == "SENT")
        && !crate::broker_wire::effect_plan::valid_input_receipt(
            result.as_object().expect("object with status"), arguments.get("pending_id").and_then(Value::as_str))
    {
        return unknown("BrokerBackendReplyInvalid", request_id);
    }
    if matches!(action, Action::Run | Action::RunWait | Action::AwaitCommand | Action::Request)
        && result.get("request_id").is_some_and(|value| value.as_str() != request_id)
    {
        return unknown("BrokerBackendFailed", request_id);
    }
    if status == "TIMED_OUT" && (!valid_no_answer(result.as_object().expect("object with status"))
        || ["pending_id", "request_id"].into_iter().any(|key| matches!((arguments.get(key), result.get(key)),
            (Some(asked), Some(replied)) if asked != replied)))
    {
        return unknown("BrokerBackendReplyInvalid", request_id);
    }
    result
}

fn valid_no_answer(result: &Map<String, Value>) -> bool {
    let text = |key| result.get(key).and_then(Value::as_str);
    let outcome = match text("stage") {
        Some("FIRST_GUI" | "SECOND_GUI") => "launch_outcome",
        Some("FILE_GUI" | "INPUT_GUI") => "write_outcome",
        _ => return false,
    };
    text("status") == Some("TIMED_OUT")
        && matches!(text("reason"), Some("EXPIRED" | "CLOSED"))
        && text("approval_state") == Some("EXPIRED")
        && text(outcome) == Some("NOT_STARTED")
        && result.get("auto_retry").and_then(Value::as_bool) == Some(false)
        && text("required_action") == Some("REPORT_AND_WAIT")
        && result.get("session_id").is_none_or(Value::is_null)
        && ["pending_id", "request_id"].into_iter().all(|key| result.get(key)
            .is_none_or(|value| value.as_str().is_some_and(schema::observation_id)))
        && result.keys().all(|key| key == outcome || matches!(key.as_str(), "status" | "stage" | "reason"
            | "approval_state" | "auto_retry" | "required_action" | "pending_id" | "request_id" | "session_id"))
}
