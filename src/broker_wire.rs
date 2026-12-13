//! Offline wire contract for the existing Python DEV Broker's read operations.
//! An injected exchange conveys no Windows peer identity or Owner authority.
#[path = "broker_effect_plan.rs"]
pub mod effect_plan;
#[path = "broker_fs_plan.rs"]
pub mod fs_plan;
#[path = "broker_text_review.rs"]
pub mod text_review;
pub use text_review as text_create;
#[path = "broker_window_action.rs"]
pub mod window_action;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{fmt::Write, io::{Read, Write as IoWrite}};

use crate::read_files::hex_digest;

pub(crate) const VERSION: u64 = 1;
const MAX_REQUEST: usize = 8_192;
pub(crate) const MAX_REPLY: usize = 262_144;

#[derive(Debug, PartialEq, Eq)]
pub enum InvalidCall {
    InvalidIdentifier,
    InvalidFrame,
}

pub enum ReadCall<'a> {
    RequestStatus(&'a str),
    ReviewStatus(&'a str),
    EditReviewStatus(&'a str),
    EditRequestStatus(&'a str),
    ReadProcessOutput { session_id: &'a str, offset: u64 },
    AwaitProcessOutput { session_id: &'a str, wait_seconds: f64 },
    AwaitCommandResult { pending_id: &'a str, wait_seconds: f64 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExchangeError {
    /// The transport must prove that it attempted no write.
    BeforeSend,
    /// Sending or processing might have occurred.
    Unconfirmed,
}

#[derive(Debug, PartialEq)]
pub enum Observation {
    Reply(Map<String, Value>),
    Unavailable,
    OutcomeUnknown,
}

pub struct PreparedCall<'a> {
    action: &'static str,
    call_id: &'a str,
    field: &'static str,
    original_id: &'a str,
    frame: Vec<u8>,
}

pub(crate) fn lower_hex_id(value: &str, size: usize) -> bool {
    value.len() == size && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Hash a file review intent using an already canonicalized target path.
/// The path is case-folded so that Windows case aliases of one file share an intent.
pub fn file_intent_digest(canonical_path: &str, expected_sha256: Option<&str>, content: &str) -> String {
    let (action, expected) = match expected_sha256 {
        Some(sha256) => ("request_text_edit", sha256),
        None => ("request_text_create", "create"),
    };
    let path = canonical_path.to_lowercase();
    let content_sha256 = hex_digest(&Sha256::digest(content.as_bytes()));
    let mut intent = Sha256::new();
    intent.update(b"sora-file-intent-v1");
    for field in [action, path.as_str(), expected, content_sha256.as_str()] {
        intent.update([0]);
        intent.update(field.as_bytes());
    }
    hex_digest(&intent.finalize())
}

pub(crate) fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for unit in value.encode_utf16() {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x09 => out.push_str("\\t"),
            0x0a => out.push_str("\\n"),
            0x0c => out.push_str("\\f"),
            0x0d => out.push_str("\\r"),
            0x20..=0x7e => out.push(char::from(unit as u8)),
            _ => write!(out, "\\u{unit:04x}").expect("string write"),
        }
    }
    out.push('"');
}

fn write_float(out: &mut String, value: f64) -> Result<(), InvalidCall> {
    if !value.is_finite() {
        return Err(InvalidCall::InvalidFrame);
    }
    if value.is_sign_negative() {
        out.push('-');
    }
    if value == 0.0 {
        out.push_str("0.0");
        return Ok(());
    }

    // Rust supplies the shortest round-trippable digits. Lay them out with
    // CPython's fixed/scientific presentation thresholds and exponent width.
    let shortest = serde_json::Number::from_f64(value.abs())
        .ok_or(InvalidCall::InvalidFrame)?.to_string();
    let (mantissa, power) = match shortest.split_once('e') {
        Some((mantissa, exponent)) =>
            (mantissa, exponent.parse::<i32>().map_err(|_| InvalidCall::InvalidFrame)?),
        None => (shortest.as_str(), 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let joined = [whole, fraction].concat();
    let first = joined.bytes().position(|digit| digit != b'0').ok_or(InvalidCall::InvalidFrame)?;
    let exponent = power + whole.len() as i32 - first as i32 - 1;
    let digits = joined[first..].trim_end_matches('0');
    if !(-4..16).contains(&exponent) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        write!(out, "e{sign}{:02}", exponent.unsigned_abs()).expect("string write");
    } else if exponent < 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
        out.push_str(digits);
    } else {
        let point = exponent as usize + 1;
        if point >= digits.len() {
            out.push_str(digits);
            out.extend(std::iter::repeat_n('0', point - digits.len()));
            out.push_str(".0");
        } else {
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        }
    }
    Ok(())
}

fn write_canonical(out: &mut String, value: &Value) -> Result<(), InvalidCall> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            write!(out, "{number}").expect("string write");
        }
        Value::Number(number) => write_float(out, number.as_f64().ok_or(InvalidCall::InvalidFrame)?)?,
        Value::String(value) => write_string(out, value),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    out.push(',');
                }
                write_canonical(out, item)?;
            }
            out.push(']');
        }
        Value::Object(fields) => {
            let mut keys: Vec<_> = fields.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i != 0 {
                    out.push(',');
                }
                write_string(out, key);
                out.push(':');
                write_canonical(out, &fields[key])?;
            }
            out.push('}');
        }
    }
    Ok(())
}

pub(crate) fn encode_frame(value: &Value, limit: usize) -> Result<Vec<u8>, InvalidCall> {
    let mut body = String::new();
    write_canonical(&mut body, value)?;
    if body.is_empty() || body.len() > limit {
        return Err(InvalidCall::InvalidFrame);
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend((body.len() as u32).to_le_bytes());
    frame.extend(body.into_bytes());
    Ok(frame)
}

pub(crate) fn decode_frame(frame: &[u8], limit: usize) -> Result<Value, InvalidCall> {
    let (header, raw) = frame.split_at_checked(4).ok_or(InvalidCall::InvalidFrame)?;
    let length = u32::from_le_bytes(header.try_into().expect("length field")) as usize;
    if length == 0 || length > limit || length != raw.len() || !raw.is_ascii() {
        return Err(InvalidCall::InvalidFrame);
    }
    let value: Value = serde_json::from_slice(raw).map_err(|_| InvalidCall::InvalidFrame)?;
    // Canonical re-encoding also rejects duplicate keys, since the parsed map
    // cannot reproduce them even if the JSON decoder accepted them.
    if !value.is_object() || encode_frame(&value, limit)? != frame {
        return Err(InvalidCall::InvalidFrame);
    }
    Ok(value)
}

fn timeout_proven(result: &Map<String, Value>) -> bool {
    let outcome = match result.get("stage").and_then(Value::as_str) {
        Some("FIRST_GUI" | "SECOND_GUI") => "launch_outcome",
        Some("FILE_GUI" | "INPUT_GUI") => "write_outcome",
        _ => return false,
    };
    result.keys().all(|key| {
        matches!(key.as_str(), "status" | "stage" | "reason" | "approval_state" | "auto_retry"
            | "required_action" | "pending_id" | "request_id" | "session_id")
            || key == outcome
    })
        && matches!(result.get("reason").and_then(Value::as_str), Some("EXPIRED" | "CLOSED"))
        && result.get("approval_state").and_then(Value::as_str) == Some("EXPIRED")
        && result.get(outcome).and_then(Value::as_str) == Some("NOT_STARTED")
        && result.get("session_id").is_none_or(Value::is_null)
        && result.get("auto_retry").and_then(Value::as_bool) == Some(false)
        && result.get("required_action").and_then(Value::as_str) == Some("REPORT_AND_WAIT")
        && ["pending_id", "request_id"].into_iter().all(|key| result.get(key).is_none_or(|value| {
            value.as_str().is_some_and(|id| !id.is_empty() && id.len() <= 128 && id.is_ascii())
        }))
}

fn request_frame(call_id: &str, action: &str, arguments: Map<String, Value>) -> Result<Vec<u8>, InvalidCall> {
    encode_frame(&json!({
        "v": VERSION, "action": action, "call_id": call_id, "arguments": arguments
    }), MAX_REQUEST)
}

impl<'a> PreparedCall<'a> {
    pub fn new(call_id: &'a str, request: ReadCall<'a>) -> Result<Self, InvalidCall> {
        let (action, field, original_id, size, extra) = match request {
            ReadCall::RequestStatus(id) => ("request_status", "request_id", id, 32, None),
            ReadCall::ReviewStatus(id) => ("review_status", "pending_id", id, 32, None),
            ReadCall::EditReviewStatus(id) => ("edit_review_status", "pending_id", id, 32, None),
            ReadCall::EditRequestStatus(id) => ("edit_request_status", "request_id", id, 32, None),
            ReadCall::ReadProcessOutput { session_id, offset } =>
                ("read_process_output", "session_id", session_id, 48, Some(("offset", json!(offset)))),
            ReadCall::AwaitProcessOutput { session_id, wait_seconds: wait } if (0.0..=90.0).contains(&wait) =>
                ("await_process_output", "session_id", session_id, 48, Some(("wait_seconds", json!(wait)))),
            ReadCall::AwaitCommandResult { pending_id, wait_seconds: wait } if (0.0..=90.0).contains(&wait) =>
                ("await_command_result", "pending_id", pending_id, 32, Some(("wait_seconds", json!(wait)))),
            _ => return Err(InvalidCall::InvalidFrame),
        };
        if !lower_hex_id(call_id, 32) || !lower_hex_id(original_id, size) {
            return Err(InvalidCall::InvalidIdentifier);
        }
        let mut arguments = Map::new();
        arguments.insert(field.to_owned(), json!(original_id));
        if let Some((key, value)) = extra {
            arguments.insert(key.to_owned(), value);
        }
        let frame = request_frame(call_id, action, arguments)?;
        Ok(Self { action, call_id, field, original_id, frame })
    }

    fn observe_reply(&self, frame: &[u8]) -> Option<Map<String, Value>> {
        Self::reply_for(frame, self.action, self.call_id, self.field, self.original_id)
    }

    fn reply_for(frame: &[u8], action: &str, call_id: &str, field: &str, original_id: &str)
        -> Option<Map<String, Value>>
    {
        let Value::Object(mut body) = decode_frame(frame, MAX_REPLY).ok()? else {
            return None;
        };
        if body.len() != 4 || body.get("v")?.as_u64() != Some(VERSION)
            || body.get("action")?.as_str() != Some(action)
            || body.get("call_id")?.as_str() != Some(call_id)
        {
            return None;
        }
        let Value::Object(result) = body.remove("result")? else { return None };
        let status = result.get("status")?.as_str()?;
        if status.is_empty() || status.starts_with("DATA_") || status.starts_with("COMMITTED_")
            || result.get(field).is_some_and(|id| id.as_str() != Some(original_id))
            || result.get("auto_retry").is_some_and(|flag| flag.as_bool() != Some(false))
            || (status == "TIMED_OUT" && (!timeout_proven(&result)
                || (matches!(action, "edit_review_status" | "edit_request_status")
                    && result.get("stage").and_then(Value::as_str) != Some("FILE_GUI"))))
        {
            return None;
        }
        Some(result)
    }

    /// Exchange exactly one frame over a stream supplied by the caller.
    /// The caller is responsible for peer authentication and I/O deadlines.
    /// After the first write attempt, every I/O failure is unconfirmed.
    pub fn exchange_stream(self, mut stream: impl Read + IoWrite) -> Observation {
        self.exchange_once(|request| {
            stream.write_all(request).map_err(|_| ExchangeError::Unconfirmed)?;
            stream.flush().map_err(|_| ExchangeError::Unconfirmed)?;
            let mut header = [0; 4];
            stream.read_exact(&mut header).map_err(|_| ExchangeError::Unconfirmed)?;
            let length = u32::from_le_bytes(header) as usize;
            if !(1..=MAX_REPLY).contains(&length) {
                return Err(ExchangeError::Unconfirmed);
            }
            let mut frame = vec![0; 4 + length];
            frame[..4].copy_from_slice(&header);
            stream.read_exact(&mut frame[4..]).map_err(|_| ExchangeError::Unconfirmed)?;
            Ok(frame)
        })
    }

    /// Consume this exchange. The callback has one opportunity to send bytes.
    /// Unconfirmed responses preserve uncertainty and never cause a retry.
    pub fn exchange_once(
        self, exchange: impl FnOnce(&[u8]) -> Result<Vec<u8>, ExchangeError>,
    ) -> Observation {
        match exchange(&self.frame) {
            Ok(raw) => self.observe_reply(&raw).map_or(Observation::OutcomeUnknown, Observation::Reply),
            Err(ExchangeError::BeforeSend) => Observation::Unavailable,
            Err(ExchangeError::Unconfirmed) => Observation::OutcomeUnknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn file_intent_digest_matches_create_and_edit_vectors() {
        let path = r"D:\Synthetic\owner-edit-pilot-test.txt";
        let content = "\u{03c0}\n";
        assert_eq!(file_intent_digest(path, None, content),
            "eb506ba9133105859cdeaf3a7e592d8ee649a1b47e5a97d302ed306b76d0b095");
        assert_eq!(file_intent_digest(path, Some(&"ab".repeat(32)), content),
            "30f6afde17ba00e8e633a4147b265456f013b1ca1ed5ff0ce2cf099f4f0fb914");
        assert_eq!(file_intent_digest(&path.to_uppercase(), None, content), file_intent_digest(path, None, content));
    }

    #[test]
    fn edit_status_checks_the_same_pending_id_and_file_timeout() {
        let id = "1".repeat(32);
        let call_id = "a".repeat(32);
        let prepare = || PreparedCall::new(&call_id, ReadCall::EditReviewStatus(&id)).unwrap();
        let frame = decode_frame(&prepare().frame, MAX_REQUEST).unwrap();
        assert_eq!(frame, json!({
            "v":VERSION, "call_id":call_id, "action":"edit_review_status", "arguments":{"pending_id":id},
        }));
        let reply = |result| encode_frame(&json!({
            "v":VERSION,"call_id":call_id,"action":"edit_review_status","result":result,
        }), MAX_REPLY).unwrap();
        let timed_out = json!({"status":"TIMED_OUT","pending_id":id,"reason":"CLOSED",
            "stage":"FILE_GUI","approval_state":"EXPIRED","write_outcome":"NOT_STARTED",
            "auto_retry":false,"required_action":"REPORT_AND_WAIT"});
        assert!(matches!(prepare().exchange_once(|_| Ok(reply(timed_out))),
            Observation::Reply(result) if result["reason"] == "CLOSED"));
        let mismatch = json!({"status":"PENDING","pending_id":"2".repeat(32)});
        let wrong_stage = json!({"status":"TIMED_OUT","pending_id":id,"reason":"CLOSED",
            "stage":"FIRST_GUI","approval_state":"EXPIRED","launch_outcome":"NOT_STARTED",
            "auto_retry":false,"required_action":"REPORT_AND_WAIT"});
        for invalid in [mismatch, wrong_stage] {
            assert!(matches!(prepare().exchange_once(|_| Ok(reply(invalid))),
                Observation::OutcomeUnknown));
        }
    }

    const CALL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ORIGINAL: &str = "11111111111111111111111111111111";

    fn unhex(value: &str) -> Vec<u8> {
        assert_eq!(value.len() % 2, 0);
        (0..value.len()).step_by(2)
            .map(|i| u8::from_str_radix(&value[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn canonical_numbers_match_cpython_and_roundtrip() {
        let python: Value = serde_json::from_str(include_str!("../tests/process_float_vectors.json")).unwrap();
        for row in python["floats"].as_array().unwrap() {
            let bits = u64::from_str_radix(row[0].as_str().unwrap(), 16).unwrap();
            let value = f64::from_bits(bits);
            let mut encoded = String::new();
            write_float(&mut encoded, value).unwrap();
            assert_eq!(encoded, row[1].as_str().unwrap(), "number with bits {bits:016x}");
            let decoded: f64 = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded.to_bits(), bits);
        }
    }

    #[test]
    fn matches_python_broker_wire_and_correlation() {
        let vectors: Vec<Value> = serde_json::from_str(
            include_str!("../tests/broker_wire_vectors.json"),
        ).unwrap();
        for vector in vectors {
            let name = vector["case"].as_str().unwrap();
            let query = match vector["action"].as_str().unwrap() {
                "request_status" => ReadCall::RequestStatus(ORIGINAL),
                "review_status" => ReadCall::ReviewStatus(ORIGINAL),
                "read_process_output" => ReadCall::ReadProcessOutput {
                    session_id: vector["original"].as_str().unwrap(),
                    offset: vector["offset"].as_u64().unwrap(),
                },
                "await_process_output" => ReadCall::AwaitProcessOutput {
                    session_id: vector["original"].as_str().unwrap(),
                    wait_seconds: vector["wait_seconds"].as_f64().unwrap(),
                },
                "await_command_result" => ReadCall::AwaitCommandResult {
                    pending_id: ORIGINAL,
                    wait_seconds: vector["wait_seconds"].as_f64().unwrap(),
                },
                _ => unreachable!("unknown fixture"),
            };
            let request = PreparedCall::new(CALL, query).unwrap();
            let observed = request.exchange_once(|frame| {
                assert_eq!(frame, unhex(vector["request"].as_str().unwrap()), "{name}");
                Ok(unhex(vector["reply"].as_str().unwrap()))
            });
            let expected = &vector["expected"];
            if expected["error"] == "BrokerReplyUnconfirmed" {
                assert_eq!(observed, Observation::OutcomeUnknown, "{name}");
            } else {
                assert_eq!(observed, Observation::Reply(expected.as_object().unwrap().clone()), "{name}");
            }
        }
    }

    #[test]
    fn matching_exchange_cannot_substitute_another_sessions_output() {
        let session = "3".repeat(48);
        let different = "4".repeat(48);
        for query in [
            ReadCall::ReadProcessOutput { session_id: &session, offset: 0 },
            ReadCall::AwaitProcessOutput { session_id: &session, wait_seconds: 0.0 },
        ] {
            let call = PreparedCall::new(CALL, query).unwrap();
            let packet = encode_frame(&json!({
                "v":VERSION, "action":call.action, "call_id":CALL,
                "result":{"status":"RUNNING", "session_id":different, "stdout":"withheld"}
            }), MAX_REPLY).unwrap();
            assert_eq!(call.exchange_once(|_| Ok(packet)), Observation::OutcomeUnknown);
        }
    }

    #[test]
    fn refuses_truncated_oversized_and_noncanonical_frames() {
        let body = json!({"result":"a","v":1});
        let frame = encode_frame(&body, MAX_REPLY).unwrap();
        for end in 0..frame.len() {
            assert_eq!(decode_frame(&frame[..end], MAX_REPLY), Err(InvalidCall::InvalidFrame));
        }
        let mut trailing = frame.clone();
        trailing.push(0);
        assert!(decode_frame(&trailing, MAX_REPLY).is_err());
        let mut oversized = ((MAX_REPLY + 1) as u32).to_le_bytes().to_vec();
        oversized.resize(MAX_REPLY + 5, b' ');
        assert!(decode_frame(&oversized, MAX_REPLY).is_err());
        let mut state = ((MAX_REPLY) as u32).to_le_bytes().to_vec();
        state.extend_from_slice(b"{\"x\":\"");
        state.resize(MAX_REPLY + 2, b'a');
        state.extend_from_slice(b"\"}");
        assert!(decode_frame(&state, MAX_REPLY).is_ok());
        for raw in [br#"{"v":1,"v":1}"#.as_slice(), br#"{"a": 1}"#, br#"{"f":1e0}"#, b"null"] {
            let frame = [(raw.len() as u32).to_le_bytes().as_slice(), raw].concat();
            assert!(decode_frame(&frame, MAX_REPLY).is_err());
        }
    }

    struct MemoryStream {
        response: std::io::Cursor<Vec<u8>>,
        sent: Vec<u8>,
        write_failure_after: usize,
    }

    impl Read for MemoryStream {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = buffer.len().min(2);
            self.response.read(&mut buffer[..count])
        }
    }

    impl IoWrite for MemoryStream {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let left = self.write_failure_after - self.sent.len();
            if left == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let count = bytes.len().min(left).min(3);
            self.sent.extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn exchanges_one_frame_over_fragmented_stream() {
        let call = PreparedCall::new(CALL, ReadCall::RequestStatus(ORIGINAL)).unwrap();
        let expected = call.frame.clone();
        let result = json!({"status": "UNKNOWN", "request_id": ORIGINAL});
        let response = encode_frame(&json!({
            "v": VERSION, "call_id": CALL, "action": "request_status", "result": result,
        }), MAX_REPLY).unwrap();
        let response_len = response.len();
        let mut stream = MemoryStream {
            response: std::io::Cursor::new(response), sent: Vec::new(),
            write_failure_after: usize::MAX,
        };
        assert_eq!(call.exchange_stream(&mut stream),
                   Observation::Reply(result.as_object().unwrap().clone()));
        assert_eq!(stream.sent, expected);
        assert_eq!(stream.response.position(), response_len as u64);
    }

    #[test]
    fn refuses_bad_stream_lengths_and_never_resends_after_partial_write() {
        for (response, failure_after, consumed) in [
            (vec![0xff; 8], usize::MAX, 4),
            (vec![3, 0, 0, 0, b'{'], usize::MAX, 5),
            (Vec::new(), 2, 0),
        ] {
            let call = PreparedCall::new(CALL, ReadCall::ReviewStatus(ORIGINAL)).unwrap();
            let expected = call.frame.clone();
            let mut stream = MemoryStream {
                response: std::io::Cursor::new(response), sent: Vec::new(),
                write_failure_after: failure_after,
            };
            assert_eq!(call.exchange_stream(&mut stream), Observation::OutcomeUnknown);
            assert_eq!(stream.response.position(), consumed);
            assert_eq!(stream.sent, &expected[..expected.len().min(failure_after)]);
        }
    }

    #[test]
    fn preserves_delivery_uncertainty_and_calls_transport_once() {
        for (error, expected) in [
            (ExchangeError::BeforeSend, Observation::Unavailable),
            (ExchangeError::Unconfirmed, Observation::OutcomeUnknown),
        ] {
            let calls = Cell::new(0);
            let call = PreparedCall::new(CALL, ReadCall::RequestStatus(ORIGINAL)).unwrap();
            assert_eq!(call.exchange_once(|_| {
                calls.set(calls.get() + 1);
                Err(error)
            }), expected);
            assert_eq!(calls.get(), 1);
        }
        let call = PreparedCall::new(CALL, ReadCall::ReviewStatus(ORIGINAL)).unwrap();
        assert_eq!(call.exchange_once(|_| Ok(vec![1, 0, 0, 0])), Observation::OutcomeUnknown);
        assert!(matches!(PreparedCall::new(CALL, ReadCall::RequestStatus("bad")),
                         Err(InvalidCall::InvalidIdentifier)));
        assert!(matches!(PreparedCall::new(CALL, ReadCall::ReadProcessOutput {
            session_id: ORIGINAL, offset: 0,
        }), Err(InvalidCall::InvalidIdentifier)));
        assert!(matches!(PreparedCall::new(CALL, ReadCall::AwaitCommandResult {
            pending_id: ORIGINAL, wait_seconds: 91.0,
        }), Err(InvalidCall::InvalidFrame)));
    }
}
