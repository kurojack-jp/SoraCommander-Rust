use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::broker_wire::lower_hex_id;

use super::{InvalidMetadata, Query};

pub(super) const SCOPE: &str = "CURRENT_EXECUTION_PROCESS";
pub(super) const MAX_RECORD_BYTES: usize = 2048;
pub(super) const MAX_REPLY_BYTES: usize = 32768;
pub(super) const MAX_MATCHES: usize = 20;
pub(super) const KINDS: [(&str, usize); 3] = [("request_id", 32), ("pending_id", 32), ("session_id", 48)];
pub(super) const STATES: &[&str] = &[
    "PENDING", "REVIEW", "RUNNING", "COMPLETED", "FAILED", "ERROR", "DENY", "DENIED",
    "UNKNOWN", "OUTCOME_UNKNOWN", "BUSY", "CANCELLING", "CANCELLED", "TIMEOUT", "TIMED_OUT",
    "OUTPUT_LIMIT", "OUTPUT_INCOMPLETE", "SENT", "CREATED", "CREATED_LOCAL_DEV", "REPLACED_LOCAL_DEV",
    "UNCHANGED_LOCAL_DEV", "DENY_DUPLICATE_UNKNOWN", "DENY_DUPLICATE_EXPIRED", "DENY_DUPLICATE_CONFLICT",
    "DENY_REPLAY_GUARD_FULL", "DENY_UNPROTECTED_WORKER",
    // Rust-only: a review retired by a session change after
    // approval. Without it, one lock would invalidate activity until restart.
    "DENY_REVIEW_RETIRED",
];
pub(super) const OPERATIONS: &[&str] = &["command", "send_input", "text_edit", "text_create", "inbox_drop", "unknown"];
const SOURCES: &[&str] = &["job", "review", "input", "edit", "retired", "activity_only", "inbox"];
const ACTIONS: &[&str] = &[
    "OBSERVE_EXISTING", "MANUAL_RECONCILIATION", "REPORT_AND_WAIT", "CHOOSE_LABELLED_ID", "CORRECT_READ_ARGUMENTS",
];

pub(super) fn active(state: &str) -> bool {
    matches!(state, "PENDING" | "REVIEW" | "RUNNING" | "CANCELLING")
}

pub(super) fn valid_id(id: &str) -> bool { lower_hex_id(id, 32) || lower_hex_id(id, 48) }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(super) operation_type: String,
    pub(super) request_id: Option<String>,
    pub(super) pending_id: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) state: Option<String>,
    pub(super) review_state: Option<String>,
    pub(super) job_state: Option<String>,
    pub(super) state_source: String,
    pub(super) created_at: Option<String>,
    pub(super) updated_at: Option<String>,
    pub(super) finished_at: Option<String>,
    pub(super) time_basis: String,
    pub(super) next_tool: Option<String>,
    pub(super) next_args: Map<String, Value>,
    pub(super) required_action: String,
    pub(super) auto_retry: bool,
}

impl Record {
    fn command(state: &str, source: &str) -> Self {
        Self {
            operation_type: "command".into(), request_id: None, pending_id: None, session_id: None,
            state: Some(state.into()), review_state: None, job_state: None, state_source: source.into(),
            created_at: None, updated_at: None, finished_at: None, time_basis: "PRODUCER_EVENT".into(),
            next_tool: None, next_args: Map::new(), required_action: "REPORT_AND_WAIT".into(), auto_retry: false,
        }
    }

    pub(crate) fn command_reply(request: &str, pending: Option<&str>, session: Option<&str>, state: &str) -> Self {
        Self { request_id: Some(request.into()), pending_id: pending.map(str::to_owned), session_id: session.map(str::to_owned),
            ..Self::command(state, "activity_only") }
    }

    pub(crate) fn review(request: Option<&str>, pending: &str, session: Option<&str>, state: &str, review_state: Option<&str>) -> Self {
        Self { request_id: request.map(str::to_owned), pending_id: Some(pending.into()), session_id: session.map(str::to_owned),
            review_state: review_state.map(str::to_owned), ..Self::command(state, "review") }
    }

    pub(crate) fn job(request: &str, session: String, state: &str) -> Self {
        Self { request_id: Some(request.into()), session_id: Some(session), job_state: Some(state.into()), ..Self::command(state, "job") }
    }

    pub(crate) fn retired(request: &str, session: Option<String>) -> Self {
        Self { request_id: Some(request.into()), session_id: session, ..Self::command("OUTCOME_UNKNOWN", "retired") }
    }

    pub(crate) fn edit(pending: &str, create: bool, state: &str) -> Self {
        Self { operation_type: if create { "text_create" } else { "text_edit" }.into(),
            pending_id: Some(pending.into()), ..Self::command(state, "edit") }
    }

    pub(super) fn ids(&self) -> [Option<&str>; 3] {
        [self.request_id.as_deref(), self.pending_id.as_deref(), self.session_id.as_deref()]
    }

    pub(super) fn validate(&self) -> Result<(), InvalidMetadata> {
        let [request, pending, session] = self.ids();
        if !OPERATIONS.contains(&self.operation_type.as_str()) || !SOURCES.contains(&self.state_source.as_str())
            || self.ids().into_iter().zip(KINDS).any(|(id, (_, size))| id.is_some_and(|id| !lower_hex_id(id, size)))
            || [&self.state, &self.review_state, &self.job_state].into_iter().flatten().any(|state| !STATES.contains(&state.as_str()))
            || self.time_basis != "PRODUCER_EVENT"
        {
            return Err(InvalidMetadata);
        }
        let inbox = self.operation_type == "inbox_drop";
        let state = self.state.as_deref();
        let job = self.job_state.as_deref();
        if (state == Some("CREATED") && (!inbox || self.state_source != "inbox"))
            || self.review_state.as_deref() == Some("CREATED") || job == Some("CREATED")
            || (inbox && (pending.is_none() || request.is_some() || session.is_some() || self.review_state.is_some() || job.is_some()))
            || (self.state_source == "job" && state != job)
            || (self.state_source == "retired" && (state != Some("OUTCOME_UNKNOWN") || job.is_some()))
            || (matches!(self.operation_type.as_str(), "send_input" | "text_edit" | "text_create") && job.is_some())
        {
            return Err(InvalidMetadata);
        }
        let key = validate_route(self.next_tool.as_deref(), &self.next_args, &self.required_action, self.auto_retry)?;
        if let Some(key) = key {
            let id = KINDS.into_iter().zip(self.ids()).find_map(|((kind, _), id)| (kind == key).then_some(id)).flatten();
            if self.next_args[key].as_str() != id { return Err(InvalidMetadata); }
        }
        let created = self.created_at.as_deref().map(timestamp).transpose()?;
        let updated = self.updated_at.as_deref().map(timestamp).transpose()?;
        let finished = self.finished_at.as_deref().map(timestamp).transpose()?;
        match (created, updated, finished) {
            (None, None, None) => (),
            (Some(created), Some(updated), finished) if created <= updated && finished.is_none_or(|time| created <= time && time <= updated) => (),
            _ => return Err(InvalidMetadata),
        }
        check_bytes(self, MAX_RECORD_BYTES)
    }
}

fn timestamp(stamp: &str) -> Result<DateTime<FixedOffset>, InvalidMetadata> {
    let (digits, fraction) = stamp.strip_suffix('Z').and_then(|stamp| {
        if stamp.is_ascii() && stamp.len() >= 19 { Some(stamp.split_at(19)) } else { None }
    }).ok_or(InvalidMetadata)?;
    if !digits.bytes().enumerate().all(|(index, byte)| match index {
        4 | 7 => byte == b'-', 10 => byte == b'T', 13 | 16 => byte == b':', _ => byte.is_ascii_digit(),
    }) || (!fraction.is_empty() && !(2..=7).contains(&fraction.len()))
        || (!fraction.is_empty() && !fraction.strip_prefix('.').is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err(InvalidMetadata);
    }
    DateTime::parse_from_rfc3339(stamp).ok().filter(|date| date.year() > 0 && date.nanosecond() < 1_000_000_000)
        .ok_or(InvalidMetadata)
}

fn validate_route(tool: Option<&str>, args: &Map<String, Value>, action: &str, retry: bool) -> Result<Option<&'static str>, InvalidMetadata> {
    let key = match tool {
        Some("request_status") => Some("request_id"),
        Some("review_status" | "edit_review_status") => Some("pending_id"),
        Some("list_sessions" | "recovery_overview") | None => None,
        _ => return Err(InvalidMetadata),
    };
    if retry || !ACTIONS.contains(&action) || args.len() != usize::from(key.is_some())
        || key.is_some_and(|key| !args.get(key).and_then(Value::as_str).is_some_and(|id| lower_hex_id(id, 32)))
    {
        return Err(InvalidMetadata);
    }
    Ok(key)
}

pub(super) fn check_bytes(value: &impl Serialize, limit: usize) -> Result<(), InvalidMetadata> {
    // After validation, all accepted fields contain ASCII literals, digits, or IDs.
    let bytes = serde_json::to_vec(value).map_err(|_| InvalidMetadata)?;
    (bytes.len() <= limit).then_some(()).ok_or(InvalidMetadata)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reply {
    pub(super) status: String,
    mode: Option<String>,
    scope: String,
    query_id: Option<String>,
    pub(super) id_kind: Option<String>,
    pub(super) records: Vec<Record>,
    count: usize,
    pub(super) truncated: bool,
    pub(super) error: Option<String>,
    pub(super) next_tool: Option<String>,
    pub(super) next_args: Map<String, Value>,
    pub(super) required_action: String,
    auto_retry: bool,
}

impl Reply {
    pub(super) fn new(query: Option<Query<'_>>, status: &str, records: Vec<Record>, action: &str) -> Self {
        Self {
            status: status.into(), mode: query.map(|query| query.mode().to_owned()), scope: SCOPE.into(),
            query_id: query.and_then(Query::identity).map(str::to_owned), id_kind: None, count: records.len(), records,
            truncated: false, error: None, next_tool: None, next_args: Map::new(), required_action: action.into(), auto_retry: false,
        }
    }

    pub(super) fn into_value(self) -> Value {
        serde_json::to_value(self).expect("activity reply contains only JSON fields")
    }

    pub(super) fn validate(&self, query: Query<'_>) -> Result<(), InvalidMetadata> {
        let identity = query.identity();
        let kind = self.id_kind.as_deref();
        let error = self.error.as_deref();
        let tool = self.next_tool.as_deref();
        let action = self.required_action.as_str();
        let rows = &self.records;
        if self.scope != SCOPE || self.mode.as_deref() != Some(query.mode()) || self.query_id.as_deref() != identity
            || rows.len() > MAX_MATCHES || self.count != rows.len()
        {
            return Err(InvalidMetadata);
        }
        validate_route(tool, &self.next_args, action, self.auto_retry)?;
        let valid = match self.status.as_str() {
            "OK" if identity.is_none() => error.is_none() && kind.is_none() && tool.is_none() && action == "CHOOSE_LABELLED_ID",
            "OK" => error.is_none() && !self.truncated && rows.len() == 1 && {
                let row = &rows[0];
                KINDS.into_iter().zip(row.ids()).any(|((key, _), id)| kind == Some(key) && id == identity)
                    && row.ids().iter().filter(|&&id| id == identity).count() == 1
                    && self.next_tool == row.next_tool && self.next_args == row.next_args && self.required_action == row.required_action
            },
            "UNKNOWN" => rows.is_empty() && identity.is_some() && kind == Some("unknown") && error.is_none()
                && !self.truncated && tool == Some("recovery_overview") && action == "MANUAL_RECONCILIATION",
            "AMBIGUOUS" => identity.is_some() && kind == Some("ambiguous") && tool.is_none() && action == "MANUAL_RECONCILIATION"
                && rows.iter().all(|row| row.ids().contains(&identity)) && if rows.is_empty() {
                    error == Some("TooManyMatches") && self.truncated
                } else {
                    error.is_none() && !self.truncated && (rows.len() > 1 || rows[0].ids().iter().filter(|&&id| id == identity).count() > 1)
                },
            status => {
                let allowed = match status {
                    "ERROR" => matches!(error, Some("InvalidArguments" | "InvalidMetadata" | "ActivityUnavailable")),
                    "UNAVAILABLE" => matches!(error, Some("ProtectedBrokerUnavailable" | "ConnectionClosed" | "ActivityUnsupported")),
                    "OUTCOME_UNKNOWN" => error == Some("BrokerReplyUnconfirmed"),
                    _ => false,
                };
                allowed && rows.is_empty() && kind.is_none() && !self.truncated && tool.is_none()
                    && action == if error == Some("InvalidArguments") { "CORRECT_READ_ARGUMENTS" } else { "REPORT_AND_WAIT" }
            }
        };
        if !valid { return Err(InvalidMetadata); }
        for row in rows { row.validate()?; }
        check_bytes(self, MAX_REPLY_BYTES)
    }
}

pub(crate) fn validate_reply(value: &Value, query: Query<'_>) -> Result<(), InvalidMetadata> {
    let parsed: Reply = serde_json::from_value(value.clone()).map_err(|_| InvalidMetadata)?;
    // Deserialization defaults absent optional members to None. The wire requires every key.
    parsed.validate(query)?;
    if &parsed.into_value() == value { Ok(()) } else { Err(InvalidMetadata) }
}
