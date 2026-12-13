//! Request and response contract for protected Broker effects.
//! A plan only checks wire and lexical shape. It has no transport or local
//! executor, and conveys no Owner decision or full-root admission.
use super::{ExchangeError, InvalidCall, PreparedCall, lower_hex_id, request_frame};
use crate::read_files::CommandRoots;
use crate::interactive_input::InputEnvelope;
use crate::task_presets::{TaskPreset, valid_command_shape};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

pub struct CommandWait<'a> {
    pub executable: &'a str,
    pub argv: &'a [String],
    pub cwd: &'a str,
    pub timeout: f64,
    pub output_limit: u32,
    pub wait_seconds: f64,
    pub request_id: &'a str,
}

pub struct CommandSubmit<'a> {
    pub executable: &'a str,
    pub argv: &'a [String],
    pub cwd: &'a str,
    pub timeout: f64,
    pub output_limit: u32,
    pub background: bool,
    pub request_id: &'a str,
}

pub enum EffectRequest<'a> {
    CommandSubmit(CommandSubmit<'a>),
    InteractiveSubmit(CommandSubmit<'a>),
    SendInput { session_id: &'a str, input_text: &'a str, input_id: &'a str },
    Stop { session_id: &'a str },
    CommandWait(CommandWait<'a>),
    StopWait { session_id: &'a str, wait_seconds: f64 },
}

pub struct EffectPlan<'a> {
    message: PreparedCall<'a>,
    command_request_id: Option<&'a str>,
}

const WAIT_OUTPUT_FIELDS: &[&str] = &[
    "pid", "exit_code", "stdout", "stderr", "offset", "next_offset", "captured_bytes",
    "returned_bytes", "truncated", "overflow", "output_incomplete", "chunks",
];

fn finished_status(status: &str) -> bool {
    matches!(status, "COMPLETED" | "FAILED" | "OUTPUT_LIMIT" | "TIMEOUT"
        | "CANCELLED" | "OUTPUT_INCOMPLETE" | "OUTCOME_UNKNOWN" | "ERROR")
}

fn valid_wait_fields(result: &Map<String, Value>) -> bool {
    let u32_value = |value: &Value| value.as_u64().is_some_and(|n| u32::try_from(n).is_ok());
    result.get("request_id").and_then(Value::as_str).is_some_and(|id| lower_hex_id(id, 32))
        && result.get("pid").is_some_and(u32_value)
        && result.get("exit_code").is_some_and(|value| value.is_null() || u32_value(value))
        && ["stdout", "stderr"].into_iter().all(|key| result.get(key).is_some_and(Value::is_string))
        && ["offset", "next_offset", "captured_bytes", "returned_bytes"].into_iter()
            .all(|key| result.get(key).is_some_and(Value::is_u64))
        && ["truncated", "overflow", "output_incomplete"].into_iter()
            .all(|key| result.get(key).is_some_and(Value::is_boolean))
        && result.get("chunks").and_then(Value::as_array).is_some_and(|chunks| {
            chunks.iter().all(|chunk| {
                chunk.as_object().is_some_and(|fields| fields.len() == 3)
                    && chunk["offset"].is_u64()
                    && matches!(chunk["stream"].as_str(), Some("stdout" | "stderr"))
                    && chunk["data_base64"].as_str().is_some_and(|data| STANDARD.decode(data).is_ok())
            })
        })
}

fn valid_stop_reply(result: &Map<String, Value>, status: &str, wait: bool) -> bool {
    // PreparedCall already rejects a present session ID that differs from the target.
    if result.contains_key("session_id") {
        return if wait {
            if status == "ERROR" && result.len() == 3 {
                result.get("already_finished") == Some(&Value::Bool(true))
            } else {
                result.len() == WAIT_OUTPUT_FIELDS.len() + 4
                    && (status == "CANCELLING" || finished_status(status))
                    && result.get("stop_request_status").and_then(Value::as_str).is_some_and(|initial| {
                        // A finished job cannot change status while waiting. An initial
                        // ERROR uses the plain stop shape above.
                        initial == "CANCELLING" || (initial == status && initial != "ERROR")
                    })
                    && valid_wait_fields(result)
            }
        } else if status == "CANCELLING" {
            result.len() == 2
        } else {
            finished_status(status) && result.len() == 3
                && result.get("already_finished") == Some(&Value::Bool(true))
        };
    }
    match (status, result.get("error").and_then(Value::as_str)) {
        ("ERROR", Some("UnknownSession")) => result.len() == 2,
        ("ERROR", Some("InvalidWaitSeconds")) => wait && result.len() == 2,
        ("DENIED", Some("DuplicateBrokerCall" | "BrokerCallGuardFull" | "InvalidBrokerArguments")) =>
            result.len() == 2,
        ("OUTCOME_UNKNOWN", Some("BrokerBackendFailed" | "BrokerBackendReplyInvalid")) =>
            result.len() == 3 && result.get("auto_retry") == Some(&Value::Bool(false)),
        ("OUTCOME_UNKNOWN", Some("BrokerReplyTooLarge")) => wait && result.len() == 4
            && result.get("auto_retry") == Some(&Value::Bool(false))
            && result.get("request_id").and_then(Value::as_str).is_some_and(|id| lower_hex_id(id, 32)),
        _ => false,
    }
}

fn command_arguments(
    executable: &str, argv: &[String], cwd: &str, timeout: f64, output_limit: u32, request_id: &str,
) -> Result<Value, InvalidCall> {
    if !valid_command_shape(executable, cwd, argv, timeout, output_limit) {
        return Err(InvalidCall::InvalidFrame);
    }
    Ok(json!({"executable":executable,"argv":argv,"cwd":cwd,
              "timeout":timeout,"output_limit":output_limit,"request_id":request_id}))
}

pub const INTERACTIVE_ARGV: [&str; 4] = ["-I", "-S", "-q", "-i"];

// Input receipts have no user-supplied strings. The existing wire decoder
// independently verifies the envelope, correlation and timeout proof.
pub fn valid_input_receipt(result: &Map<String, Value>, expected_pending: Option<&str>) -> bool {
    let text = |key| result.get(key).and_then(Value::as_str);
    if text("stage") != Some("INPUT_GUI") || result.get("auto_retry") != Some(&json!(false)) {
        return false;
    }
    if !text("pending_id").is_some_and(|id| lower_hex_id(id, 32) && expected_pending.is_none_or(|expected| expected == id)) {
        return false;
    }
    match text("status") {
        Some("PENDING" | "SENT" | "DENIED" | "OUTCOME_UNKNOWN") => result.len() == 4,
        Some("TIMED_OUT") => timeout_receipt(result),
        _ => false,
    }
}

fn timeout_receipt(result: &Map<String, Value>) -> bool {
    super::timeout_proven(result) && result.len() == 8 && result.get("session_id").is_none()
        && result.get("request_id").is_none()
}

pub(crate) fn valid_input_submission_reply(result: &Map<String, Value>) -> bool {
    let status = result.get("status").and_then(Value::as_str);
    let error = result.get("error").and_then(Value::as_str);
    let refusal = matches!((status, error),
        (Some("DENY"), Some("DevInteractiveOnly"))
        | (Some("DENIED"), Some("DevInputDenied" | "InputIdConsumed" | "InputReviewBusy"
            | "InputAttemptLimit" | "DuplicateBrokerCall" | "BrokerCallGuardFull" | "InvalidBrokerArguments"))
        | (Some("ERROR"), Some("OwnerReviewUnavailable"))) && result.len() == 2;
    let pending = status == Some("PENDING") && valid_input_receipt(result, None);
    let unknown = status == Some("OUTCOME_UNKNOWN") && result.len() == 3
        && matches!(error, Some("BrokerBackendFailed" | "BrokerBackendReplyInvalid" | "BrokerReplyTooLarge"))
        && result.get("auto_retry").and_then(Value::as_bool) == Some(false);
    refusal || pending || unknown
}

impl<'a> EffectPlan<'a> {
    /// Check command CWD locally before handing the request to a future Broker
    /// client. The Broker must independently check the path and Owner review.
    pub fn prepare_command(
        roots: &CommandRoots, call_id: &'a str, command: CommandWait<'a>,
    ) -> Result<Self, &'static str> {
        let cwd = command.cwd;
        let plan = Self::new(call_id, EffectRequest::CommandWait(command))
            .map_err(|_| "InvalidCommandRequest")?;
        roots.check_cwd(cwd)?;
        Ok(plan)
    }
    pub fn prepare_submission(
        roots: &CommandRoots, call_id: &'a str, command: CommandSubmit<'a>,
    ) -> Result<Self, &'static str> {
        let cwd = command.cwd;
        let plan = Self::new(call_id, EffectRequest::CommandSubmit(command))
            .map_err(|_| "InvalidCommandRequest")?;
        roots.check_cwd(cwd)?;
        Ok(plan)
    }

    pub fn prepare_interactive(
        roots: &CommandRoots, call_id: &'a str, command: CommandSubmit<'a>,
    ) -> Result<Self, &'static str> {
        let cwd = command.cwd;
        let plan = Self::new(call_id, EffectRequest::InteractiveSubmit(command))
            .map_err(|_| "InvalidCommandRequest")?;
        roots.check_cwd(cwd)?;
        Ok(plan)
    }

    /// Task selection does not accept overrides for the Owner-loaded command.
    pub fn prepare_task(
        roots: &CommandRoots, call_id: &'a str, presets: &'a [TaskPreset], name: &str,
        wait_seconds: f64, request_id: &'a str,
    ) -> Result<Self, &'static str> {
        let command = presets.iter().find_map(|preset| preset.command_wait(name, wait_seconds, request_id))
            .ok_or("UnknownTask")?;
        Self::prepare_command(roots, call_id, command)
    }

    pub fn new(call_id: &'a str, request: EffectRequest<'a>) -> Result<Self, InvalidCall> {
        if !lower_hex_id(call_id, 32) {
            return Err(InvalidCall::InvalidIdentifier);
        }
        let interactive = matches!(&request, EffectRequest::InteractiveSubmit(_));
        let (action, field, original_id, size, arguments, command_request_id) = match request {
            EffectRequest::CommandSubmit(command) | EffectRequest::InteractiveSubmit(command) => {
                if (interactive && (!command.background || !(0.01..=120.0).contains(&command.timeout)
                    || command.argv != INTERACTIVE_ARGV)) || (!command.background && command.timeout > 30.0) {
                    return Err(InvalidCall::InvalidFrame);
                }
                let mut arguments = command_arguments(command.executable, command.argv, command.cwd,
                    command.timeout, command.output_limit, command.request_id)?;
                arguments["background"] = json!(command.background);
                if interactive {
                    arguments["interactive"] = json!(true);
                }
                ("run_command", "request_id", command.request_id, 32, arguments, Some(command.request_id))
            }
            EffectRequest::SendInput { session_id, input_text, input_id } => {
                let input = InputEnvelope::check(session_id, input_id, input_text).map_err(|_| InvalidCall::InvalidFrame)?;
                input.check_numeric().map_err(|_| InvalidCall::InvalidFrame)?;
                ("send_input", "input_id", input_id, 32,
                    json!({"session_id":session_id,"input_text":input_text,"input_id":input_id}), None)
            }
            EffectRequest::CommandWait(command) => {
                if !(0.0..=90.0).contains(&command.wait_seconds) {
                    return Err(InvalidCall::InvalidFrame);
                }
                let mut arguments = command_arguments(command.executable, command.argv, command.cwd,
                    command.timeout, command.output_limit, command.request_id)?;
                arguments["wait_seconds"] = json!(command.wait_seconds);
                ("run_command_wait", "request_id", command.request_id, 32, arguments, Some(command.request_id))
            }
            EffectRequest::Stop { session_id } =>
                ("stop_process", "session_id", session_id, 48, json!({"session_id":session_id}), None),
            EffectRequest::StopWait { session_id, wait_seconds } => {
                if !(0.0..=90.0).contains(&wait_seconds) {
                    return Err(InvalidCall::InvalidFrame);
                }
                ("stop_process_wait", "session_id", session_id, 48,
                 json!({"session_id": session_id, "wait_seconds": wait_seconds}), None)
            }
        };
        if !lower_hex_id(original_id, size) {
            return Err(InvalidCall::InvalidIdentifier);
        }
        let Value::Object(arguments) = arguments else { return Err(InvalidCall::InvalidFrame) };
        let frame = request_frame(call_id, action, arguments)?;
        let message = PreparedCall { action, call_id, field, original_id, frame };
        Ok(Self { message, command_request_id })
    }

    /// Access the framed bytes for offline comparison.
    pub fn frame(&self) -> &[u8] {
        &self.message.frame
    }

    pub(crate) fn is_live_submission(&self) -> bool {
        matches!(self.message.action, "run_command" | "run_command_wait" | "stop_process" | "stop_process_wait" | "send_input")
    }

    fn accept(&self, frame: &[u8]) -> Option<Map<String, Value>> {
        let result = self.message.observe_reply(frame)?;
        let status = result.get("status")?.as_str()?;
        if let Some(request_id) = self.command_request_id {
            if result.get("request_id").and_then(Value::as_str) != Some(request_id) {
                return None;
            }
            let reports_job = match self.message.action {
                "run_command" => status == "RUNNING",
                "run_command_wait" => match status {
                    "RUNNING" | "CANCELLING" | "COMPLETED" | "FAILED" | "OUTPUT_LIMIT"
                    | "TIMEOUT" | "CANCELLED" | "OUTPUT_INCOMPLETE" => true,
                    // The Broker can also report these outcomes before producing job output.
                    "ERROR" | "OUTCOME_UNKNOWN" => WAIT_OUTPUT_FIELDS.iter().any(|key| result.contains_key(*key))
                        || result.get("session_id").is_some_and(|id| !id.is_null()),
                    "PENDING" | "REVIEW" | "TIMED_OUT" | "DENIED" | "DENY" | "UNKNOWN" | "BUSY" => false,
                    status if status.starts_with("DENY_") => false,
                    // UNAVAILABLE is only a local before-send result. A reply is post-write.
                    _ => return None,
                },
                _ => false,
            };
            if reports_job
                && !result.get("session_id").and_then(Value::as_str).is_some_and(|id| lower_hex_id(id, 48))
            {
                return None;
            }
            if matches!(status, "PENDING" | "REVIEW") && !result.get("pending_id").and_then(Value::as_str)
                .is_some_and(|id| lower_hex_id(id, 32))
            {
                return None;
            }
        } else if self.message.action == "send_input" {
            if !valid_input_submission_reply(&result) {
                return None;
            }
        } else if !valid_stop_reply(&result, status, self.message.action == "stop_process_wait") {
            return None;
        }
        Some(result)
    }

    /// Interpret one supplied response without opening a connection.
    /// Early unavailability and an unconfirmed post-send result remain distinct.
    pub fn finish(self, response: Result<&[u8], ExchangeError>) -> Value {
        let unconfirmed = || json!({
            "status": "OUTCOME_UNKNOWN", "error": "BrokerReplyUnconfirmed", "auto_retry": false,
        });
        let mut result = match response {
            Ok(frame) => self.accept(frame).map_or_else(unconfirmed, |mut result| {
                if self.message.action == "send_input" {
                    result.insert("retry_allowed".into(), json!(false));
                }
                Value::Object(result)
            }),
            Err(ExchangeError::BeforeSend) =>
                json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable"}),
            Err(ExchangeError::Unconfirmed) => unconfirmed(),
        };
        if let Some(id) = self.command_request_id {
            result["request_id"] = json!(id);
        } else if self.message.action != "send_input" {
            result["session_id"] = json!(self.message.original_id);
        }
        result
    }

    /// Finish a live submission with the original correlation and no automatic retry.
    pub fn finish_live_submission(self, response: Result<&[u8], ExchangeError>) -> Value {
        let action = self.message.action;
        let mut result = self.finish(response);
        let fields = result.as_object_mut().expect("effect result is an object");
        match action {
            "run_command_wait" => fields.retain(|key, _| {
                matches!(key.as_str(), "status" | "request_id" | "session_id" | "pending_id"
                    | "decision" | "stage" | "reason" | "approval_state" | "launch_outcome"
                    | "launch_phase" | "error" | "required_action") || WAIT_OUTPUT_FIELDS.contains(&key.as_str())
            }),
            "stop_process_wait" => fields.retain(|key, _| {
                matches!(key.as_str(), "status" | "session_id" | "stop_request_status" | "error")
                    || WAIT_OUTPUT_FIELDS.contains(&key.as_str())
            }),
            _ => {}
        }
        result["auto_retry"] = json!(false);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{MAX_REPLY, VERSION, encode_frame};

    const CALL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REQUEST: &str = "11111111111111111111111111111111";
    const SESSION: &str = "333333333333333333333333333333333333333333333333";

    fn sample(argv: &[String]) -> CommandWait<'_> {
        CommandWait {
            executable: r"D:\Synthetic\sample.exe", argv, cwd: r"D:\Synthetic",
            timeout: 5.0, output_limit: 8192, wait_seconds: 50.0, request_id: REQUEST,
        }
    }

    #[test]
    fn command_and_stop_actions_are_live_submission_plans() {
        let request = sample(&[]);
        let submit = EffectRequest::CommandSubmit(CommandSubmit {
            executable: request.executable, argv: request.argv, cwd: request.cwd,
            timeout: request.timeout, output_limit: request.output_limit, request_id: REQUEST, background: true,
        });
        for effect in [
            submit,
            EffectRequest::CommandWait(request),
            EffectRequest::Stop { session_id: SESSION },
            EffectRequest::StopWait { session_id: SESSION, wait_seconds: 0.0 },
        ] {
            assert!(EffectPlan::new(CALL, effect).unwrap().is_live_submission());
        }
    }

    fn stop_plan(wait: bool) -> EffectPlan<'static> {
        EffectPlan::new(CALL, if wait {
            EffectRequest::StopWait { session_id: SESSION, wait_seconds: 0.0 }
        } else {
            EffectRequest::Stop { session_id: SESSION }
        }).unwrap()
    }

    fn stop_reply(wait: bool, result: &Value) -> Vec<u8> {
        encode_frame(&json!({
            "action": if wait { "stop_process_wait" } else { "stop_process" },
            "call_id":CALL,"v":VERSION,"result":result,
        }), MAX_REPLY).unwrap()
    }

    fn stop_output(status: &str, initial: &str) -> Value {
        json!({"status":status,"session_id":SESSION,"request_id":REQUEST,"stop_request_status":initial,
            "pid":123,"exit_code":null,"stdout":"a","stderr":"","offset":0,"next_offset":1,
            "captured_bytes":1,"returned_bytes":1,"truncated":false,"overflow":false,"output_incomplete":false,
            "chunks":[{"offset":0,"stream":"stdout","data_base64":"YQ=="}]})
    }

    fn stop_unconfirmed() -> Value {
        json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","session_id":SESSION,"auto_retry":false})
    }

    #[test]
    fn stop_allowlist_projects_exact_job_and_service_fields() {
        let check = |wait, wire: Value, projected| {
            assert_eq!(stop_plan(wait).finish_live_submission(Ok(&stop_reply(wait, &wire))), projected);
        };
        let finished = ["COMPLETED", "FAILED", "OUTPUT_LIMIT", "TIMEOUT", "CANCELLED",
            "OUTPUT_INCOMPLETE", "OUTCOME_UNKNOWN", "ERROR"];
        let mut cancelling = json!({"status":"CANCELLING","session_id":SESSION});
        let wire = cancelling.clone();
        cancelling["auto_retry"] = json!(false);
        check(false, wire, cancelling);
        for status in finished {
            check(false, json!({"status":status,"session_id":SESSION,"already_finished":true}),
                json!({"status":status,"session_id":SESSION,"already_finished":true,"auto_retry":false}));
        }
        check(true, json!({"status":"ERROR","session_id":SESSION,"already_finished":true}),
            json!({"status":"ERROR","session_id":SESSION,"auto_retry":false}));
        for status in ["CANCELLING"].into_iter().chain(finished) {
            let wire = stop_output(status, "CANCELLING");
            let mut expected = wire.clone();
            expected.as_object_mut().unwrap().remove("request_id");
            expected["auto_retry"] = json!(false);
            check(true, wire, expected);
        }
        for initial in finished.into_iter().filter(|status| *status != "ERROR") {
            let mut wire = stop_output(initial, initial);
            wire["exit_code"] = json!(u32::MAX);
            let mut expected = wire.clone();
            expected.as_object_mut().unwrap().remove("request_id");
            expected["auto_retry"] = json!(false);
            check(true, wire, expected);
        }
        for wait in [false, true] {
            for (status, error) in [
                ("ERROR", "UnknownSession"), ("DENIED", "DuplicateBrokerCall"),
                ("DENIED", "BrokerCallGuardFull"), ("DENIED", "InvalidBrokerArguments"),
                ("OUTCOME_UNKNOWN", "BrokerBackendFailed"), ("OUTCOME_UNKNOWN", "BrokerBackendReplyInvalid"),
            ] {
                let mut result = json!({"status":status,"error":error});
                if status == "OUTCOME_UNKNOWN" {
                    result["auto_retry"] = json!(false);
                }
                check(wait, result, json!({"status":status,"error":error,"session_id":SESSION,"auto_retry":false}));
            }
        }
        check(true, json!({"status":"ERROR","error":"InvalidWaitSeconds"}),
            json!({"status":"ERROR","error":"InvalidWaitSeconds","session_id":SESSION,"auto_retry":false}));
        check(true, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyTooLarge","auto_retry":false,"request_id":REQUEST}),
            json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyTooLarge","auto_retry":false,"session_id":SESSION}));
    }

    #[test]
    fn stop_rejects_unproven_wire_shapes_and_restores_both_targets_on_transport_faults() {
        for wait in [false, true] {
            let mut job = if wait { stop_output("CANCELLING", "CANCELLING") } else {
                json!({"status":"CANCELLING","session_id":SESSION})
            };
            let mut wrong = job.clone();
            wrong["session_id"] = json!("4".repeat(48));
            let mut extra = job.clone();
            extra["unexpected"] = json!(true);
            job.as_object_mut().unwrap().remove("session_id");
            for invalid in [
                job, wrong, extra, json!({"status":"UNKNOWN"}),
                json!({"status":"FUTURE_STATE","session_id":SESSION}),
                json!({"status":"COMPLETED","session_id":SESSION,"already_finished":false}),
                json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable"}),
                json!({"status":"DENIED","error":"ActionNotAllowed"}),
                json!({"status":"DENY","error":"DuplicateBrokerCall"}),
                json!({"status":"ERROR","error":"ValueError"}),
                json!({"status":"ERROR","error":"UnknownSession","session_id":SESSION}),
                json!({"status":"OUTCOME_UNKNOWN","error":"BrokerBackendFailed"}),
                json!({"status":"OUTCOME_UNKNOWN","error":"BrokerBackendFailed","auto_retry":true}),
                json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyTooLarge","auto_retry":false}),
            ] {
                assert_eq!(stop_plan(wait).finish_live_submission(Ok(&stop_reply(wait, &invalid))),
                    stop_unconfirmed(), "{invalid}");
            }
            assert_eq!(stop_plan(wait).finish(Err(ExchangeError::BeforeSend)),
                json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","session_id":SESSION}));
            assert_eq!(stop_plan(wait).finish_live_submission(Err(ExchangeError::BeforeSend)),
                json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","session_id":SESSION,"auto_retry":false}));
            assert_eq!(stop_plan(wait).finish(Err(ExchangeError::Unconfirmed)), stop_unconfirmed());
        }
        assert_eq!(stop_plan(false).finish_live_submission(Ok(&stop_reply(false,
            &json!({"status":"ERROR","error":"InvalidWaitSeconds"})))), stop_unconfirmed());
        for status in ["CANCELLING", "FAILED"] {
            let contradictory = stop_output(status, "COMPLETED");
            assert_eq!(stop_plan(true).finish_live_submission(Ok(&stop_reply(true, &contradictory))),
                stop_unconfirmed(), "{contradictory}");
        }
        for (key, invalid_value) in [
            ("request_id", json!("not-a-job-id")), ("stop_request_status", json!("ERROR")),
            ("pid", Value::Null), ("exit_code", json!(-1)), ("stdout", json!([])),
            ("stderr", json!(false)), ("offset", json!(-1)), ("next_offset", json!("1")),
            ("captured_bytes", json!(-1)), ("returned_bytes", Value::Null), ("truncated", json!(0)),
            ("overflow", json!("false")), ("output_incomplete", json!(0)), ("chunks", json!(false)),
            ("chunks", json!([{"offset":0,"stream":"stdout","data_base64":"not base64"}])),
            ("chunks", json!([{"offset":0,"stream":"stdin","data_base64":"YQ=="}])),
            ("chunks", json!([{"offset":0,"stream":"stdout","data_base64":"YQ==","extra":true}])),
        ] {
            let mut wire = stop_output("CANCELLING", "CANCELLING");
            wire[key] = invalid_value;
            assert_eq!(stop_plan(true).finish_live_submission(Ok(&stop_reply(true, &wire))),
                stop_unconfirmed(), "{key}");
        }
    }

    #[test]
    fn command_wait_job_states_require_valid_session_ids() {
        let project = |mut reply: Value| {
            reply["request_id"] = json!(REQUEST);
            let frame = super::super::encode_frame(&json!({
                "v":1,"action":"run_command_wait","call_id":CALL,"result":reply,
            }), super::super::MAX_REPLY).unwrap();
            EffectPlan::new(CALL, EffectRequest::CommandWait(sample(&[]))).unwrap().finish(Ok(&frame))
        };
        for status in ["RUNNING", "CANCELLING", "COMPLETED", "FAILED", "OUTPUT_LIMIT", "TIMEOUT",
            "CANCELLED", "OUTPUT_INCOMPLETE", "OUTCOME_UNKNOWN", "ERROR"]
        {
            let mut reply = json!({"status":status});
            if matches!(status, "OUTCOME_UNKNOWN" | "ERROR") {
                reply["captured_bytes"] = json!(0);
            }
            assert_eq!(project(reply.clone())["error"], "BrokerReplyUnconfirmed", "{status}");
            for invalid in [Value::Null, json!(19), json!("3".repeat(47)), json!("A".repeat(48)), json!("g".repeat(48))] {
                reply["session_id"] = invalid;
                let result = project(reply.clone());
                assert_eq!(result, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
                    "request_id":REQUEST,"auto_retry":false}), "{status}");
            }
            reply["session_id"] = json!(SESSION);
            let result = project(reply);
            assert_eq!(result["status"], status);
            assert_eq!(result["session_id"], SESSION);
        }
    }

    #[cfg(windows)]
    mod command_fixture {
        use std::{fs, path::PathBuf, sync::atomic::{AtomicUsize, Ordering}, time::{SystemTime, UNIX_EPOCH}};

        // Parallel tests can read the same clock value (Windows ticks are 100 ns), so a
        // per-process sequence keeps each fixture directory unique.
        static FIXTURE_SEQ: AtomicUsize = AtomicUsize::new(0);

        pub(super) struct Fixture(pub(super) PathBuf);

        impl Fixture {
            pub(super) fn new() -> Self {
                let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
                let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
                let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
                let scratch = target.join(format!("command-scope-{}-{nonce}-{seq}", std::process::id()));
                fs::create_dir(&scratch).expect("create synthetic fixture");
                let fixture = Self(scratch);
                for name in ["full", "full/nested", "full-other"] {
                    fs::create_dir(fixture.0.join(name)).unwrap();
                }
                fixture
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                for name in ["full/nested", "full-original/nested", "full", "full-original", "full-other"] {
                    let path = self.0.join(name);
                    if path.is_dir() {
                        fs::remove_dir(path).expect("remove synthetic test directory");
                    }
                }
                fs::remove_dir(&self.0).expect("remove synthetic fixture");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn command_preflight_requires_the_original_full_access_directory() {
        use std::fs;
        let fixture = command_fixture::Fixture::new();

        let full = fixture.0.join("full").to_str().unwrap().to_owned();
        let child = fixture.0.join("full/nested").to_str().unwrap().to_owned();
        let read_only = fixture.0.join("full-other").to_str().unwrap().to_owned();
        let outside = fixture.0.to_str().unwrap();
        assert!(CommandRoots::from_paths(std::slice::from_ref(&full), std::slice::from_ref(&full)).is_err());
        assert!(CommandRoots::from_paths(std::slice::from_ref(&full), std::slice::from_ref(&child)).is_err());
        assert!(CommandRoots::from_paths(std::slice::from_ref(&child), std::slice::from_ref(&full)).is_err());
        assert!(CommandRoots::from_paths(&vec![full.clone(); 16], std::slice::from_ref(&read_only)).is_err());
        let read_only = [read_only];
        let roots = CommandRoots::from_paths(std::slice::from_ref(&full), &read_only).unwrap();
        let no_full = CommandRoots::from_paths(&[], &read_only).unwrap();
        let prepare = |roots: &CommandRoots, cwd: &str| {
            EffectPlan::prepare_command(roots, CALL, CommandWait { cwd, ..sample(&[]) })
                .map(|_| ())
        };
        assert_eq!(prepare(&roots, &full), Ok(()));
        assert_eq!(prepare(&roots, &child), Ok(()));
        assert_eq!(prepare(&roots, &read_only[0]), Err("FullScopeRequired"));
        assert_eq!(prepare(&roots, outside), Err("FullScopeRequired"));
        assert_eq!(prepare(&no_full, &read_only[0]), Err("FullScopeRequired"));
        fs::rename(&full, fixture.0.join("full-original")).unwrap();
        fs::create_dir(&full).unwrap();
        assert_eq!(prepare(&roots, &full), Err("FullScopeRequired"));
    }

    #[cfg(windows)]
    #[test]
    fn synthetic_owner_broker_distinguishes_admission_from_launch_and_reply_loss() {
        use super::super::{MAX_REPLY, MAX_REQUEST, VERSION, decode_frame, encode_frame};

        #[derive(Clone, Copy)]
        enum Decision { Approved, Rejected, Closed, Expired, Waiting }

        #[derive(Default)]
        struct FakeBroker {
            requests: usize,
            simulated_launches: usize,
        }

        impl FakeBroker {
            fn submit(&mut self, frame: &[u8], decision: Decision) -> Vec<u8> {
                self.requests += 1;
                let packet = decode_frame(frame, MAX_REQUEST).unwrap();
                assert_eq!(packet["arguments"]["request_id"], REQUEST);
                assert_eq!(packet["action"], "run_command_wait");
                assert_eq!(packet["call_id"], CALL);
                let pending = "2".repeat(32);
                let result = match decision {
                    Decision::Approved => {
                        self.simulated_launches += 1;
                        json!({"status":"RUNNING","session_id":SESSION,"request_id":REQUEST})
                    }
                    Decision::Rejected => json!({"status":"DENIED","request_id":REQUEST}),
                    Decision::Waiting => json!({"status":"PENDING","pending_id":pending,"request_id":REQUEST}),
                    Decision::Closed | Decision::Expired => json!({
                        "status":"TIMED_OUT", "reason": if matches!(decision, Decision::Closed) {"CLOSED"} else {"EXPIRED"},
                        "stage":"FIRST_GUI", "approval_state":"EXPIRED", "launch_outcome":"NOT_STARTED",
                        "required_action":"REPORT_AND_WAIT", "auto_retry":false, "session_id":null,
                        "request_id":REQUEST, "pending_id":pending,
                    }),
                };
                encode_frame(&json!({
                    "v":VERSION, "action":packet["action"], "call_id":packet["call_id"], "result":result,
                }), MAX_REPLY).unwrap()
            }
        }

        let fixture = command_fixture::Fixture::new();
        let full = fixture.0.join("full").to_str().unwrap().to_owned();
        let read_only = fixture.0.join("full-other").to_str().unwrap().to_owned();
        let roots = CommandRoots::from_paths(
            std::slice::from_ref(&full), std::slice::from_ref(&read_only),
        ).unwrap();
        let prepare = |cwd| EffectPlan::prepare_command(&roots, CALL, CommandWait { cwd, ..sample(&[]) });

        let mut broker = FakeBroker::default();
        let outside = prepare(&read_only).map(|plan| broker.submit(plan.frame(), Decision::Approved));
        assert_eq!(outside, Err("FullScopeRequired"));
        assert_eq!((broker.requests, broker.simulated_launches), (0, 0));

        let unavailable = prepare(&full).unwrap().finish(Err(ExchangeError::BeforeSend));
        assert_eq!(unavailable["status"], "UNAVAILABLE");
        assert_eq!((broker.requests, broker.simulated_launches), (0, 0));

        for (decision, status, reason, launches, lose_reply) in [
            (Decision::Approved, "RUNNING", None, 1, false),
            (Decision::Rejected, "DENIED", None, 0, false),
            (Decision::Closed, "TIMED_OUT", Some("CLOSED"), 0, false),
            (Decision::Expired, "TIMED_OUT", Some("EXPIRED"), 0, false),
            (Decision::Waiting, "PENDING", None, 0, false),
            (Decision::Approved, "OUTCOME_UNKNOWN", None, 1, true),
        ] {
            let mut broker = FakeBroker::default();
            let plan = prepare(&full).unwrap();
            let frame = broker.submit(plan.frame(), decision);
            let reply = if lose_reply { Err(ExchangeError::Unconfirmed) } else { Ok(frame.as_slice()) };
            let result = plan.finish(reply);
            assert_eq!(result["status"], status);
            assert_eq!(result["request_id"], REQUEST);
            assert_eq!(result["reason"].as_str(), reason);
            assert_eq!((broker.requests, broker.simulated_launches), (1, launches));
            if matches!(decision, Decision::Waiting) { assert_eq!(result["pending_id"], "2".repeat(32)); }
            if lose_reply { assert_eq!(result["auto_retry"], false); }
        }
    }

    #[cfg(windows)]
    #[test]
    fn disposable_create_plan_checks_absence_and_binds_the_complete_review() {
        use super::super::{MAX_REPLY, VERSION, decode_frame, encode_frame, text_create::TextCreatePlan};
        use crate::read_files::FullAccessRoots;
        use sha2::{Digest, Sha256};
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let full = fixture.0.join("full");
        let full_str = full.to_str().unwrap();
        let read_only = fixture.0.join("full-other");
        let readonly_str = read_only.to_str().unwrap();
        let roots = FullAccessRoots::from_paths(&[full_str.into()], &[readonly_str.into()]).unwrap();
        let path = full.join("owner-edit-pilot-new.txt");
        let path_str = path.to_str().unwrap();
        let content = "\u{65e5}\u{672c}\r\nsecond line\n";
        let prepare = || TextCreatePlan::prepare(&roots, full_str, CALL, path_str, content).unwrap();
        let plan = prepare();
        let packet = decode_frame(plan.frame(), MAX_REPLY).unwrap();
        assert_eq!(packet, json!({
            "action":"request_text_create","v":VERSION,"call_id":CALL,
            "arguments":{"path":path_str,"content":content,"request_id":CALL},
        }));
        let reply = |id, result| encode_frame(&json!({
            "v":VERSION,"action":"request_text_create","call_id":id,"result":result,
        }), MAX_REPLY).unwrap();
        let pending = "2".repeat(32);
        let digest = crate::read_files::hex_digest(&Sha256::digest(content.as_bytes()));
        let accepted = json!({"status":"REVIEW","pending_id":pending,"new_sha256":digest});
        assert_eq!(plan.finish(Ok(&reply(CALL, accepted.clone()))), accepted);
        for malformed in [
            reply(CALL, json!({"status":"REVIEW","pending_id":pending,"new_sha256":"0".repeat(64)})),
            reply(CALL, json!({"status":"REVIEW","pending_id":"invalid","new_sha256":digest})),
            reply(REQUEST, accepted.clone()),
            encode_frame(&json!({
                "v":VERSION,"action":"request_text_edit","call_id":CALL,"result":accepted,
            }), MAX_REPLY).unwrap(),
        ] {
            let result = prepare().finish(Ok(&malformed));
            assert_eq!(result, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
                "call_id":CALL,"auto_retry":false}));
        }
        let busy = reply(CALL, json!({"status":"BUSY"}));
        assert_eq!(prepare().finish(Ok(&busy)), json!({"status":"BUSY","auto_retry":false}));
        let lost = prepare().finish(Err(ExchangeError::Unconfirmed));
        assert_eq!(lost["status"], "OUTCOME_UNKNOWN");
        assert_eq!(lost["auto_retry"], false);
        assert_eq!(prepare().finish(Err(ExchangeError::BeforeSend))["status"], "UNAVAILABLE");
        assert!(matches!(TextCreatePlan::prepare(&roots, full_str, CALL, path_str, &"\u{65e5}".repeat(6000)),
            Err("IncompleteCreateReview")));
        let outside = read_only.join("owner-edit-pilot-new.txt");
        assert!(matches!(TextCreatePlan::prepare(&roots, readonly_str, CALL, outside.to_str().unwrap(), content),
            Err("FullScopeRequired")));
        for refused in ["bad.txt", "nested/owner-edit-pilot-new.txt"] {
            assert!(matches!(TextCreatePlan::prepare(&roots, full_str, CALL, full.join(refused).to_str().unwrap(), content),
                Err("InvalidDisposableCreateTarget")));
        }
        assert!(!path.exists());

        let existing = full.join("owner-edit-pilot-existing.txt");
        fs::write(&existing, b"unchanged").unwrap();
        let overwrite = TextCreatePlan::prepare(&roots, full_str, CALL, existing.to_str().unwrap(), content);
        let observed = fs::read(&existing);
        fs::remove_file(existing).unwrap();
        assert!(matches!(overwrite, Err("CreateTargetUnavailable")));
        assert_eq!(observed.unwrap(), b"unchanged");
    }

    #[cfg(windows)]
    #[test]
    fn disposable_text_edit_requires_the_current_digest_before_framing() {
        use super::super::{MAX_REPLY, VERSION, decode_frame, encode_frame, text_review::{TextEditPlan, TextEditPreparation}};
        use crate::read_files::{FullAccessRoots, hex_digest};
        use sha2::{Digest, Sha256};
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let full = fixture.0.join("full");
        let path = full.join("owner-edit-pilot-before.txt");
        let full_str = full.to_str().unwrap();
        let path_str = path.to_str().unwrap();
        let roots = FullAccessRoots::from_paths(&[full_str.into()], &[]).unwrap();
        let old = "first\r\nunchanged\r\n";
        let new = "revised \u{65e5}\r\nunchanged\r\n";
        let old_sha = hex_digest(&Sha256::digest(old.as_bytes()));
        let new_sha = hex_digest(&Sha256::digest(new.as_bytes()));
        fs::write(&path, old).unwrap();
        let changed = TextEditPlan::prepare(&roots, full_str, CALL, path_str, new, &old_sha);
        let unchanged = TextEditPlan::prepare(&roots, full_str, CALL, path_str, old, &old_sha);
        let stale = TextEditPlan::prepare(&roots, full_str, CALL, path_str, new, &"0".repeat(64));
        let unscoped = FullAccessRoots::from_paths(&[], &[full_str.into()]).unwrap();
        let readonly = TextEditPlan::prepare(&unscoped, full_str, CALL, path_str, new, &old_sha);
        let observed = fs::read(&path);
        fs::remove_file(path.clone()).unwrap();
        assert_eq!(observed.unwrap(), old.as_bytes());
        assert!(matches!(stale, Err("STALE_SHA256")));
        assert!(matches!(readonly, Err("FullScopeRequired")));
        assert!(matches!(unchanged, Ok(TextEditPreparation::Unchanged { old_sha256 }) if old_sha256 == old_sha));
        let Ok(TextEditPreparation::Review(plan)) = changed else { panic!("expected bound edit review") };
        let envelope = decode_frame(plan.frame(), MAX_REPLY).unwrap();
        assert_eq!(envelope, json!({
            "v":VERSION,"action":"request_text_edit","call_id":CALL,
            "arguments":{"path":path_str,"content":new,"expected_sha256":old_sha,"request_id":CALL},
        }));
        let reply = encode_frame(&json!({
            "v":VERSION,"action":"request_text_edit","call_id":CALL,
            "result":{"status":"REVIEW","pending_id":"2".repeat(32),"old_sha256":old_sha,"new_sha256":new_sha},
        }), MAX_REPLY).unwrap();
        assert_eq!(plan.finish(Ok(&reply))["status"], "REVIEW");
    }

    #[cfg(windows)]
    #[test]
    fn offline_directory_create_and_file_move_require_current_full_scope() {
        use super::super::{MAX_REPLY, MAX_REQUEST, VERSION, decode_frame, encode_frame, fs_plan::{FsPlan, FsRequest}};
        use crate::read_files::FullAccessRoots;
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let full = fixture.0.join("full");
        let full_str = full.to_str().unwrap();
        let readonly = fixture.0.join("full-other");
        let roots = FullAccessRoots::from_paths(&[full_str.into()], &[readonly.to_str().unwrap().into()]).unwrap();
        let source = full.join("source.txt");
        let destination = full.join("destination.txt");
        let directory = full.join("new_dir");
        let read_only_item = readonly.join("destination.txt");
        let missing_parent = full.join("missing/new_dir");
        let protected = full.join("sample.env");
        let source_text = source.to_str().unwrap();
        let dest_text = destination.to_str().unwrap();
        let directory_text = directory.to_str().unwrap();

        let create = |path| FsPlan::prepare(&roots, CALL, FsRequest::CreateDirectory { path });
        let move_file = |source, destination| FsPlan::prepare(&roots, CALL, FsRequest::MoveFile { source, destination });
        let create_plan = create(directory_text).unwrap();
        let missing = create(missing_parent.to_str().unwrap());
        let denied = create(read_only_item.to_str().unwrap());
        let protected = create(protected.to_str().unwrap());
        let exists = create(full.join("nested").to_str().unwrap());
        let missing_source = move_file(dest_text, directory_text);
        let directory_source = move_file(full_str, dest_text);
        fs::write(&source, b"original bytes").unwrap();
        let move_plan = move_file(source_text, dest_text);
        let no_overwrite = move_file(source_text, source_text);
        let read_only_destination = move_file(source_text, read_only_item.to_str().unwrap());
        let observed = fs::read(&source);
        fs::remove_file(&source).unwrap();
        assert_eq!(observed.unwrap(), b"original bytes");
        assert!(matches!(missing, Err("FullScopeRequired")));
        assert!(matches!(denied, Err("FullScopeRequired")));
        assert!(matches!(protected, Err("InvalidDestination")));
        assert!(matches!(exists, Err("DestinationUnavailable")));
        assert!(matches!(missing_source, Err("MoveSourceUnavailable")));
        assert!(matches!(directory_source, Err("MoveSourceUnavailable")));
        assert!(matches!(no_overwrite, Err("DestinationUnavailable")));
        assert!(matches!(read_only_destination, Err("FullScopeRequired")));
        assert!(!directory.exists() && !destination.exists() && !read_only_item.exists());

        for (plan, action, args, success) in [
            (create_plan, "create_directory", json!({"path":directory_text}), "CREATED_LOCAL_DEV"),
            (move_plan.unwrap(), "move_file", json!({"source":source_text,"destination":dest_text}), "MOVED_LOCAL_DEV"),
        ] {
            let request = decode_frame(plan.frame(), MAX_REQUEST).unwrap();
            assert_eq!(request, json!({"v":VERSION,"action":action,"call_id":CALL,"arguments":args}));
            let good = json!({"status":success,"outcome":"VERIFIED_LOCAL_DEV"});
            let reply = encode_frame(&json!({
                "v":VERSION,"action":action,"call_id":CALL,"result":good,
            }), MAX_REPLY).unwrap();
            assert_eq!(plan.finish(Ok(&reply)), good);
        }
    }

    #[cfg(windows)]
    #[test]
    fn file_create_checks_utf8_byte_limit_and_preserves_exact_content() {
        use super::super::{MAX_REPLY, VERSION, decode_frame, encode_frame, fs_plan::{FsPlan, FsRequest}};
        use crate::read_files::FullAccessRoots;
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let full = fixture.0.join("full");
        let read_only = fixture.0.join("full-other");
        let roots = FullAccessRoots::from_paths(
            &[full.to_str().unwrap().into()], &[read_only.to_str().unwrap().into()],
        ).unwrap();
        let destination = full.join("create.txt");
        let path = destination.to_str().unwrap();
        let prepare = |path, content| FsPlan::prepare(&roots, CALL, FsRequest::CreateFile { path, content });
        let limit = "\u{00e9}".repeat(32_768);
        let above_limit = format!("{limit}x");
        for content in ["", "first\r\n\u{65e5}\0\r\n", limit.as_str()] {
            let plan = prepare(path, content).unwrap();
            let request = decode_frame(plan.frame(), MAX_REPLY).unwrap();
            let expected = json!({"v":VERSION,"call_id":CALL,"action":"create_file",
                                  "arguments":{"path":path,"content":content}});
            assert!(request == expected, "create_file frame did not preserve the content");
            let result = json!({"status":"CREATED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"});
            let reply = encode_frame(&json!({
                "v":VERSION,"action":"create_file","call_id":CALL,"result":result,
            }), MAX_REPLY).unwrap();
            assert_eq!(plan.finish(Ok(&reply)), result);
        }
        assert!(matches!(prepare(path, &above_limit), Err("InvalidCreateSize")));
        assert!(!destination.exists());
        let read_only_path = read_only.join("new.txt");
        assert!(matches!(prepare(read_only_path.to_str().unwrap(), ""), Err("FullScopeRequired")));

        fs::write(&destination, b"existing").unwrap();
        let collision = prepare(path, "different");
        let observed = fs::read(&destination);
        fs::remove_file(&destination).unwrap();
        assert!(matches!(collision, Err("DestinationUnavailable")));
        assert_eq!(observed.unwrap(), b"existing");
    }

    #[cfg(windows)]
    #[test]
    fn source_patch_refuses_a_standard_build_directory_without_touching_the_file() {
        use super::super::fs_plan::{FsPlan, FsRequest};
        use crate::read_files::{FullAccessRoots, hex_digest};
        use sha2::{Digest, Sha256};
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let directory = fixture.0.join("full");
        let path = directory.join("sample.rs");
        let roots = FullAccessRoots::from_paths(&[directory.to_str().unwrap().into()], &[]).unwrap();
        let before = b"fn anchor() {}\r\n";
        let digest = hex_digest(&Sha256::digest(before));
        fs::write(&path, before).unwrap();
        let request = FsRequest::SourcePatch {
            path: path.to_str().unwrap(), old_text: "anchor", new_text: "changed", expected_sha256: &digest,
        };
        let plan = FsPlan::prepare(&roots, CALL, request);
        let after = fs::read(&path);
        fs::remove_file(path).unwrap();
        assert!(matches!(plan, Err("PREVIEW_REJECTED")));
        assert_eq!(after.unwrap(), before);
    }

    #[cfg(windows)]
    #[test]
    fn ordinary_command_stop_and_task_keep_original_correlation_and_python_payloads() {
        use super::super::{MAX_REPLY, MAX_REQUEST, VERSION, decode_frame, encode_frame};
        use crate::task_presets;
        let fixture = command_fixture::Fixture::new();
        let full = fixture.0.join("full");
        let read_only = fixture.0.join("full-other");
        let full = full.to_str().unwrap().to_owned();
        let read_only = read_only.to_str().unwrap().to_owned();
        let roots = CommandRoots::from_paths(std::slice::from_ref(&full), std::slice::from_ref(&read_only)).unwrap();
        let argv = vec!["--synthetic".to_owned()];
        let executable = r"D:\Synthetic\sample.exe";
        let command = |cwd| CommandSubmit {
            executable, argv: &argv, cwd, timeout: 5.0, output_limit: 8192,
            background: false, request_id: REQUEST,
        };
        let submit = || EffectPlan::prepare_submission(&roots, CALL, command(&full)).unwrap();
        assert!(matches!(EffectPlan::prepare_submission(&roots, CALL, command(&read_only)), Err("FullScopeRequired")));
        let packet = |plan: &EffectPlan<'_>| decode_frame(plan.frame(), MAX_REQUEST).unwrap();
        assert_eq!(packet(&submit()), json!({
            "v":VERSION,"action":"run_command","call_id":CALL,"arguments":{
                "executable":executable,"argv":argv,"cwd":full,"timeout":5.0,"output_limit":8192,
                "request_id":REQUEST,"background":false,
            },
        }));
        let reply = |action, result| encode_frame(&json!({
            "v":VERSION,"action":action,"call_id":CALL,"result":result,
        }), MAX_REPLY).unwrap();
        let valid_review = json!({"status":"REVIEW","request_id":REQUEST,"pending_id":"2".repeat(32)});
        assert_eq!(submit().finish(Ok(&reply("run_command", valid_review.clone()))), valid_review);
        let too_long = CommandSubmit { timeout: 30.01, ..command(&full) };
        assert!(matches!(EffectPlan::prepare_submission(&roots, CALL, too_long), Err("InvalidCommandRequest")));
        let background = || EffectPlan::prepare_submission(&roots, CALL, CommandSubmit {
            background:true, timeout:30.01, ..command(&full)
        }).unwrap();
        assert_eq!(packet(&background())["arguments"]["background"], true);
        let started = json!({"status":"RUNNING","request_id":REQUEST,"session_id":SESSION});
        assert_eq!(background().finish(Ok(&reply("run_command", started.clone()))), started);
        let bad_start = json!({"status":"RUNNING","request_id":REQUEST,"session_id":REQUEST});
        let client_result = background().finish(Ok(&reply("run_command", bad_start)));
        assert_eq!(client_result["status"], "OUTCOME_UNKNOWN");
        assert_eq!(client_result["request_id"], REQUEST);
        let missing = json!({"status":"REVIEW","request_id":REQUEST});
        assert_eq!(submit().finish(Ok(&reply("run_command", missing)))["status"], "OUTCOME_UNKNOWN");
        let stop = || EffectPlan::new(CALL, EffectRequest::Stop { session_id: SESSION }).unwrap();
        assert_eq!(packet(&stop()), json!({
            "v":VERSION,"action":"stop_process","call_id":CALL,"arguments":{"session_id":SESSION},
        }));
        assert!(matches!(EffectPlan::new(CALL, EffectRequest::Stop { session_id: REQUEST }),
            Err(InvalidCall::InvalidIdentifier)));
        let cancelling = json!({"status":"CANCELLING","session_id":SESSION});
        assert_eq!(stop().finish(Ok(&reply("stop_process", cancelling.clone()))), cancelling);
        let wrong = json!({"status":"CANCELLING","session_id":"4".repeat(48)});
        let stopped = stop().finish(Ok(&reply("stop_process", wrong)));
        assert_eq!(stopped["status"], "OUTCOME_UNKNOWN");
        assert_eq!(stopped["session_id"], SESSION);
        assert_eq!(stopped["auto_retry"], false);
        assert_eq!(stop().finish(Err(ExchangeError::Unconfirmed)), stopped);

        let make_presets = |cwd| task_presets::parse(&serde_json::to_vec(&json!({"tasks":[{
            "name":"check","description":"Synthetic fixture","cwd":cwd,"executable":executable,
            "argv":argv,"timeout":5.0,"output_limit":8192,
        }]})).unwrap()).unwrap();
        let presets = make_presets(&full);
        let outside = make_presets(&read_only);
        let task = EffectPlan::prepare_task(&roots, CALL, &presets, "check", 50.0, REQUEST).unwrap();
        assert_eq!(packet(&task), json!({
            "v":VERSION,"action":"run_command_wait","call_id":CALL,"arguments":{
                "executable":executable,"argv":argv,"cwd":full,"timeout":5.0,"output_limit":8192,
                "request_id":REQUEST,"wait_seconds":50.0,
            },
        }));
        assert!(matches!(EffectPlan::prepare_task(&roots, CALL, &presets, "missing", 50.0, REQUEST), Err("UnknownTask")));
        assert!(matches!(EffectPlan::prepare_task(&roots, CALL, &outside, "check", 50.0, REQUEST), Err("FullScopeRequired")));
        assert!(matches!(EffectPlan::prepare_task(&roots, CALL, &presets, "check", 91.0, REQUEST), Err("InvalidCommandRequest")));
    }

    #[cfg(windows)]
    #[test]
    fn owner_roots_snapshot_skips_native_missing_directories_but_refuses_a_file() {
        use crate::read_files::allowed_roots_config::{AllowedRootsConfig, ConfigSource};
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let checkout = fixture.0.to_str().unwrap();
        let full = fixture.0.join("full");
        let read = fixture.0.join("full-other");
        let missing = fixture.0.join("missing");
        let file = fixture.0.join("not-a-directory.txt");
        let load = |bytes| AllowedRootsConfig::startup(checkout, ConfigSource::Bytes(bytes));
        let config = format!("{}\nread: {}\n{}\n", full.display(), read.display(), missing.display());
        let result = load(config.as_bytes()).unwrap();
        assert_eq!(result.full(), [full.to_str().unwrap()]);
        assert_eq!(result.read_only(), [read.to_str().unwrap()]);
        assert_eq!(result.skipped(), [3]);
        let fallback = AllowedRootsConfig::startup(checkout, ConfigSource::Missing).unwrap();
        assert_eq!(fallback.full(), [checkout]);

        fs::write(&file, b"synthetic").unwrap();
        let invalid = format!("{}\n{}\n", full.display(), file.display());
        let refused = load(invalid.as_bytes()).unwrap_err();
        fs::remove_file(file).unwrap();
        assert_eq!(refused.line, 2);
        assert_eq!(refused.reason, "folder inaccessible, linked or not a directory");
    }

    #[cfg(windows)]
    #[test]
    fn owner_config_reads_only_the_fixed_file_after_checking_the_checkout() {
        use crate::read_files::allowed_roots_config::{AllowedRootsConfig, ConfigError};
        use std::fs;

        let fixture = command_fixture::Fixture::new();
        let checkout = fixture.0.join("full");
        let profile = fixture.0.join("full-other");
        let hidden = profile.join(".config");
        let settings = hidden.join("sora-commander");
        let path = settings.join("allowed-roots.txt");
        let read = |checkout| AllowedRootsConfig::read_startup(checkout, profile.to_str().unwrap());
        let fallback = read(checkout.to_str().unwrap());
        fs::create_dir(&hidden).unwrap();
        fs::create_dir(&settings).unwrap();
        fs::write(&path, format!("read: {}\n", checkout.display())).unwrap();
        let configured = read(checkout.to_str().unwrap());
        let invalid = read("relative");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let refused = read(checkout.to_str().unwrap());
        for dir in [&path, &settings, &hidden] {
            fs::remove_dir(dir).unwrap();
        }
        assert_eq!(fallback.unwrap().full(), [checkout.to_str().unwrap()]);
        assert_eq!(configured.unwrap().read_only(), [checkout.to_str().unwrap()]);
        assert_eq!(invalid, Err(ConfigError { line:0, reason:"absolute local path required" }));
        assert_eq!(refused, Err(ConfigError { line:0, reason:"configuration unavailable or invalid" }));
    }

    fn unhex(value: &str) -> Vec<u8> {
        (0..value.len()).step_by(2)
            .map(|offset| u8::from_str_radix(&value[offset..offset + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn matches_python_command_and_stop_frames_and_effect_observations() {
        let fixtures: Vec<Value> = serde_json::from_str(
            include_str!("../tests/broker_effect_vectors.json"),
        ).unwrap();
        let args = ["--synthetic".to_owned(), "\u{65e5}\u{672c}".to_owned()];
        for row in fixtures {
            let wait_seconds = row["wait_seconds"].as_f64().unwrap();
            let request = if row["action"] == "run_command_wait" {
                EffectRequest::CommandWait(CommandWait { wait_seconds, ..sample(&args) })
            } else {
                EffectRequest::StopWait { session_id: SESSION, wait_seconds }
            };
            let plan = EffectPlan::new(CALL, request).unwrap();
            let expected_frame = unhex(row["request"].as_str().unwrap());
            assert!(plan.frame() == expected_frame, "effect frame differs in {}", row["case"]);
            let reply_bytes = row["reply"].as_str().map(unhex);
            let reply = match row["fault"].as_str() {
                Some("before-send") => Err(ExchangeError::BeforeSend),
                Some("unconfirmed") => Err(ExchangeError::Unconfirmed),
                _ => Ok(reply_bytes.as_deref().unwrap()),
            };
            let observed = plan.finish(reply);
            if matches!(row["case"].as_str(), Some("deny" | "pending")) {
                // The Python client attaches a local request ID to these
                // synthetic replies. Require the ID on the wire for effects.
                assert_eq!(observed["status"], "OUTCOME_UNKNOWN", "{}", row["case"]);
                assert_eq!(observed["request_id"], REQUEST);
                assert_eq!(observed["auto_retry"], false);
            } else if matches!(row["case"].as_str(), Some("stop-still-running" | "stop-exited")) {
                let legacy_status = if row["case"] == "stop-still-running" { "RUNNING" } else { "EXITED" };
                assert_eq!(row["expected"]["status"], legacy_status);
                assert_eq!(observed, stop_unconfirmed(), "{}", row["case"]);
            } else if matches!(row["case"].as_str(), Some("stop-lost" | "stop-mismatched-exchange")) {
                let mut expected = row["expected"].clone();
                assert!(expected.get("session_id").is_none());
                expected["session_id"] = json!(SESSION);
                assert_eq!(observed, expected, "{}", row["case"]);
            } else {
                assert_eq!(observed, row["expected"], "{}", row["case"]);
            }
        }
    }

    #[test]
    fn denies_bad_limits_identifiers_paths_and_batch_arguments_before_framing() {
        assert!(matches!(EffectPlan::new(CALL, EffectRequest::StopWait { session_id: REQUEST, wait_seconds: 0.0 }),
                         Err(InvalidCall::InvalidIdentifier)));
        let args = ["valid".to_owned()];
        for command in [
            CommandWait { timeout: 0.0, ..sample(&args) },
            CommandWait { wait_seconds: 90.1, ..sample(&args) },
            CommandWait { executable: "relative.exe", ..sample(&args) },
            CommandWait { cwd: r"D:\Bad\..\Synthetic", ..sample(&args) },
            CommandWait { output_limit: 127, ..sample(&args) },
        ] {
            assert!(matches!(EffectPlan::new(CALL, EffectRequest::CommandWait(command)), Err(InvalidCall::InvalidFrame)));
        }
        let args = ["bad&argument".to_owned()];
        assert!(EffectPlan::new(CALL, EffectRequest::CommandWait(CommandWait {
            executable: r"D:\Synthetic\test.cmd", ..sample(&args)
        })).is_err());
        let long = ["a".repeat(8192)];
        assert!(EffectPlan::new(CALL, EffectRequest::CommandWait(sample(&long))).is_err());
    }

    #[test]
    fn cannot_infer_pending_correlation_or_stop_another_session_from_a_reply() {
        use super::super::{MAX_REPLY, VERSION, encode_frame};
        let args = Vec::new();
        let command = EffectPlan::new(CALL, EffectRequest::CommandWait(sample(&args))).unwrap();
        for result in [
            json!({"status":"DENIED","request_id":REQUEST}),
            json!({"status":"PENDING","request_id":REQUEST,"pending_id":"5".repeat(32)}),
        ] {
            let frame = encode_frame(&json!({
                "action": "run_command_wait", "call_id": CALL, "v": VERSION, "result": result,
            }), MAX_REPLY).unwrap();
            let plan = EffectPlan::new(CALL, EffectRequest::CommandWait(sample(&args))).unwrap();
            assert_eq!(plan.finish(Ok(&frame)), result);
        }

        for reply_id in [Value::Null, json!("4".repeat(32))] {
            let mut result = json!({"status":"PENDING","pending_id":"5".repeat(32)});
            if !reply_id.is_null() {
                result["request_id"] = reply_id;
            }
            let frame = encode_frame(&json!({
                "action": "run_command_wait", "call_id": CALL, "v": VERSION, "result": result,
            }), MAX_REPLY).unwrap();
            let plan = EffectPlan::new(CALL, EffectRequest::CommandWait(sample(&args))).unwrap();
            let outcome = plan.finish(Ok(&frame));
            assert_eq!(outcome["status"], "OUTCOME_UNKNOWN");
            assert_eq!(outcome["request_id"], REQUEST);
            assert_eq!(outcome["auto_retry"], false);
        }

        let absent_pending = encode_frame(&json!({
            "action": "run_command_wait", "call_id": CALL, "v": VERSION, "result": {"status": "PENDING", "request_id": REQUEST},
        }), MAX_REPLY).unwrap();
        let outcome = command.finish(Ok(&absent_pending));
        assert_eq!(outcome["status"], "OUTCOME_UNKNOWN");
        assert_eq!(outcome["request_id"], REQUEST);
        assert_eq!(outcome["auto_retry"], false);

        let stop = EffectPlan::new(CALL, EffectRequest::StopWait { session_id: SESSION, wait_seconds: 0.0 }).unwrap();
        let mut other = stop_output("CANCELLING", "CANCELLING");
        other["session_id"] = json!("4".repeat(48));
        let wrong_target = stop_reply(true, &other);
        let outcome = stop.finish(Ok(&wrong_target));
        assert_eq!(outcome["status"], "OUTCOME_UNKNOWN");
        assert_eq!(outcome["session_id"], SESSION);
        assert_eq!(outcome["auto_retry"], false);
    }
}
