//! Bounded current-process metadata. Observation never makes execution decisions.

mod contract;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, SecondsFormat};
use serde_json::{Map, Value};

use crate::broker_wire::lower_hex_id;

use contract::{KINDS, MAX_MATCHES, OPERATIONS, Reply, active, valid_id};
pub(crate) use contract::{Record, validate_reply};

const CAPACITY: usize = 512;
const TTL: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug)]
pub(crate) struct InvalidMetadata;

#[derive(Clone, Copy, Debug)]
pub(crate) enum ObservationError { InvalidMetadata, Unavailable }

impl From<InvalidMetadata> for ObservationError {
    fn from(_: InvalidMetadata) -> Self { Self::InvalidMetadata }
}

#[derive(Clone, Copy)]
pub(crate) enum Query<'a> { Recent(usize), Lookup(&'a str) }

impl<'a> Query<'a> {
    pub(crate) fn parse(arguments: &'a Map<String, Value>) -> Option<Self> {
        if arguments.keys().any(|key| !matches!(key.as_str(), "mode" | "id" | "limit")) { return None; }
        let limit = arguments.get("limit").map_or(Some(10), Value::as_u64)?;
        match arguments.get("mode")?.as_str()? {
            "recent" if (1..=20).contains(&limit) && arguments.get("id").is_none_or(Value::is_null) => Some(Self::Recent(limit as usize)),
            "lookup" if limit == 10 => arguments.get("id")?.as_str().filter(|id| valid_id(id)).map(Self::Lookup),
            _ => None,
        }
    }

    fn mode(self) -> &'static str { match self { Self::Recent(_) => "recent", Self::Lookup(_) => "lookup" } }
    fn identity(self) -> Option<&'a str> { match self { Self::Recent(_) => None, Self::Lookup(id) => Some(id) } }
}

pub(crate) fn error_reply(query: Option<Query<'_>>, error: &str) -> Value {
    let action = if error == "InvalidArguments" { "CORRECT_READ_ARGUMENTS" } else { "REPORT_AND_WAIT" };
    let mut reply = Reply::new(query, "ERROR", Vec::new(), action);
    reply.error = Some(error.into());
    reply.into_value()
}

pub(crate) type ApprovalRow = (String, String, bool);
pub(crate) type ReviewRow = (String, String, Option<String>);

#[derive(Default)]
struct StoreState {
    rows: VecDeque<(Instant, Record)>,
    invalid: bool,
}

pub(crate) struct ActivityStore {
    state: Mutex<StoreState>,
    monotonic: Box<dyn Fn() -> Instant + Send + Sync>,
    wall: Box<dyn Fn() -> SystemTime + Send + Sync>,
}

impl Default for ActivityStore {
    fn default() -> Self { Self::with_clocks(Instant::now, SystemTime::now) }
}

impl ActivityStore {
    fn with_clocks(monotonic: impl Fn() -> Instant + Send + Sync + 'static, wall: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        Self { state: Mutex::default(), monotonic: Box::new(monotonic), wall: Box::new(wall) }
    }

    pub(crate) fn invalidate(&self) {
        if let Ok(mut state) = self.state.lock() { state.invalid = true; }
    }

    pub(crate) fn publish(&self, record: Record) {
        let Ok(mut state) = self.state.lock() else { return; };
        if state.invalid { return; }
        let result = catch_unwind(AssertUnwindSafe(|| self.record(&mut state, record)));
        if !matches!(result, Ok(Ok(()))) { state.invalid = true; }
    }

    fn record(&self, state: &mut StoreState, mut record: Record) -> Result<(), InvalidMetadata> {
        if record.request_id.as_deref().is_some_and(|id| !lower_hex_id(id, 32)) {
            return Ok(()); // Legacy internal request IDs are outside the Python API.
        }
        let command = record.operation_type == "command";
        let identity = if command { record.ids().into_iter().flatten().next() } else { record.pending_id.as_deref() };
        let identity = identity.filter(|id| valid_id(id)).ok_or(InvalidMetadata)?;
        if record.operation_type == "unknown" || !OPERATIONS.contains(&record.operation_type.as_str()) {
            return Err(InvalidMetadata);
        }
        let now = (self.monotonic)();
        let stamp = utc_stamp((self.wall)())?;
        state.rows.retain(|(admitted, _)| now.saturating_duration_since(*admitted) < TTL);
        let prior = state.rows.iter_mut().find(|(_, row)| row.operation_type == record.operation_type
            && if command { row.ids().into_iter().flatten().next() == Some(identity) } else { row.pending_id.as_deref() == Some(identity) });
        if let Some((_, old)) = prior.as_ref() {
            if old.job_state.is_some() && record.state_source != "job" {
                record.state = old.job_state.clone();
                record.state_source = "job".into();
                record.job_state.clone_from(&old.job_state);
            }
            if ids_conflict(&record, old) { return Err(InvalidMetadata); }
            record.request_id = record.request_id.or_else(|| old.request_id.clone());
            record.pending_id = record.pending_id.or_else(|| old.pending_id.clone());
            record.session_id = record.session_id.or_else(|| old.session_id.clone());
            record.review_state = record.review_state.or_else(|| old.review_state.clone());
            record.job_state = record.job_state.or_else(|| old.job_state.clone());
            record.created_at.clone_from(&old.created_at);
            record.finished_at.clone_from(&old.finished_at);
        }
        record.created_at.get_or_insert_with(|| stamp.clone());
        record.updated_at = Some(stamp.clone());
        if record.state.as_deref().is_some_and(active) {
            record.finished_at = None;
        } else {
            record.finished_at.get_or_insert(stamp);
        }
        record.validate()?;
        if let Some((_, old)) = prior {
            if record.ids() != old.ids() || record.state != old.state || record.review_state != old.review_state
                || record.job_state != old.job_state || record.state_source != old.state_source
            {
                *old = record;
            }
        } else {
            state.rows.push_back((now, record));
            if state.rows.len() > CAPACITY { state.rows.pop_front(); }
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<Vec<Record>, InvalidMetadata> {
        let state = self.state.lock().map_err(|_| InvalidMetadata)?;
        if state.invalid { return Err(InvalidMetadata); }
        let now = (self.monotonic)();
        Ok(state.rows.iter().rev().filter(|(admitted, _)| now.saturating_duration_since(*admitted) < TTL)
            .map(|(_, record)| record.clone()).collect())
    }
}

fn utc_stamp(time: SystemTime) -> Result<String, InvalidMetadata> {
    let (seconds, nanos) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (i64::try_from(duration.as_secs()).map_err(|_| InvalidMetadata)?, duration.subsec_nanos()),
        Err(error) => {
            let elapsed = error.duration();
            let seconds = i64::try_from(elapsed.as_secs()).map_err(|_| InvalidMetadata)?;
            match elapsed.subsec_nanos() {
                0 => (-seconds, 0),
                nanos => (-seconds - 1, 1_000_000_000 - nanos),
            }
        }
    };
    let time = DateTime::from_timestamp(seconds, nanos).ok_or(InvalidMetadata)?;
    Ok(time.to_rfc3339_opts(SecondsFormat::Micros, true))
}

fn ids_conflict(left: &Record, right: &Record) -> bool {
    left.ids().into_iter().zip(right.ids()).any(|(left, right)| matches!((left, right), (Some(left), Some(right)) if left != right))
}

fn related(left: &Record, right: &Record) -> bool {
    left.operation_type == right.operation_type && !ids_conflict(left, right)
        && left.ids().into_iter().zip(right.ids()).any(|(left, right)| left.is_some() && left == right)
}

fn merge(mut base: Record, source: &Record) -> Result<Record, InvalidMetadata> {
    if ids_conflict(&base, source) { return Err(InvalidMetadata); }
    base.request_id = source.request_id.clone().or(base.request_id);
    base.pending_id = source.pending_id.clone().or(base.pending_id);
    base.session_id = source.session_id.clone().or(base.session_id);
    base.state.clone_from(&source.state);
    base.state_source.clone_from(&source.state_source);
    base.job_state.clone_from(&source.job_state);
    base.review_state = source.review_state.clone().or(base.review_state);
    Ok(base)
}

fn routed(mut record: Record) -> Result<Record, InvalidMetadata> {
    let state = record.state.as_deref();
    let (tool, key, action) = match record.state_source.as_str() {
        "retired" if record.request_id.is_some() => (Some("request_status"), Some("request_id"), "MANUAL_RECONCILIATION"),
        "retired" => (None, None, "MANUAL_RECONCILIATION"),
        "activity_only" if state == Some("OUTCOME_UNKNOWN") && matches!(record.operation_type.as_str(), "text_edit" | "text_create") =>
            (None, None, "MANUAL_RECONCILIATION"),
        "job" if record.request_id.is_some() => (Some("request_status"), Some("request_id"), "OBSERVE_EXISTING"),
        "job" => (Some("list_sessions"), None, "OBSERVE_EXISTING"),
        "input" if state != Some("TIMED_OUT") => (Some("review_status"), Some("pending_id"),
            if matches!(state, Some("UNKNOWN" | "OUTCOME_UNKNOWN")) { "MANUAL_RECONCILIATION" } else { "OBSERVE_EXISTING" }),
        "edit" if state != Some("TIMED_OUT") => (Some("edit_review_status"), Some("pending_id"),
            if matches!(state, Some("UNKNOWN" | "OUTCOME_UNKNOWN")) { "MANUAL_RECONCILIATION" } else { "OBSERVE_EXISTING" }),
        "review" if state.is_some_and(active) && record.pending_id.is_some() => (Some("review_status"), Some("pending_id"), "OBSERVE_EXISTING"),
        _ => (None, None, "REPORT_AND_WAIT"),
    };
    record.next_tool = tool.map(str::to_owned);
    record.next_args.clear();
    if let Some(key) = key {
        let id = if key == "request_id" { &record.request_id } else { &record.pending_id };
        record.next_args.insert(key.into(), id.clone().map_or(Value::Null, Value::String));
    }
    record.required_action = action.into();
    record.validate()?;
    Ok(record)
}

pub(crate) fn observe(
    store: &ActivityStore, query: Query<'_>,
    approvals: impl FnOnce() -> Result<Vec<ApprovalRow>, ObservationError>,
    reviews: impl FnOnce() -> Result<Vec<ReviewRow>, ObservationError>,
    jobs: impl FnOnce(&HashSet<String>) -> Result<Vec<Record>, ObservationError>,
) -> Value {
    match observe_inner(store, query, approvals, reviews, jobs) {
        Ok(reply) => reply.into_value(),
        Err(ObservationError::InvalidMetadata) => error_reply(Some(query), "InvalidMetadata"),
        Err(ObservationError::Unavailable) => error_reply(Some(query), "ActivityUnavailable"),
    }
}

fn observe_inner(
    store: &ActivityStore, query: Query<'_>,
    approvals: impl FnOnce() -> Result<Vec<ApprovalRow>, ObservationError>,
    reviews: impl FnOnce() -> Result<Vec<ReviewRow>, ObservationError>,
    jobs: impl FnOnce(&HashSet<String>) -> Result<Vec<Record>, ObservationError>,
) -> Result<Reply, ObservationError> {
    // Every source copies bounded scalars and releases its lock before the next source.
    let cached = store.snapshot()?;
    let approvals = approvals()?;
    let reviews = reviews()?;
    let identity = query.identity();
    let mut identities: HashSet<String> = identity.into_iter().map(str::to_owned).collect();
    for row in &cached {
        if identity.is_none() || row.ids().contains(&identity) {
            identities.extend(row.ids().into_iter().flatten().map(str::to_owned));
        }
    }
    let correlation: HashMap<&str, &str> = approvals.iter().filter(|(rid, _, _)| lower_hex_id(rid, 32))
        .map(|(rid, pid, _)| (pid.as_str(), rid.as_str())).collect();
    if let Some(id) = identity {
        for (&pid, &rid) in &correlation {
            if id == rid || id == pid { identities.extend([rid.to_owned(), pid.to_owned()]); }
        }
    }

    let mut review_rows = Vec::new();
    for (pid, state, sid) in reviews {
        let rid = correlation.get(pid.as_str()).copied();
        if identities.contains(&pid) || rid.is_some_and(|id| identities.contains(id))
            || sid.as_ref().is_some_and(|id| identities.contains(id))
        {
            if let Some(rid) = rid { identities.insert(rid.to_owned()); }
            let row = Record::review(rid, &pid, sid.as_deref(), &state, Some(&state));
            row.validate()?;
            review_rows.push(row);
        }
    }
    for (rid, pid, active) in approvals {
        if lower_hex_id(&rid, 32) && (identities.contains(&rid) || identities.contains(&pid))
            && review_rows.iter().all(|row| row.pending_id.as_ref() != Some(&pid))
        {
            let state = if active { "PENDING" } else { "OUTCOME_UNKNOWN" };
            let row = Record::review(Some(&rid), &pid, None, state, active.then_some(state));
            row.validate()?;
            review_rows.push(row);
        }
    }

    let mut commands = jobs(&identities)?;
    for row in &commands { row.validate()?; }
    for review in review_rows {
        let matches = commands.iter().filter(|row| related(&review, row)).count();
        if matches == 0 {
            commands.push(review);
        } else {
            for command in commands.iter_mut().filter(|row| related(&review, row)) {
                *command = merge(review.clone(), command)?;
                if matches == 1 { command.review_state.clone_from(&review.review_state); }
            }
        }
    }

    let mut rows = Vec::new();
    let mut consumed = HashSet::new();
    for mut old in cached {
        let mut matched = false;
        for (index, command) in commands.iter().enumerate().filter(|(_, row)| related(&old, row)) {
            matched = true;
            if consumed.insert(index) { rows.push(merge(old.clone(), command)?); }
        }
        if !matched {
            if old.state_source != "inbox" {
                if old.state_source != "activity_only" || old.state.as_deref().is_some_and(active) {
                    old.state = Some("OUTCOME_UNKNOWN".into());
                }
                old.job_state = None;
                old.state_source = "activity_only".into();
            }
            rows.push(old);
        }
    }
    if identity.is_some() {
        rows.extend(commands.into_iter().enumerate().filter_map(|(index, row)| (!consumed.contains(&index)).then_some(row)));
        rows.retain(|row| row.ids().contains(&identity));
    }
    let rows = rows.into_iter().map(routed).collect::<Result<Vec<_>, _>>()?;
    let reply = build_reply(query, rows);
    reply.validate(query)?;
    Ok(reply)
}

fn build_reply(query: Query<'_>, mut rows: Vec<Record>) -> Reply {
    match query {
        Query::Recent(limit) => {
            let truncated = rows.len() > limit;
            rows.truncate(limit);
            let mut reply = Reply::new(Some(query), "OK", rows, "CHOOSE_LABELLED_ID");
            reply.truncated = truncated;
            reply
        }
        Query::Lookup(_) if rows.is_empty() => {
            let mut reply = Reply::new(Some(query), "UNKNOWN", rows, "MANUAL_RECONCILIATION");
            reply.id_kind = Some("unknown".into());
            reply.next_tool = Some("recovery_overview".into());
            reply
        }
        Query::Lookup(_) if rows.len() > MAX_MATCHES => {
            let mut reply = Reply::new(Some(query), "AMBIGUOUS", Vec::new(), "MANUAL_RECONCILIATION");
            reply.id_kind = Some("ambiguous".into());
            reply.truncated = true;
            reply.error = Some("TooManyMatches".into());
            reply
        }
        Query::Lookup(id) => {
            let (kind, shared_id) = {
                let mut kinds = KINDS.into_iter().zip(rows[0].ids())
                    .filter_map(|((kind, _), candidate)| (candidate == Some(id)).then_some(kind));
                (kinds.next(), kinds.next().is_some())
            };
            if rows.len() != 1 || kind.is_none() || shared_id {
                let mut reply = Reply::new(Some(query), "AMBIGUOUS", rows, "MANUAL_RECONCILIATION");
                reply.id_kind = Some("ambiguous".into());
                return reply;
            }
            let first = &rows[0];
            let (tool, args, action) = (first.next_tool.clone(), first.next_args.clone(), first.required_action.clone());
            let mut reply = Reply::new(Some(query), "OK", rows, &action);
            reply.id_kind = kind.map(str::to_owned);
            reply.next_tool = tool;
            reply.next_args = args;
            reply
        }
    }
}
