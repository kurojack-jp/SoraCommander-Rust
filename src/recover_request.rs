//! Offline correlation of one operator-supplied status reply.
//! An ID match is evidence only, not authentication, live state, or retry permission.
use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum Kind { Request, Pending, Action }

impl Kind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "request_id" => Some(Self::Request),
            "pending_id" => Some(Self::Pending),
            "action_id" => Some(Self::Action),
            _ => None,
        }
    }

    fn fields(self) -> (&'static str, &'static str) {
        match self {
            Self::Request => ("request_id", "request_status"),
            Self::Pending => ("pending_id", "review_status"),
            Self::Action => ("action_id", "window_action_status"),
        }
    }

    fn accepts(self, status: &str) -> bool {
        match status {
            "PENDING" | "DENIED" | "TIMED_OUT" | "UNKNOWN" | "NOT_FOUND" |
            "OUTCOME_UNKNOWN" => true,
            "NOT_STARTED" | "REFUSED" => matches!(self, Self::Action),
            "SENT" => matches!(self, Self::Pending | Self::Action),
            "DENY" | "ERROR" | "UNAVAILABLE" | "RUNNING" | "BUSY" | "DENY_REPLAY_GUARD_FULL" |
            "DENY_DUPLICATE_CONFLICT" | "DENY_REVIEW_RETIRED" | "DENY_DUPLICATE_UNKNOWN" |
            "DENY_DUPLICATE_EXPIRED" => !matches!(self, Self::Action),
            "CANCELLING" | "COMPLETED" | "FAILED" | "OUTPUT_LIMIT" | "TIMEOUT" |
            "CANCELLED" | "OUTPUT_INCOMPLETE" => matches!(self, Self::Request),
            _ => false,
        }
    }
}

fn valid_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn report(status: &str, evidence: &str) -> Value {
    json!({
        "status": status,
        "evidence": evidence,
        "source": "OPERATOR_SUPPLIED_OFFLINE",
        "independently_verified": false,
        "auto_retry": false,
    })
}

/// Evaluate `{kind, id, reply}` using a structured reply (not an MCP envelope).
///
/// The names of existing read-only tools are shown for orientation only. This
/// function does not call any tool, open any files, or consult a Broker. It will
/// not infer a pending ID for ordinary reviews whose result omits that ID.
pub fn evaluate(input: Value) -> Value {
    let Some(fields) = input.as_object().filter(|o| o.len() == 3 && o.contains_key("reply")) else {
        return report("UNKNOWN", "INVALID_QUERY");
    };
    let Some(kind) = fields.get("kind").and_then(Value::as_str).and_then(Kind::parse) else {
        return report("UNKNOWN", "INVALID_QUERY");
    };
    let Some(id) = fields.get("id").and_then(Value::as_str).filter(|id| valid_id(id)) else {
        return report("UNKNOWN", "INVALID_QUERY");
    };
    let (field, tool) = kind.fields();
    let tagged = |status, evidence| {
        let mut result = report(status, evidence);
        result["kind"] = json!(field);
        result["id"] = json!(id);
        result["status_tool"] = json!(tool);
        result
    };

    let Some(reply) = fields["reply"].as_object() else {
        return tagged("UNKNOWN", if fields["reply"].is_null() { "NO_REPLY" } else { "INVALID_REPLY" });
    };
    let Some(echo) = reply.get(field).and_then(Value::as_str) else {
        return tagged("UNKNOWN", "UNCORRELATED_REPLY");
    };
    if echo != id {
        return tagged("UNKNOWN", "ID_MISMATCH");
    }
    let Some(status) = reply.get("status").and_then(Value::as_str).filter(|s| kind.accepts(s)) else {
        return tagged("UNKNOWN", "UNSUPPORTED_STATUS");
    };
    let mut result = tagged(status, "MATCHING_SUPPLIED_REPLY");
    if let (true, Some(reason @ ("EXPIRED" | "CLOSED"))) =
        (status == "TIMED_OUT", reply.get("reason").and_then(Value::as_str))
    {
        result["reason"] = json!(reason);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "11111111111111111111111111111111";
    const OTHER: &str = "22222222222222222222222222222222";

    fn run(kind: &str, reply: Value) -> Value { evaluate(json!({"kind":kind,"id":ID,"reply":reply})) }

    #[test]
    fn recover_request_recognizes_matching_request_and_strips_payload() {
        let result = run("request_id",json!({"request_id":ID,"status":"COMPLETED","stdout":"secret",
            "error":"secret","session_id":OTHER,"exit_code":0,"auto_retry":true,"independently_verified":true}));
        assert_eq!(result,json!({"kind":"request_id","id":ID,"status_tool":"request_status",
            "status":"COMPLETED","evidence":"MATCHING_SUPPLIED_REPLY","source":"OPERATOR_SUPPLIED_OFFLINE",
            "independently_verified":false,"auto_retry":false}));
    }

    #[test]
    fn recover_request_does_not_infer_pending_id() {
        let no_echo = run("pending_id",json!({"request_id":ID,"status":"DENIED"}));
        assert_eq!(no_echo["status"],"UNKNOWN");
        assert_eq!(no_echo["evidence"],"UNCORRELATED_REPLY");
        let yes = run("pending_id",json!({"pending_id":ID,"status":"DENIED"}));
        assert_eq!(yes["status"],"DENIED");
        assert_eq!(yes["status_tool"],"review_status");
        let duplicate = run("request_id",json!({"request_id":ID,"status":"DENY_DUPLICATE_UNKNOWN"}));
        assert_eq!(duplicate["status"],"DENY_DUPLICATE_UNKNOWN");
        assert_eq!(duplicate["auto_retry"],false);
    }

    #[test]
    fn recover_request_preserves_unknown_distinctions() {
        for status in ["PENDING","UNKNOWN","OUTCOME_UNKNOWN","NOT_FOUND","NOT_STARTED"] {
            let result = run("action_id",json!({"action_id":ID,"status":status}));
            assert_eq!(result["status"],status);
            assert_eq!(result["status_tool"],"window_action_status");
            assert_eq!(result["auto_retry"],false);
            assert_eq!(result["independently_verified"],false);
        }
        let none = run("action_id",Value::Null);
        assert_eq!(none["status"],"UNKNOWN");
        assert_eq!(none["evidence"],"NO_REPLY");
    }

    #[test]
    fn recover_request_refuses_mismatched_and_wrong_type_ids() {
        let mismatched = run("action_id",json!({"action_id":OTHER,"status":"NOT_STARTED"}));
        assert_eq!(mismatched["status"],"UNKNOWN");
        assert_eq!(mismatched["evidence"],"ID_MISMATCH");
        assert!(!mismatched.to_string().contains(OTHER));
        let wrong = run("action_id",json!({"request_id":ID,"status":"NOT_STARTED"}));
        assert_eq!(wrong["status"],"UNKNOWN");
        assert_eq!(wrong["evidence"],"UNCORRELATED_REPLY");
    }

    #[test]
    fn recover_request_redacts_unsupported_status_and_invalid_input() {
        let result = run("action_id", json!({"action_id":ID,"status":"secret"}));
        assert_eq!(result["status"],"UNKNOWN");
        assert_eq!(result["evidence"],"UNSUPPORTED_STATUS");
        assert!(!result.to_string().contains("secret"));
        let result = evaluate(json!({"kind":"request_id","id":"secret","reply":null}));
        assert_eq!(result["evidence"],"INVALID_QUERY");
        assert!(!result.to_string().contains("secret"));
        let extra = evaluate(json!({"kind":"request_id","id":ID,"reply":null,"tool":"other"}));
        assert_eq!(extra["evidence"],"INVALID_QUERY");
    }

    #[test]
    fn recover_request_keeps_only_known_timeout_reasons() {
        for reason in ["CLOSED","EXPIRED"] {
            let result = run("action_id",json!({"action_id":ID,"status":"TIMED_OUT","reason":reason}));
            assert_eq!(result["status"],"TIMED_OUT");
            assert_eq!(result["reason"],reason);
        }
        let result = run("action_id",json!({"action_id":ID,"status":"TIMED_OUT","reason":"secret"}));
        assert!(result.get("reason").is_none());
    }
}
