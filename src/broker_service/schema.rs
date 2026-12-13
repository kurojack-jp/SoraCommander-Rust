use serde_json::{Map, Value};

use crate::{activity::Query, broker_wire::{lower_hex_id, text_review::SourceAction, window_action::WindowAction as WindowRoute}};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Activity, Run, RunWait, SendInput, AwaitCommand, Review, Request, Read, AwaitOutput, Stop, StopWait,
    List, PreviousList, PreviousOutput, Status, Recovery, CreateDirectory, CreateFile, MoveFile,
    SourcePatch, TextEdit, TextCreate, EditReview, EditRequest, SourceReview(SourceAction), WindowAction(WindowRoute),
}

use Action::*;

pub(super) struct Schema {
    pub(super) action: Action,
    pub(super) name: &'static str,
    pub(super) required: &'static [&'static str],
    pub(super) optional: &'static [&'static str],
}

const COMMAND: &[&str] = &["executable", "argv", "cwd", "request_id"];
const SESSION: &[&str] = &["session_id"];
const PENDING: &[&str] = &["pending_id"];
const REQUEST: &[&str] = &["request_id"];
const WAIT: &[&str] = &["wait_seconds"];
const NONE: &[&str] = &[];

const fn source_schema(action: SourceAction) -> Schema {
    Schema { action: SourceReview(action), name: action.name(), required: action.fields(), optional: NONE }
}

const fn window_schema(action: WindowRoute) -> Schema {
    Schema {action:WindowAction(action),name:action.name(),required:action.required(),optional:action.optional()}
}
pub(super) const SCHEMAS: &[Schema] = &[
    Schema { action: Activity, name: "activity", required: &["mode"], optional: &["id", "limit"] },
    Schema { action: Run, name: "run_command", required: &["executable", "argv", "cwd", "request_id", "background"], optional: &["timeout", "output_limit", "interactive"] },
    Schema { action: RunWait, name: "run_command_wait", required: COMMAND, optional: &["timeout", "output_limit", "wait_seconds"] },
    Schema { action: SendInput, name: "send_input", required: &["session_id", "input_text", "input_id"], optional: NONE },
    Schema { action: AwaitCommand, name: "await_command_result", required: PENDING, optional: WAIT },
    Schema { action: Review, name: "review_status", required: PENDING, optional: NONE },
    Schema { action: Request, name: "request_status", required: REQUEST, optional: NONE },
    Schema { action: Read, name: "read_process_output", required: SESSION, optional: &["offset"] },
    Schema { action: AwaitOutput, name: "await_process_output", required: SESSION, optional: WAIT },
    Schema { action: Stop, name: "stop_process", required: SESSION, optional: NONE },
    Schema { action: StopWait, name: "stop_process_wait", required: SESSION, optional: WAIT },
    Schema { action: List, name: "list_sessions", required: NONE, optional: NONE },
    Schema { action: PreviousList, name: "previous_sessions", required: NONE, optional: NONE },
    Schema { action: PreviousOutput, name: "previous_output", required: NONE, optional: SESSION },
    Schema { action: Status, name: "status", required: NONE, optional: NONE },
    Schema { action: Recovery, name: "recovery_overview", required: NONE, optional: NONE },
    Schema { action: CreateDirectory, name: "create_directory", required: &["path"], optional: NONE },
    Schema { action: CreateFile, name: "create_file", required: &["path", "content"], optional: NONE },
    Schema { action: MoveFile, name: "move_file", required: &["source", "destination"], optional: NONE },
    Schema { action: SourcePatch, name: "request_source_patch_dev", required: &["path", "old_text", "new_text", "expected_sha256"], optional: NONE },
    Schema { action: TextEdit, name: "request_text_edit", required: &["path", "content", "expected_sha256", "request_id"], optional: NONE },
    Schema { action: TextCreate, name: "request_text_create", required: &["path", "content", "request_id"], optional: NONE },
    Schema { action: EditReview, name: "edit_review_status", required: PENDING, optional: NONE },
    Schema { action: EditRequest, name: "edit_request_status", required: REQUEST, optional: NONE },
    source_schema(SourceAction::Create),
    source_schema(SourceAction::Patch),
    source_schema(SourceAction::Status),
    source_schema(SourceAction::Cancel),
    window_schema(WindowRoute::Request),
    window_schema(WindowRoute::Status),
];

pub(super) fn get(name: &str) -> Option<&'static Schema> {
    SCHEMAS.iter().find(|schema| schema.name == name)
}

impl Schema {
    pub(super) fn accepts(&self, arguments: &Map<String, Value>) -> bool {
        if let WindowAction(action) = self.action { return action.accepts(arguments); }
        if let SourceReview(action) = self.action {
            return action.accepts(arguments);
        }
        self.required.iter().all(|key| arguments.contains_key(*key))
            && arguments.keys().all(|key| self.required.contains(&key.as_str()) || self.optional.contains(&key.as_str()))
            && if self.action == Activity { Query::parse(arguments).is_some() } else { arguments.iter().all(|(key, value)| field(key, value)) }
    }
}

pub(super) fn observation_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.is_ascii()
}

fn field(key: &str, value: &Value) -> bool {
    match key {
        "executable" | "cwd" | "path" | "source" | "destination" => value.as_str().is_some_and(|s| !s.is_empty() && !s.contains('\0')),
        "argv" => value.as_array().is_some_and(|items| items.iter().all(Value::is_string)),
        "request_id" | "input_id" => value.as_str().is_some_and(|id| lower_hex_id(id, 32)),
        "pending_id" => value.as_str().is_some_and(observation_id),
        "session_id" => value.as_str().is_some_and(|id| lower_hex_id(id, 48)),
        "expected_sha256" => value.as_str().is_some_and(|id| lower_hex_id(id, 64)),
        "content" | "old_text" | "new_text" | "input_text" => value.is_string(),
        "background" => value.is_boolean(),
        "interactive" => value.as_bool() == Some(true),
        "offset" => value.is_u64(),
        "output_limit" => value.is_i64() || value.is_u64(),
        "wait_seconds" | "timeout" => value.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}
