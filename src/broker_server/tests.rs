use super::*;
use crate::{
    broker_policy::BrokerPolicy,
    broker_runner::tests::review_test_manager,
    broker_service::BrokerService,
    broker_wire::{Observation, PreparedCall, ReadCall, VERSION, decode_frame, encode_frame},
    owner_review::{DialogDecision, DialogError, DialogInput, OwnerDialog, OwnerReview, PendingReviews},
    read_files::CommandRoots,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const CALL_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REQUEST_ID: &str = "11111111111111111111111111111111";
const SESSION_ID: &str = "333333333333333333333333333333333333333333333333";

fn owner() -> OwnerEvidence {
    OwnerEvidence {
        sid: "S-1-5-21-100-200-300-1001".into(),
        session: 7,
        authentication_id: (9, 0),
        active: true,
        unlocked: true,
    }
}

pub(super) fn read_calls() -> [ReadCall<'static>; 7] {
    [
        ReadCall::RequestStatus(REQUEST_ID),
        ReadCall::ReviewStatus(REQUEST_ID),
        ReadCall::EditReviewStatus(REQUEST_ID),
        ReadCall::EditRequestStatus(REQUEST_ID),
        ReadCall::ReadProcessOutput { session_id: SESSION_ID, offset: 0 },
        ReadCall::AwaitProcessOutput { session_id: SESSION_ID, wait_seconds: 0.125 },
        ReadCall::AwaitCommandResult { pending_id: REQUEST_ID, wait_seconds: 0.0 },
    ]
}

pub(super) fn fixture_service(watch: SessionWatch) -> BrokerService {
    struct Refuse;
    impl OwnerDialog for Refuse {
        fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
            Err(DialogError::Unavailable)
        }
    }
    let (jobs, _) = review_test_manager(None, None);
    let roots = CommandRoots::from_paths(&[], &[]).expect("empty synthetic roots");
    let review = OwnerReview::for_test(Arc::new(PendingReviews::default()), jobs, watch, Refuse);
    BrokerService::new(BrokerPolicy::new(roots), review)
}

pub(super) fn read_result(call: &ReadCall<'_>) -> Map<String, Value> {
    let result = match call {
        ReadCall::RequestStatus(id) => json!({"status":"UNKNOWN","request_id":id}),
        ReadCall::ReviewStatus(_) => json!({"status":"UNKNOWN"}),
        ReadCall::EditReviewStatus(_) | ReadCall::EditRequestStatus(_) =>
            json!({"status":"OUTCOME_UNKNOWN","error":"BrokerBackendFailed","auto_retry":false}),
        ReadCall::ReadProcessOutput { .. } | ReadCall::AwaitProcessOutput { .. } => json!({"status":"ERROR","error":"UnknownSession"}),
        ReadCall::AwaitCommandResult { pending_id, .. } => json!({"status":"UNKNOWN","pending_id":pending_id}),
    };
    result.as_object().unwrap().clone()
}

fn raw_frame(raw: &[u8]) -> Vec<u8> {
    let mut frame = (raw.len() as u32).to_le_bytes().to_vec();
    frame.extend(raw);
    frame
}

#[test]
fn pipe_name_override_matches_the_python_grammar() {
    let prefix = r"\\.\pipe\SoraCommanderNext-";
    assert!(valid_pipe_name(&format!("{prefix}Broker-1-abc")));
    assert!(valid_pipe_name(&format!("{prefix}{}", "a".repeat(96))));
    for bad in [
        String::new(), prefix.to_owned(), format!("{prefix}{}", "a".repeat(97)),
        format!("{prefix}a_b"), format!("{prefix}a b"), format!("{prefix}a\n"), format!("{prefix}\u{e9}"),
        format!("{prefix}a\\b"), r"\\.\pipe\SoraCommanderNextX-a".to_owned(), r"\\.\pipe\Other-a".to_owned(),
        format!("{}a", prefix.to_ascii_lowercase()),
    ] {
        assert!(!valid_pipe_name(&bad), "{bad:?}");
    }
}

#[test]
fn inbound_bound_allows_max_reply_and_checks_exact_body_size() {
    assert_eq!(body_len(0u32.to_le_bytes()), None);
    assert_eq!(body_len(1u32.to_le_bytes()), Some(1));
    assert_eq!(body_len((MAX_REPLY as u32).to_le_bytes()), Some(MAX_REPLY));
    assert_eq!(body_len((MAX_REPLY as u32 + 1).to_le_bytes()), None);
    assert_eq!(body_len(u32::MAX.to_le_bytes()), None);

    let mut value = json!({"v": VERSION, "action": "request_fixture", "call_id": CALL_ID,
                           "arguments": {"content": ""}});
    let overhead = encode_frame(&value, MAX_REPLY).unwrap().len() - 4;
    value["arguments"]["content"] = json!("x".repeat(MAX_REPLY - overhead));
    let mut frame = encode_frame(&value, MAX_REPLY).unwrap();
    assert_eq!(frame.len(), 4 + MAX_REPLY);
    assert!(decode_request(&frame).is_some());
    frame.push(b'x');
    assert!(decode_request(&frame).is_none());
    frame[..4].copy_from_slice(&(MAX_REPLY as u32 + 1).to_le_bytes());
    assert!(decode_request(&frame).is_none());
    frame.truncate(3);
    assert!(decode_request(&frame).is_none());
}

#[test]
fn correlated_reply_fits_the_frame_bound() {
    let service = fixture_service(SessionWatch::ready_for_test(7));
    let minimal = json!({"v": VERSION, "action": "", "call_id": CALL_ID, "arguments": {}});
    let overhead = service.handle(&encode_frame(&minimal, MAX_REPLY).unwrap()).len() - 4;
    let mut request = json!({"v": VERSION, "action": "a".repeat(MAX_REPLY - overhead),
                             "call_id": CALL_ID, "arguments": {}});
    let decoded = decode_request(&encode_frame(&request, MAX_REPLY).unwrap()).unwrap();
    let reply = service.dispatch(decoded);
    assert_eq!(reply.len(), 4 + MAX_REPLY);

    request["action"] = json!("a".repeat(MAX_REPLY - overhead + 1));
    let frame = encode_frame(&request, MAX_REPLY).unwrap();
    assert!(decode_request(&frame).is_none());
}

#[test]
fn rejects_malformed_noncanonical_and_invalid_envelopes() {
    for body in [
        "",
        "{",
        "[]",
        r#"{"action":"x", "arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}"#,
        r#"{"v":1,"action":"x","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        r#"{"action":"x","action":"x","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}"#,
        r#"{"action":"日本","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}"#,
        r#"{"action":"\u0078","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}"#,
        r#"{"action":"x","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":2}"#,
        r#"{"action":"x","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1.0}"#,
        r#"{"action":"x","arguments":[],"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}"#,
        r#"{"action":"x","arguments":{},"call_id":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","v":1}"#,
        r#"{"action":"x","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","extra":true,"v":1}"#,
        r#"{"action":"x","arguments":{},"v":1}"#,
        r#"{"action":"","arguments":{},"call_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}"#,
    ] {
        assert!(decode_request(&raw_frame(body.as_bytes())).is_none());
    }
}

#[test]
fn service_preserves_python_vector_correlation() {
    let vectors: Vec<Value> = serde_json::from_str(include_str!("../../tests/broker_wire_vectors.json")).unwrap();
    assert!(!vectors.is_empty());
    let service = fixture_service(SessionWatch::ready_for_test(7));
    for vector in vectors {
        let request = vector["request"].as_str().unwrap();
        let wire = (0..request.len()).step_by(2)
            .map(|offset| u8::from_str_radix(&request[offset..offset + 2], 16).unwrap())
            .collect::<Vec<_>>();
        let request = decode_request(&wire).expect("canonical frozen request");
        assert_eq!(Some(request.action.as_str()), vector["action"].as_str());
        let request_id = request.call_id.clone();
        let action = request.action.clone();
        let reply = service.dispatch(request);
        let result = decode_frame(&reply, MAX_REPLY).unwrap();
        assert_eq!(result["call_id"], request_id);
        assert_eq!(result["action"], action);
        assert_eq!(result["v"], VERSION);
        assert!(result["result"]["status"].is_string());
    }
}

#[test]
fn service_classifies_as_reply_for_every_client_read_call() {
    let service = fixture_service(SessionWatch::ready_for_test(7));
    for (index, call) in read_calls().into_iter().enumerate() {
        let expected = read_result(&call);
        let call_id = format!("{index:032x}");
        let prepared = PreparedCall::new(&call_id, call).unwrap();
        let observation = prepared.exchange_once(|frame| {
            let request = decode_request(frame).unwrap();
            Ok(service.dispatch(request))
        });
        assert_eq!(observation, Observation::Reply(expected));
    }
}

#[test]
fn owner_identity_requires_sid_session_logon_and_active_unlocked_non_service_account() {
    let owner = owner();
    let evidence = owner.clone();
    assert!(VerifiedClient::new(&owner, evidence.clone()).is_some());

    for authentication_id in [(10, 0), (9, 2)] {
        assert!(!VerifiedClient::matches_token(&owner, &owner.sid, owner.session, authentication_id));
        let other_logon = OwnerEvidence { authentication_id, ..evidence.clone() };
        assert!(VerifiedClient::new(&owner, other_logon.clone()).is_none());
        assert!(VerifiedClient::new(&other_logon, evidence.clone()).is_none());
    }

    for sid in ["S-1-5-21-100-200-300-401", "S-1-5-18", "S-1-5-19", "S-1-5-20"] {
        let wrong_sid = OwnerEvidence { sid: sid.into(), ..evidence.clone() };
        assert!(VerifiedClient::new(&owner, wrong_sid.clone()).is_none());
        if matches!(sid, "S-1-5-18" | "S-1-5-19" | "S-1-5-20") {
            assert!(VerifiedClient::new(&wrong_sid, wrong_sid.clone()).is_none());
        }
    }
    let wrong_session = OwnerEvidence { session: 8, ..evidence.clone() };
    let locked = OwnerEvidence { unlocked: false, ..evidence.clone() };
    let inactive = OwnerEvidence { active: false, ..evidence };
    for refused in [wrong_session, locked, inactive] {
        assert!(VerifiedClient::new(&owner, refused).is_none());
    }

    let vector: Value = serde_json::from_str(include_str!("../../tests/broker_link_vectors.json")).unwrap();
    assert_eq!(Some(owner.pipe_name().as_str()), vector["pipe_name"].as_str());
}
