//! Minimal durable result, not a replay ledger or proof of present UI state.
use crate::command_receipts::{Hold, MAX_TIMESTAMP, ReceiptRow, VERSION, valid_id, live::{Ingress, Worker}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) type WindowIngress = Ingress<WindowReceipt>;
pub(crate) type WindowWorker = Worker<WindowReceipt>;

macro_rules! receipt_values {
    ($name:ident { $($variant:ident : $wire:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub(crate) enum $name { $(#[serde(rename = $wire)] $variant),+ }

        impl $name {
            pub(crate) fn parse(value: &str) -> Option<Self> {
                match value { $($wire => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

receipt_values!(Status {
    Sent: "SENT", NotStarted: "NOT_STARTED", OutcomeUnknown: "OUTCOME_UNKNOWN",
    Denied: "DENIED", TimedOut: "TIMED_OUT",
});
// Same allowlist as window_action_log::Record::valid.
receipt_values!(Reason {
    TargetChanged: "TARGET_CHANGED", OtherWindow: "OTHER_WINDOW", NotInFront: "NOT_IN_FRONT",
    PointRefused: "POINT_REFUSED", NotSupported: "NOT_SUPPORTED", TextRefused: "TEXT_REFUSED",
    Timeout: "TIMEOUT", Unavailable: "UNAVAILABLE", Stopped: "STOPPED", Expired: "EXPIRED",
    Closed: "CLOSED", ReviewUnavailable: "REVIEW_UNAVAILABLE",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind { WindowAction }

// An absent key is valid but an explicit null is not a reason code.
fn present_reason<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Reason>, D::Error> {
    Reason::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowReceipt {
    version: u8,
    kind: Kind,
    action_id: String,
    status: Status,
    #[serde(default, deserialize_with = "present_reason", skip_serializing_if = "Option::is_none")]
    reason: Option<Reason>,
    observed_at_utc: u64,
}

impl WindowReceipt {
    pub(crate) fn new(id: &str, status: Status, reason: Option<Reason>, observed_at_utc: u64) -> Result<Self, Hold> {
        if !valid_id(id) { return Err(Hold::InvalidId); }
        if observed_at_utc > MAX_TIMESTAMP { return Err(Hold::InvalidClock); }
        Ok(Self { version: VERSION, kind: Kind::WindowAction, action_id: id.into(),
            status, reason, observed_at_utc })
    }

    pub(crate) fn reply(&self) -> Value {
        let mut reply = json!({"status":"RECORDED","action_id":self.action_id,
            "recorded_status":self.status,"observed_at_utc":self.observed_at_utc,
            "source":"RECEIPT","origin_verified":false,"required_action":"REPORT_AND_WAIT","auto_retry":false});
        if let Some(reason) = self.reason { reply["recorded_reason"] = json!(reason); }
        reply
    }
}

impl ReceiptRow for WindowReceipt {
    fn validate_wire_shape(bytes: &[u8]) -> Result<(), Hold> {
        // Serde's typed pass still enforces every field and rejects duplicate
        // keys. This additional check excludes its tuple/enum-object syntax.
        let raw: Value = serde_json::from_slice(bytes).map_err(|_| Hold::InvalidFormat)?;
        let valid = raw.as_object().and_then(|top| top.get("records"))
            .and_then(Value::as_array).is_some_and(|rows| rows.iter().all(|row| {
                row.as_object().is_some_and(|fields| {
                    fields.get("kind").is_some_and(Value::is_string) &&
                    fields.get("status").is_some_and(Value::is_string) &&
                    fields.get("reason").is_none_or(Value::is_string)
                })
            }));
        if valid { Ok(()) } else { Err(Hold::InvalidFormat) }
    }

    fn id(&self) -> &str { &self.action_id }
    fn timestamp(&self) -> u64 { self.observed_at_utc }
    fn validate_at(&self, now_utc: u64) -> Result<(), Hold> {
        if self.version != VERSION { return Err(Hold::InvalidFormat); }
        if !valid_id(&self.action_id) { return Err(Hold::InvalidId); }
        if self.observed_at_utc > now_utc { return Err(Hold::InvalidClock); }
        Ok(())
    }
    fn same_result(&self, other: &Self) -> bool { self.status == other.status && self.reason == other.reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_receipts::{MAX_BYTES, MAX_RECORDS, RETENTION_SECONDS, Receipts, RecordResult};

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const AT: u64 = 1_795_000_000;

    fn sample() -> WindowReceipt { WindowReceipt::new(ID, Status::Sent, None, AT).unwrap() }

    #[test]
    fn window_action_receipt_exact_shape_and_terminal_allowlists() {
        let statuses = [("SENT", Status::Sent), ("NOT_STARTED", Status::NotStarted),
            ("OUTCOME_UNKNOWN", Status::OutcomeUnknown), ("DENIED", Status::Denied),
            ("TIMED_OUT", Status::TimedOut)];
        let reasons = [None, Some("TARGET_CHANGED"), Some("OTHER_WINDOW"), Some("NOT_IN_FRONT"),
            Some("POINT_REFUSED"), Some("NOT_SUPPORTED"), Some("TEXT_REFUSED"), Some("TIMEOUT"),
            Some("UNAVAILABLE"), Some("STOPPED"), Some("EXPIRED"), Some("CLOSED"), Some("REVIEW_UNAVAILABLE")];
        for (name, status) in statuses {
            assert_eq!(Status::parse(name), Some(status));
            for raw in reasons {
                let reason = raw.map(|r| Reason::parse(r).unwrap());
                let row = WindowReceipt::new(ID, status, reason, AT).unwrap();
                let mut rows = Receipts::default();
                assert_eq!(rows.insert_row(row.clone(), AT), Ok(RecordResult::Inserted));
                let bytes = rows.encode_rows(AT).unwrap();
                let mut exact = json!({"version":1,"kind":"window_action","action_id":ID,
                    "status":name,"observed_at_utc":AT});
                if let Some(raw) = raw { exact["reason"] = json!(raw); }
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({"records":[exact]}));
                assert_eq!(Receipts::decode_rows(&bytes, AT).unwrap().find_row(ID, AT), Ok(Some(&row)));
            }
        }
        for invalid in ["PENDING", "REFUSED", "UNKNOWN", "COMPLETED", "sent"] {
            assert_eq!(Status::parse(invalid), None);
        }
        for invalid in ["TAKE_NEW_FOREGROUND_PICTURE", "INVENTED", "expired"] {
            assert_eq!(Reason::parse(invalid), None);
        }
        for invalid in ["abc", "ABCDEFABCDEFABCDEFABCDEFABCDEF12", "g123456789abcdef0123456789abcdef"] {
            assert_eq!(WindowReceipt::new(invalid, Status::Sent, None, AT), Err(Hold::InvalidId));
        }
    }

    #[test]
    fn window_action_receipt_rejects_forged_or_unbounded_snapshots() {
        let value = serde_json::to_value(sample()).unwrap();
        for (field, wrong) in [("status", json!("REFUSED")), ("reason", json!("OTHER")),
            ("reason", Value::Null), ("version", json!(2)), ("kind", json!("command_request")),
            ("text", json!("synthetic text")), ("point", json!([1,2])), ("image_id", json!(ID))] {
            let mut row = value.clone();
            row[field] = wrong;
            let bytes = serde_json::to_vec(&json!({"records":[row]})).unwrap();
            assert!(matches!(Receipts::<WindowReceipt>::decode_rows(&bytes, AT),
                Err(Hold::InvalidFormat)));
        }
        for variant in [
            json!([[value]]),
            json!({"records":[[1,"window_action",ID,"SENT",null,AT]]}),
            json!({"records":[{"version":1,"kind":{"window_action":null},"action_id":ID,"status":"SENT","observed_at_utc":AT}]}),
            json!({"records":[{"version":1,"kind":"window_action","action_id":ID,"status":{"SENT":null},"observed_at_utc":AT}]}),
            json!({"records":[{"version":1,"kind":"window_action","action_id":ID,"status":"TIMED_OUT","reason":{"CLOSED":null},"observed_at_utc":AT}]}),
        ] {
            assert_eq!(Receipts::<WindowReceipt>::decode_rows(&serde_json::to_vec(&variant).unwrap(), AT),
                Err(Hold::InvalidFormat));
        }
        let duplicate_key = br#"{"records":[{"version":1,"kind":"window_action","action_id":"0123456789abcdef0123456789abcdef","status":"DENIED","status":"SENT","observed_at_utc":1795000000}]}"#;
        assert_eq!(Receipts::<WindowReceipt>::decode_rows(duplicate_key, AT), Err(Hold::InvalidFormat));
        let dup = serde_json::to_vec(&json!({"records":[value,value]})).unwrap();
        assert!(matches!(Receipts::<WindowReceipt>::decode_rows(&dup, AT), Err(Hold::DuplicateId)));
        let future = serde_json::to_vec(&json!({"records":[value]})).unwrap();
        assert!(matches!(Receipts::<WindowReceipt>::decode_rows(&future, AT-1), Err(Hold::InvalidClock)));
        let mut bounded = br#"{"records":[]}"#.to_vec();
        bounded.resize(MAX_BYTES, b' ');
        assert!(Receipts::<WindowReceipt>::decode_rows(&bounded, AT).is_ok());
        bounded.push(b' ');
        assert!(matches!(Receipts::<WindowReceipt>::decode_rows(&bounded, AT), Err(Hold::TooLarge)));
    }

    #[test]
    fn window_action_receipt_refactor_keeps_legacy_command_bytes() {
        use crate::command_receipts::{Outcome, Receipt};
        let mut rows = Receipts::default();
        assert_eq!(rows.record(Receipt::new(ID, Outcome::Completed, AT).unwrap(), AT),
            Ok(RecordResult::Inserted));
        let old_bytes = br#"{"records":[{"version":1,"kind":"command_request","request_id":"0123456789abcdef0123456789abcdef","outcome":"COMPLETED","observed_at_utc":1795000000}]}"#;
        assert_eq!(rows.to_bytes(AT).unwrap(), old_bytes);
        assert_eq!(Receipts::from_bytes(old_bytes, AT).unwrap(), rows);
        assert_eq!(Receipts::<WindowReceipt>::decode_rows(old_bytes, AT), Err(Hold::InvalidFormat));
    }

    #[test]
    fn window_action_receipt_conflicts_never_replace_or_refresh_and_retention_is_bounded() {
        let mut rows = Receipts::default();
        assert_eq!(rows.insert_row(sample(), AT), Ok(RecordResult::Inserted));
        let before = rows.encode_rows(AT).unwrap();
        assert_eq!(rows.insert_row(WindowReceipt::new(ID,Status::Sent,None,AT+1).unwrap(), AT+1),
            Ok(RecordResult::AlreadyRecorded));
        for (status, reason) in [(Status::Denied, None), (Status::Sent, Some(Reason::Closed))] {
            assert_eq!(rows.insert_row(WindowReceipt::new(ID,status,reason,AT+1).unwrap(), AT+1),
                Err(Hold::ConflictingOutcome));
        }
        assert_eq!(rows.encode_rows(AT+1).unwrap(), before);
        assert!(rows.find_row(ID, AT+RETENTION_SECONDS-1).unwrap().is_some());
        assert!(rows.find_row(ID, AT+RETENTION_SECONDS).unwrap().is_none());

        let mut rows = Receipts::default();
        for i in 0..=MAX_RECORDS {
            let id = format!("{i:032x}");
            assert_eq!(rows.insert_row(WindowReceipt::new(&id, Status::Denied, None, AT).unwrap(), AT),
                Ok(RecordResult::Inserted));
        }
        let bytes = rows.encode_rows(AT).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["records"].as_array().unwrap().len(), MAX_RECORDS);
        assert!(rows.find_row(&format!("{:032x}", 0), AT).unwrap().is_none());
        assert!(rows.find_row(&format!("{MAX_RECORDS:032x}"), AT).unwrap().is_some());
    }
}
