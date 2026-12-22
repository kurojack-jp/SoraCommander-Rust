//! Closed wire contract for the Broker's window-action pilot.
use super::{ExchangeError, InvalidCall, MAX_REPLY, MAX_REQUEST, VERSION, decode_frame, lower_hex_id, request_frame, write_canonical};
use crate::{broker_link::OwnerEvidence, screen_capture::{Rect, WindowState},
    window_action::{Direction, Operation, Patch, Reason, Target}, window_action_receipts as receipts};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction { Request, Status }

const REQUIRED: &[&str] = &["action_id", "operation", "point", "picture", "window", "patch"];

impl WindowAction {
    pub const fn name(self) -> &'static str {
        match self { Self::Request => "request_window_action", Self::Status => "window_action_status" }
    }

    pub const fn required(self) -> &'static [&'static str] {
        match self { Self::Request => REQUIRED, Self::Status => &["action_id"] }
    }

    pub const fn optional(self) -> &'static [&'static str] {
        match self { Self::Request => &["text","app"], Self::Status => &["wait_seconds"] }
    }

    pub fn accepts(self, args: &Map<String,Value>) -> bool {
        if !self.required().iter().all(|k| args.contains_key(*k)) ||
            args.keys().any(|k| !self.required().contains(&k.as_str()) && !self.optional().contains(&k.as_str()))
            || action_id(args).is_none() { return false; }
        match self {
            Self::Request => Submission::parse(args).is_some() &&
                request_frame("00000000000000000000000000000000",self.name(),args.clone()).is_ok(),
            Self::Status => status_wait(args).is_some(),
        }
    }

    pub fn frame(self, call_id: &str, args: Map<String,Value>) -> Result<Vec<u8>,InvalidCall> {
        if !lower_hex_id(call_id,32) { return Err(InvalidCall::InvalidIdentifier); }
        if !self.accepts(&args) { return Err(InvalidCall::InvalidFrame); }
        request_frame(call_id,self.name(),args)
    }

    /// Validate the whole public result, including correlation and the absence of private fields.
    pub fn validates_reply(self, value: &Value, expected: Option<&str>) -> bool {
        let Some(r) = value.as_object() else { return false };
        if r.get("auto_retry").and_then(Value::as_bool) != Some(false) { return false; }
        let Some(status) = r.get("status").and_then(Value::as_str) else { return false };
        if expected.is_none() && status != "REFUSED" { return false; }
        if match expected {
            Some(id) => !lower_hex_id(id,32) || action_id(r) != Some(id),
            None => r.contains_key("action_id"),
        } { return false; }
        let keys = if expected.is_some() { 3 } else { 2 };
        let next = r.get("required_action").and_then(Value::as_str);
        let why = r.get("reason").and_then(Value::as_str);
        match status {
            "PENDING" => r.len() == keys,
            "SENT" => r.len() == keys+1 && next == Some("TAKE_NEW_PICTURE"),
            "DENIED" | "OUTCOME_UNKNOWN" => r.len() == keys+1 && next == Some("REPORT_AND_WAIT"),
            "UNKNOWN" => next == Some("REPORT_AND_WAIT") && (r.len() == keys+1
                || (self == Self::Status && r.len() == keys+2 &&
                    matches!(r.get("receipt").and_then(Value::as_str), Some("NOT_FOUND"|"UNAVAILABLE")))),
            "RECORDED" => self == Self::Status && next == Some("REPORT_AND_WAIT") &&
                r.get("recorded_status").and_then(Value::as_str).and_then(receipts::Status::parse).is_some() &&
                r.get("observed_at_utc").and_then(Value::as_u64)
                    .is_some_and(|timestamp| timestamp <= crate::command_receipts::MAX_TIMESTAMP) &&
                r.get("source").and_then(Value::as_str) == Some("RECEIPT") &&
                r.get("origin_verified").and_then(Value::as_bool) == Some(false) &&
                match r.get("recorded_reason") {
                    None => r.len() == keys+5,
                    Some(reason) => r.len() == keys+6 &&
                        reason.as_str().and_then(receipts::Reason::parse).is_some(),
                },
            "TIMED_OUT" => r.len() == keys+2 && matches!(why,Some("EXPIRED"|"CLOSED"))
                && next == Some("REPORT_AND_WAIT"),
            "NOT_STARTED" => r.len() == keys+2 &&
                (why.and_then(next_for_reason).is_some_and(|n| Some(n)==next)
                    || (why==Some("TARGET_CHANGED") && next==Some(TAKE_NEW_FOREGROUND_PICTURE))),
            "REFUSED" => r.len() == keys+1 && matches!(r.get("error").and_then(Value::as_str), Some(
                "WindowActionOff"|"InvalidArguments"|"ActionIdConflict"|"Busy"|"ActionLimit"|"HostUnavailable"|
                "BrokerStopping"|"DuplicateBrokerCall"|"BrokerCallGuardFull")),
            _ => false,
        }
    }
}

pub struct WindowActionPlan {
    action: WindowAction,
    call_id: String,
    action_id: String,
    frame: Vec<u8>,
}

impl WindowActionPlan {
    pub fn new(action: WindowAction, call_id: String, args: Map<String, Value>) -> Result<Self, InvalidCall> {
        let action_id = action_id(&args).ok_or(InvalidCall::InvalidIdentifier)?.to_owned();
        let frame = action.frame(&call_id, args)?;
        Ok(Self { action, call_id, action_id, frame })
    }

    pub fn frame(&self) -> &[u8] { &self.frame }

    pub fn finish(&self, reply: &[u8]) -> Result<Value, ExchangeError> {
        // Other review routes require a legacy timeout receipt; this route has its own closed one.
        let Value::Object(mut body) = decode_frame(reply, MAX_REPLY).map_err(|_| ExchangeError::Unconfirmed)? else {
            return Err(ExchangeError::Unconfirmed);
        };
        if body.len() != 4 || body.get("v").and_then(Value::as_u64) != Some(VERSION)
            || body.get("action").and_then(Value::as_str) != Some(self.action.name())
            || body.get("call_id").and_then(Value::as_str) != Some(&self.call_id)
        { return Err(ExchangeError::Unconfirmed); }
        body.remove("result").filter(|result| self.action.validates_reply(result, Some(&self.action_id)))
            .ok_or(ExchangeError::Unconfirmed)
    }
}

pub(crate) fn action_id(args: &Map<String,Value>) -> Option<&str> {
    args.get("action_id")?.as_str().filter(|id| lower_hex_id(id,32))
}

pub(crate) fn status_wait(args: &Map<String,Value>) -> Option<Duration> {
    let seconds = match args.get("wait_seconds") { None => 10.0, Some(n) => n.as_f64()? };
    (seconds.is_finite() && (0.0..=30.0).contains(&seconds)).then(|| Duration::from_secs_f64(seconds))
}

pub(crate) struct Submission {
    pub(crate) id: String,
    pub(crate) operation: Operation,
    pub(crate) app: Option<String>,
    hwnd: u64,
    pid: u32,
    created: u64,
    rect: Rect,
    client: Rect,
    dpi: u32,
    picture: [u32;2],
    point: [u32;2],
    patch: Patch,
}

fn u32_value(v: &Value) -> Option<u32> { u32::try_from(v.as_u64()?).ok() }
fn i32_value(v: &Value) -> Option<i32> { i32::try_from(v.as_i64()?).ok() }
fn values<T,const N:usize>(v: &Value, parse: impl Fn(&Value) -> Option<T>) -> Option<[T;N]> {
    let a = v.as_array()?;
    if a.len() != N { return None; }
    a.iter().map(parse).collect::<Option<Vec<_>>>()?.try_into().ok()
}

impl Submission {
    pub(crate) fn parse(args: &Map<String,Value>) -> Option<Self> {
        let id = action_id(args)?.to_owned();
        let app=match args.get("app") {
            Some(value)=>Some(value.as_str().filter(|name|crate::screen_capture::valid_package_family(name))?.to_owned()),
            None=>None,
        };
        let text = args.get("text");
        let operation = match (args.get("operation")?.as_str()?,text) {
            ("click",None) => Operation::Click,
            ("focus_only",None) => Operation::FocusOnly,
            ("scroll_up",None) => Operation::Scroll(Direction::Up),
            ("scroll_down",None) => Operation::Scroll(Direction::Down),
            ("set_text",Some(value)) => Operation::SetText(value.as_str()?.to_owned()),
            _ => return None,
        };
        let picture: [u32;2] = values(args.get("picture")?,u32_value)?;
        let point = values(args.get("point")?,u32_value)?;
        if point[0] >= picture[0] || point[1] >= picture[1] { return None; }
        let w = args.get("window")?.as_object()?;
        let p = args.get("patch")?.as_object()?;
        if w.len()!=6 || p.len()!=2 { return None; }
        let hwnd = w.get("hwnd")?.as_u64()?;
        let pid = u32_value(w.get("pid")?)?;
        let dpi = u32_value(w.get("dpi")?)?;
        if hwnd==0 || pid==0 || dpi==0 { return None; }
        let rect = Rect(values(w.get("rect")?,i32_value)?);
        let client = Rect(values(w.get("client")?,i32_value)?);
        if !rect.contains_rect(client) { return None; }
        let raw = p.get("tiles")?.as_str()?;
        if raw.len()!=684 { return None; }
        let bytes: [u8;512] = STANDARD.decode(raw).ok()?.try_into().ok()?;
        let tiles = std::array::from_fn(|i| bytes[8*i..8*i+8].try_into().expect("fixed tile slice"));
        Some(Self {id,operation,app,hwnd,pid,dpi,picture,point,created:w.get("created")?.as_u64()?,
            rect,client,
            patch:Patch {origin:values(p.get("origin")?,u32_value)?,tiles}})
    }

    pub(crate) fn into_target(self, owner: OwnerEvidence) -> Result<(Target,Operation),Reason> {
        Ok((Target {owner, state: WindowState { hwnd:usize::try_from(self.hwnd).map_err(|_|Reason::PointRefused)?,
            pid:self.pid, created:self.created, window:self.rect, client:self.client,dpi:self.dpi },
            picture:self.picture,point:self.point,patch:self.patch},self.operation))
    }
}

pub(crate) fn digest(args: &Map<String,Value>) -> Result<[u8;32],InvalidCall> {
    let mut s = String::new();
    write_canonical(&mut s,&Value::Object(args.clone()))?;
    if s.len()>MAX_REQUEST { return Err(InvalidCall::InvalidFrame); }
    Ok(Sha256::digest(s.as_bytes()).into())
}

fn next_for_reason(reason: &str) -> Option<&'static str> {
    match reason {
        "STOPPED"|"OTHER_WINDOW"|"UNAVAILABLE"|"REVIEW_UNAVAILABLE" => Some("REPORT_AND_WAIT"),
        "TARGET_CHANGED"|"NOT_IN_FRONT"|"POINT_REFUSED"|"NOT_SUPPORTED"|"TEXT_REFUSED"|"TIMEOUT" => Some("TAKE_NEW_PICTURE"),
        _ => None,
    }
}

pub(crate) fn pending(id: &str) -> Value { json!({"status":"PENDING","action_id":id,"auto_retry":false}) }
pub(crate) fn final_reply(id: &str, status: &'static str) -> Value {
    json!({"status":status,"action_id":id,"required_action":if status=="SENT" {"TAKE_NEW_PICTURE"} else {"REPORT_AND_WAIT"},"auto_retry":false})
}
/// Terminal guidance for a field operation stopped by a redraw after activation.
pub const TAKE_NEW_FOREGROUND_PICTURE: &str = "TAKE_NEW_FOREGROUND_PICTURE";

pub(crate) fn foreground_picture_needed(id: &str) -> Value {
    json!({"status":"NOT_STARTED","action_id":id,"reason":"TARGET_CHANGED",
        "required_action":TAKE_NEW_FOREGROUND_PICTURE,"auto_retry":false})
}

pub(crate) fn not_started(id: &str, reason: &'static str) -> Value {
    json!({"status":"NOT_STARTED","action_id":id,"reason":reason,
        "required_action":next_for_reason(reason).expect("fixed reason"),"auto_retry":false})
}
pub(crate) fn timed_out(id: &str, reason: &'static str) -> Value {
    json!({"status":"TIMED_OUT","action_id":id,"reason":reason,"required_action":"REPORT_AND_WAIT","auto_retry":false})
}
pub(crate) fn refused(id: Option<&str>, error: &'static str) -> Value {
    let mut r = json!({"status":"REFUSED","error":error,"auto_retry":false});
    if let Some(id) = id { r["action_id"] = json!(id); }
    r
}

pub(crate) fn failure(action: WindowAction, id: Option<&str>) -> Value {
    match id {
        Some(id) => final_reply(id, if action==WindowAction::Request {"OUTCOME_UNKNOWN"} else {"UNKNOWN"}),
        None => refused(None,"InvalidArguments"),
    }
}

#[cfg(test)]
#[path = "broker_window_action_tests.rs"]
pub(crate) mod tests;
