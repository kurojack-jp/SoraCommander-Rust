//! Offline feedback for an already-requested window action; no MCP registration,
//! I/O, replay, pixel comparison, OCR or storage.
//!
//! Receipt fields:
//! - action_id: original 32-character lowercase hex ID.
//! - status: decoded window_action_status reply for that same ID.
//! - before / after: decoded capture_window metadata (never image bytes).
//!   Both need distinct image IDs and RFC3339 captured_at_utc with after > before.
//! - followup_authorized: true only when the Owner allowed one follow-up capture.
//! - visual: the human review of the same named target window and control, against
//!   the expected visible result declared before the action. Requires both image IDs,
//!   same_window_and_control=true, comparison_readable=true and result EXPECTED or
//!   NO_VISIBLE_CHANGE. Current capture metadata alone cannot prove window identity.
//!
//! Clients collect "after" at most once and only after a correlated SENT reply.
//! An observation image is not authorization for any further operation. SENT does
//! not prove completion or persistence; save_observation stays NOT_CHECKED.
//! Input adapter/CLI is responsible for bounding serialized receipt size.

use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};

fn id(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| s.len() == 32 && s.bytes().all(|b| {
        b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
    }))
}

fn capture(meta: &Value) -> Option<(&str, DateTime<FixedOffset>)> {
    if meta["status"].as_str() != Some("OK") || meta["can_operate"].as_bool() != Some(true) {
        return None;
    }
    let captured = DateTime::parse_from_rfc3339(meta["captured_at_utc"].as_str()?).ok()?;
    Some((id(&meta["image_id"])?, captured))
}

/// Evaluate only the supplied evidence, without access to the live system.
/// The result contains fixed labels and the original action ID, never caller
/// text, images, image IDs, paths or transport details.
pub fn evaluate(input: Value) -> Value {
    let action_id = id(&input["action_id"]);
    let reason = match (input["status"]["status"].as_str(), input["status"]["reason"].as_str()) {
        (Some("TIMED_OUT"), Some(r @ ("EXPIRED" | "CLOSED"))) => Some(r),
        (Some("NOT_STARTED"), Some(r @ ("STOPPED" | "OTHER_WINDOW" | "UNAVAILABLE" |
            "REVIEW_UNAVAILABLE" | "TARGET_CHANGED" | "NOT_IN_FRONT" | "POINT_REFUSED" |
            "NOT_SUPPORTED" | "TEXT_REFUSED" | "TIMEOUT"))) => Some(r),
        _ => None,
    };
    let answer = |status: &str, observation: &str, diagnostic: &str| json!({
        "action_id": action_id, "operation_status": status, "observation": observation,
        "operation_reason": if matches!(status, "TIMED_OUT" | "NOT_STARTED") { reason } else { None },
        "diagnostic": diagnostic, "save_observation": "NOT_CHECKED", "auto_retry": false,
        "source": "OPERATOR_SUPPLIED_OFFLINE", "independently_verified": false
    });
    let unknown = |diagnostic: &str| answer("UNKNOWN", "INDETERMINATE", diagnostic);
    let Some(original) = action_id else { return unknown("INVALID_ACTION_ID"); };
    let reply = &input["status"];
    if reply.is_null() { return unknown("STATUS_UNAVAILABLE"); }
    if id(&reply["action_id"]) != Some(original) { return unknown("STATUS_UNCORRELATED"); }
    let status = match (reply["status"].as_str(), reply["auto_retry"].as_bool()) {
        (Some(s @ ("SENT" | "PENDING" | "REFUSED" | "DENIED" | "TIMED_OUT" | "NOT_STARTED" |
            "OUTCOME_UNKNOWN" | "UNKNOWN")), Some(false)) => s,
        _ => return unknown("STATUS_INVALID"),
    };
    let inconclusive = |diagnostic: &str| answer(status, "INDETERMINATE", diagnostic);
    if status != "SENT" { return inconclusive("NO_FOLLOWUP_FOR_STATUS"); }
    if input["followup_authorized"].as_bool() != Some(true) {
        return inconclusive("FOLLOWUP_NOT_AUTHORIZED");
    }
    let Some((before, captured_before)) = capture(&input["before"]) else {
        return inconclusive("ORIGINAL_CAPTURE_UNVERIFIED");
    };
    let Some((after, _)) = capture(&input["after"])
        .filter(|(after, captured_after)| *after != before && captured_after > &captured_before)
    else {
        return inconclusive("FOLLOWUP_CAPTURE_UNVERIFIED");
    };
    let visual = &input["visual"];
    if id(&visual["before_image_id"]) != Some(before)
        || id(&visual["after_image_id"]) != Some(after)
        || visual["same_window_and_control"].as_bool() != Some(true)
        || visual["comparison_readable"].as_bool() != Some(true)
    {
        return inconclusive("VISUAL_EVIDENCE_INCONCLUSIVE");
    }
    match visual["result"].as_str() {
        Some(observed @ ("EXPECTED" | "NO_VISIBLE_CHANGE")) => {
            answer(status, observed, "VISUAL_EVIDENCE_CONFIRMED")
        }
        _ => inconclusive("VISUAL_EVIDENCE_INCONCLUSIVE"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ACTION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BEFORE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const AFTER: &str = "cccccccccccccccccccccccccccccccc";

    fn receipt() -> Value {
        json!({
            "action_id": ACTION,
            "status": {"action_id": ACTION, "status":"SENT", "auto_retry":false},
            "followup_authorized": true,
            "before": {"status":"OK", "image_id": BEFORE, "can_operate":true,
                "captured_at_utc":"2026-12-15T00:00:00.123Z"},
            "after": {"status":"OK", "image_id": AFTER, "can_operate":true,
                "captured_at_utc":"2026-12-15T00:00:01.456Z"},
            "visual": {"before_image_id": BEFORE, "after_image_id": AFTER,
                "same_window_and_control": true, "comparison_readable": true, "result":"EXPECTED"}
        })
    }

    #[test]
    fn expected_and_no_visible_change_are_not_operation_or_save_outcomes() {
        for visible in ["EXPECTED", "NO_VISIBLE_CHANGE"] {
            let mut input = receipt();
            input["visual"]["result"] = json!(visible);
            assert_eq!(evaluate(input), json!({
                "action_id":ACTION, "operation_status":"SENT", "observation":visible,
                "diagnostic":"VISUAL_EVIDENCE_CONFIRMED", "save_observation":"NOT_CHECKED",
                "operation_reason":null, "auto_retry":false,
                "source":"OPERATOR_SUPPLIED_OFFLINE", "independently_verified":false
            }));
        }
    }

    #[test]
    fn non_sent_status_is_preserved_and_never_earns_visual_success() {
        for status in ["PENDING","REFUSED","DENIED","TIMED_OUT","NOT_STARTED","OUTCOME_UNKNOWN","UNKNOWN"] {
            let mut input = receipt();
            input["status"]["status"] = json!(status);
            let result = evaluate(input);
            assert_eq!(result["operation_status"], status);
            assert_eq!(result["observation"], "INDETERMINATE");
            assert_eq!(result["diagnostic"], "NO_FOLLOWUP_FOR_STATUS");
        }
    }

    #[test]
    fn absent_opt_in_does_not_use_observation() {
        let mut input = receipt();
        input.as_object_mut().unwrap().remove("followup_authorized");
        assert_eq!(evaluate(input)["diagnostic"], "FOLLOWUP_NOT_AUTHORIZED");
    }

    #[test]
    fn popup_missing_picture_and_stale_picture_are_not_comparable() {
        let mut input = receipt();
        input["before"]["can_operate"] = json!(false);
        assert_eq!(evaluate(input)["diagnostic"], "ORIGINAL_CAPTURE_UNVERIFIED");
        for after in [Value::Null, json!({"status":"ERROR"}), json!({
            "status":"OK", "image_id":BEFORE, "can_operate":true,
            "captured_at_utc":"2026-12-15T00:00:01.456Z"
        }), json!({"status":"OK", "image_id":AFTER, "can_operate":false})] {
            let mut input = receipt();
            input["after"] = after;
            assert_eq!(evaluate(input)["diagnostic"], "FOLLOWUP_CAPTURE_UNVERIFIED");
        }
    }

    #[test]
    fn stale_equal_or_malformed_timestamps_cannot_confirm_observation() {
        for timestamp in ["2026-12-14T23:59:59.999Z", "2026-12-15T00:00:00.123Z",
                          "2026-12-15T09:00:00.123+09:00", "not-a-time"] {
            let mut input = receipt();
            input["after"]["captured_at_utc"] = json!(timestamp);
            assert_eq!(evaluate(input)["diagnostic"], "FOLLOWUP_CAPTURE_UNVERIFIED");
        }
    }

    #[test]
    fn timeout_reason_is_preserved_only_for_known_values_and_original_action() {
        for (reason, expected) in [("EXPIRED",json!("EXPIRED")), ("CLOSED",json!("CLOSED")),
                                   ("private-data",Value::Null)] {
            let mut input = receipt();
            input["status"]["status"] = json!("TIMED_OUT");
            input["status"]["reason"] = json!(reason);
            let output = evaluate(input);
            assert_eq!(output["operation_status"], "TIMED_OUT");
            assert_eq!(output["operation_reason"], expected);
            assert!(!output.to_string().contains("private-data"));
        }
    }

    #[test]
    fn missing_identity_unreadable_field_and_wrong_evidence_ids_remain_unknown() {
        for (key, value) in [
            ("same_window_and_control", json!(false)), ("comparison_readable", json!(false)),
            ("after_image_id", json!(BEFORE)), ("before_image_id", json!(AFTER)),
            ("result", json!("INDETERMINATE")),
        ] {
            let mut input = receipt();
            input["visual"][key] = value;
            let result = evaluate(input);
            assert_eq!(result["observation"], "INDETERMINATE");
            assert_eq!(result["diagnostic"], "VISUAL_EVIDENCE_INCONCLUSIVE");
        }
    }

    #[test]
    fn malformed_status_wrong_action_and_invalid_id_stop_without_echoing_evidence() {
        let mut input = receipt();
        input["status"]["action_id"] = json!(BEFORE);
        assert_eq!(evaluate(input)["diagnostic"], "STATUS_UNCORRELATED");
        let mut input = receipt();
        input["status"]["auto_retry"] = json!(true);
        input["status"]["unexpected"] = json!("private-data");
        let result = evaluate(input);
        assert_eq!(result["diagnostic"], "STATUS_INVALID");
        assert!(!result.to_string().contains("private-data"));
        let mut input = receipt();
        input["action_id"] = json!("invalid");
        assert_eq!(evaluate(input)["action_id"], Value::Null);
        let mut input = receipt();
        input["status"] = Value::Null;
        assert_eq!(evaluate(input)["diagnostic"], "STATUS_UNAVAILABLE");
    }
}