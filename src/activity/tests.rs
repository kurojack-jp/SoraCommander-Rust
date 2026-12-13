use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::read_files::hex_digest;

use super::{contract::{MAX_RECORD_BYTES, MAX_REPLY_BYTES, STATES, check_bytes}, *};

const RID: &str = "00000000000000000000000000000001";
const PID: &str = "22222222222222222222222222222222";
const SID: &str = "333333333333333333333333333333333333333333333333";
const STAMP: &str = "2026-12-02T03:04:05.123456Z";

fn fake_clock() -> (ActivityStore, Arc<AtomicU64>) {
    let elapsed = Arc::new(AtomicU64::new(0));
    let wall_tick = Arc::clone(&elapsed);
    let mono_tick = Arc::clone(&elapsed);
    let start = Instant::now();
    let stamp = DateTime::parse_from_rfc3339(STAMP).unwrap();
    let wall = UNIX_EPOCH + Duration::new(stamp.timestamp() as u64, stamp.timestamp_subsec_nanos());
    let store = ActivityStore::with_clocks(
        move || start + Duration::from_secs(mono_tick.load(Ordering::Relaxed)),
        move || wall + Duration::from_secs(wall_tick.load(Ordering::Relaxed)),
    );
    (store, elapsed)
}

fn view(store: &ActivityStore, query: Query<'_>) -> Value {
    observe(store, query, || Ok(vec![]), || Ok(vec![]), |_| Ok(vec![]))
}

#[test]
fn live_pilot_activity_correlates_existing_pending_id_and_uses_timeout_route() {
    let (store, elapsed) = fake_clock();
    let create = "a".repeat(32);
    store.publish(Record::edit(PID, false, "PENDING"));
    store.publish(Record::edit(&create, true, "PENDING"));
    elapsed.store(1, Ordering::Relaxed);
    store.publish(Record::edit(&create, true, "TIMED_OUT"));
    let observe_one = |id: &str, create, state| observe(&store, Query::Lookup(id), || Ok(vec![]), || Ok(vec![]), |ids| {
        assert!(ids.contains(id));
        Ok(vec![Record::edit(id, create, state)])
    });
    let edited = observe_one(PID, false, "PENDING");
    let row = &edited["records"][0];
    assert_eq!(row["state_source"], "edit");
    assert_eq!(row["operation_type"], "text_edit");
    assert_eq!(row["next_tool"], "edit_review_status");
    assert_eq!(row["next_args"], json!({"pending_id":PID}));
    assert_eq!(row["created_at"], STAMP);
    let timed_out = observe_one(&create, true, "TIMED_OUT");
    let row = &timed_out["records"][0];
    assert_eq!(row["operation_type"], "text_create");
    assert_eq!(row["state"], "TIMED_OUT");
    assert_eq!(row["next_tool"], Value::Null);
    assert_eq!(row["required_action"], "REPORT_AND_WAIT");
    let forgotten = view(&store, Query::Lookup(PID));
    assert_eq!(forgotten["records"][0]["state"], "OUTCOME_UNKNOWN");
    assert_eq!(forgotten["records"][0]["required_action"], "MANUAL_RECONCILIATION");
}

#[test]
fn frozen_python_activity_reply_vectors() {
    fn parity(mut value: Value, bytes: usize, digest: &str) {
        value.sort_all_objects();
        let wire = serde_json::to_vec(&value).unwrap();
        assert_eq!(wire.len(), bytes);
        assert_eq!(hex_digest(&Sha256::digest(wire)), digest);
    }
    // Sorted compact JSON of the same inert vectors in Python revision 8cfe8d40.
    const EMPTY: &str = "ff161a5455f3a6d6c0059be0c00c3d77213db56f6cc641df126a21aafe9d7e36";
    let (store, elapsed) = fake_clock();
    let invalid = json!({"mode":"lookup", "id":RID, "limit":2});
    assert!(Query::parse(invalid.as_object().unwrap()).is_none());
    parity(error_reply(None, "InvalidArguments"), 259, "f835f41bb27ce5ff53638cb48e501f75dadfc564b71218b254363a7c63982a36");
    parity(view(&store, Query::Recent(10)), 242, EMPTY);
    parity(view(&store, Query::Lookup(RID)), 300, "3097c56b65d19292e3df26f43a7c9b5d29786970bc6db63ed180a53ee783429e");
    store.publish(Record::command_reply(RID, None, None, "DENY"));
    parity(view(&store, Query::Recent(10)), 684, "8346d8f3a6218a6d0efee067ee774750154f271684eaefa6b3ad9626f9b3ec3c");
    parity(view(&store, Query::Lookup(RID)), 719, "8bfc9623ad2e7756216c63da0074b22e756976cdec2a8eaab70e259a1bf22a6a");
    elapsed.store(3600, Ordering::Relaxed);
    parity(view(&store, Query::Recent(10)), 242, EMPTY);
}

#[test]
fn a_retired_review_outcome_keeps_activity_readable() {
    let (store, _) = fake_clock();
    store.publish(Record::review(Some(RID), PID, None, "DENY_REVIEW_RETIRED", Some("DENY_REVIEW_RETIRED")));
    // With the dispatcher still holding the outcome, the live review state is shown.
    let reply = observe(&store, Query::Lookup(PID), || Ok(vec![(RID.into(), PID.into(), false)]),
        || Ok(vec![(PID.into(), "DENY_REVIEW_RETIRED".into(), None)]), |_| Ok(vec![]));
    assert_eq!(reply["status"], "OK");
    assert_eq!(reply["records"][0]["state"], "DENY_REVIEW_RETIRED");
    assert_eq!(reply["records"][0]["review_state"], "DENY_REVIEW_RETIRED");
    // Cache only: as Python, a non-activity_only row with no live source reads OUTCOME_UNKNOWN.
    let reply = view(&store, Query::Lookup(PID));
    assert_eq!(reply["status"], "OK");
    assert_eq!(reply["records"][0]["state"], "OUTCOME_UNKNOWN");
    assert_eq!(reply["records"][0]["review_state"], "DENY_REVIEW_RETIRED");
    assert_eq!(view(&store, Query::Recent(10))["status"], "OK");
}

#[test]
fn activity_validates_states_sources_operations_and_inbox_shape() {
    let base = Record::command_reply(RID, Some(PID), Some(SID), "PENDING");
    for state in STATES {
        let row = Record::command_reply(RID, Some(PID), Some(SID), state);
        assert_eq!(row.validate().is_ok(), *state != "CREATED");
    }
    for state in ["NOT_STARTED", "synthetic content", "pending"] {
        assert!(Record::command_reply(RID, None, None, state).validate().is_err());
    }
    for operation in OPERATIONS.iter().filter(|&&name| name != "inbox_drop") {
        assert!(Record { operation_type: (*operation).into(), ..base.clone() }.validate().is_ok());
    }
    assert!(Record { operation_type: "unregistered".into(), ..base.clone() }.validate().is_err());
    for source in ["review", "input", "edit", "activity_only", "inbox"] {
        assert!(Record { state_source: source.into(), ..base.clone() }.validate().is_ok());
    }
    assert!(Record { state_source: "archive".into(), ..base.clone() }.validate().is_err());
    let job = Record::job(RID, SID.into(), "RUNNING");
    assert!(job.validate().is_ok());
    assert!(Record { job_state: Some("CREATED".into()), ..job.clone() }.validate().is_err());
    assert!(Record { job_state: Some("FAILED".into()), ..job.clone() }.validate().is_err());
    for operation in ["send_input", "text_edit", "text_create"] {
        assert!(Record { operation_type: operation.into(), ..job.clone() }.validate().is_err());
    }
    let retired = Record::retired(RID, None);
    assert!(retired.validate().is_ok());
    assert!(Record { state: Some("UNKNOWN".into()), ..retired.clone() }.validate().is_err());
    assert!(Record { job_state: Some("OUTCOME_UNKNOWN".into()), ..retired }.validate().is_err());
    let inbox = Record { request_id: None, session_id: None, operation_type: "inbox_drop".into(),
        state: Some("CREATED".into()), state_source: "inbox".into(), ..base.clone() };
    assert!(inbox.validate().is_ok());
    assert!(Record { request_id: Some(RID.into()), ..inbox.clone() }.validate().is_err());
    assert!(Record { session_id: Some(SID.into()), ..inbox.clone() }.validate().is_err());
    assert!(Record { pending_id: None, ..inbox.clone() }.validate().is_err());
    assert!(Record { review_state: Some("PENDING".into()), ..inbox.clone() }.validate().is_err());
    assert!(Record { job_state: Some("RUNNING".into()), ..inbox.clone() }.validate().is_err());
    assert!(Record { state_source: "activity_only".into(), ..inbox }.validate().is_err());
    assert!(Record { review_state: Some("CREATED".into()), ..base.clone() }.validate().is_err());
    assert!(Record { session_id: Some(RID.into()), ..base.clone() }.validate().is_err());
    assert!(Record { pending_id: Some("A".repeat(32)), ..base.clone() }.validate().is_err());
    assert!(Record { request_id: Some("012".into()), ..base }.validate().is_err());
}

#[test]
fn activity_validates_routes_and_structured_replies() {
    let base = Record::command_reply(RID, Some(PID), Some(SID), "PENDING");
    for (tool, arg) in [("request_status", Some(("request_id", RID))), ("review_status", Some(("pending_id", PID))),
        ("edit_review_status", Some(("pending_id", PID))), ("list_sessions", None), ("recovery_overview", None)]
    {
        let args: Map<_, _> = arg.into_iter().map(|(key, id)| (key.into(), json!(id))).collect();
        let row = Record { next_tool: Some(tool.into()), next_args: args, ..base.clone() };
        assert!(row.validate().is_ok());
        let mut extra = row.clone();
        extra.next_args.insert("extra".into(), Value::Null);
        assert!(extra.validate().is_err());
        if let Some((key, _)) = arg {
            let mut other = row.clone();
            other.next_args.insert(key.into(), json!("f".repeat(32)));
            assert!(other.validate().is_err());
            assert!(Record { next_args: Map::new(), ..row }.validate().is_err());
        }
    }
    assert!(Record { next_tool: Some("run_command".into()), ..base.clone() }.validate().is_err());
    assert!(Record { auto_retry: true, ..base.clone() }.validate().is_err());
    assert!(Record { required_action: "RETRY".into(), ..base.clone() }.validate().is_err());
    let routed = routed(Record::job(RID, SID.into(), "RUNNING")).unwrap();
    let query = Query::Lookup(RID);
    let good = build_reply(query, vec![routed]).into_value();
    assert!(validate_reply(&good, query).is_ok());
    for (key, value) in [("count", json!(1.0)), ("truncated", json!(true)), ("mode", json!("recent")),
        ("id_kind", json!("pending_id")), ("query_id", json!(PID)), ("error", json!("InvalidMetadata")),
        ("next_args", json!({"request_id":PID})), ("status", json!("UNKNOWN")), ("auto_retry", json!(true)),
        ("scope", json!("OTHER_PROCESS")), ("records", json!(vec![&good["records"][0]; 21]))]
    {
        let mut bad = good.clone();
        bad[key] = value;
        assert!(validate_reply(&bad, query).is_err(), "mutated activity field {key}");
    }
    let mut missing = good.clone();
    missing["records"][0].as_object_mut().unwrap().remove("created_at");
    assert!(validate_reply(&missing, query).is_err());
    let mut extra = good;
    extra["records"][0]["command"] = json!("synthetic");
    assert!(validate_reply(&extra, query).is_err());
}

#[test]
fn activity_validates_timestamp_order_and_byte_boundaries() {
    let row = Record::command_reply(RID, None, None, "DENIED");
    let at = |created: &str, updated: &str, finished: Option<&str>| Record {
        created_at: Some(created.into()), updated_at: Some(updated.into()), finished_at: finished.map(str::to_owned), ..row.clone()
    };
    assert!(at("2026-12-02T03:04:05Z", STAMP, Some("2026-12-02T03:04:05.1Z")).validate().is_ok());
    assert!(at(STAMP, "2026-12-02T03:04:05Z", None).validate().is_err());
    assert!(at(STAMP, STAMP, Some("2026-12-02T03:04:05.123457Z")).validate().is_err());
    assert!(at(STAMP, STAMP, Some("2026-12-02T03:04:05Z")).validate().is_err());
    for invalid in ["2026-02-30T03:04:05Z", "2026-12-02T03:04:60Z", "2026-12-02T03:04:05.1234567Z",
        "2026-12-02T03:04:05+00:00", "0000-12-02T03:04:05Z", "2026-12-02t03:04:05z"]
    {
        assert!(at(invalid, invalid, None).validate().is_err());
    }
    assert!(Record { created_at: Some(STAMP.into()), ..row.clone() }.validate().is_err());
    assert!(Record { finished_at: Some(STAMP.into()), ..row.clone() }.validate().is_err());
    assert!(Record { time_basis: "READ_TIME".into(), ..row }.validate().is_err());
    // Valid vocabulary and ID lengths keep real records well below these independent caps.
    for limit in [MAX_RECORD_BYTES, MAX_REPLY_BYTES] {
        assert!(check_bytes(&"x".repeat(limit - 2), limit).is_ok());
        assert!(check_bytes(&"x".repeat(limit - 1), limit).is_err());
    }
}

#[test]
fn activity_store_uses_admission_order_and_non_mutating_ttl() {
    let (store, elapsed) = fake_clock();
    store.publish(Record::command_reply(RID, None, None, "PENDING"));
    elapsed.store(30, Ordering::Relaxed);
    store.publish(Record::command_reply(RID, None, None, "PENDING"));
    assert_eq!(store.snapshot().unwrap()[0].updated_at.as_deref(), Some(STAMP));
    store.publish(Record::command_reply(RID, None, None, "ERROR"));
    for i in 2..=512 {
        store.publish(Record::command_reply(&format!("{i:032x}"), None, None, "DENY"));
    }
    let window = store.snapshot().unwrap();
    assert_eq!(window.len(), 512);
    assert_eq!(window[511].request_id.as_deref(), Some(RID));
    assert_eq!(window[511].created_at.as_deref(), Some(STAMP));
    assert_eq!(window[511].finished_at.as_deref(), Some("2026-12-02T03:04:35.123456Z"));
    elapsed.store(3600, Ordering::Relaxed);
    assert_eq!(store.snapshot().unwrap().len(), 511);
    assert_eq!(store.state.lock().unwrap().rows.len(), 512);
    elapsed.store(3630, Ordering::Relaxed);
    assert!(store.snapshot().unwrap().is_empty());
    for i in 1..=513 {
        store.publish(Record::command_reply(&format!("{i:032x}"), None, None, "DENY"));
    }
    let window = store.snapshot().unwrap();
    assert_eq!(window.len(), 512);
    assert_eq!(window[0].request_id, Some(format!("{:032x}", 513)));
    assert_eq!(window[511].request_id, Some(format!("{:032x}", 2)));
}

#[test]
fn activity_recent_and_lookup_preserve_ambiguity() {
    let (store, _) = fake_clock();
    assert_eq!(view(&store, Query::Lookup(RID))["status"], "UNKNOWN");
    store.publish(Record::command_reply(RID, Some(PID), None, "DENY"));
    assert_eq!(view(&store, Query::Lookup(PID))["id_kind"], "pending_id");
    let second = format!("{:032x}", 2);
    store.publish(Record::command_reply(&second, Some(PID), None, "ERROR"));
    let recent = view(&store, Query::Recent(1));
    assert_eq!(recent["count"], 1);
    assert_eq!(recent["truncated"], true);
    assert_eq!(recent["records"][0]["request_id"], second);
    let ambiguous = view(&store, Query::Lookup(PID));
    assert_eq!(ambiguous["status"], "AMBIGUOUS");
    assert_eq!(ambiguous["count"], 2);
    assert_eq!(ambiguous["truncated"], false);
    assert!(ambiguous["next_tool"].is_null());
    for i in 3..=21 {
        store.publish(Record::command_reply(&format!("{i:032x}"), Some(PID), None, "DENY"));
    }
    let overflow = view(&store, Query::Lookup(PID));
    assert_eq!(overflow["status"], "AMBIGUOUS");
    assert_eq!(overflow["count"], 0);
    assert_eq!(overflow["truncated"], true);
    assert_eq!(overflow["error"], "TooManyMatches");
    assert!(overflow["next_tool"].is_null());
    let other = ActivityStore::default();
    other.publish(Record::command_reply(RID, Some(RID), None, "DENY"));
    let alias = view(&other, Query::Lookup(RID));
    assert_eq!(alias["status"], "AMBIGUOUS");
    assert_eq!(alias["count"], 1);
}

#[test]
fn activity_routes_producer_states_and_retired_rows() {
    let (store, _) = fake_clock();
    let query = Query::Lookup(SID);
    store.publish(Record::job(RID, SID.into(), "COMPLETED"));
    let reply = observe(&store, query, || Ok(vec![]), || Ok(vec![]), |ids| {
        assert!(ids.contains(RID));
        Ok(vec![Record::retired(RID, None)])
    });
    assert_eq!(reply["status"], "OK");
    assert_eq!(reply["next_tool"], "request_status");
    assert_eq!(reply["required_action"], "MANUAL_RECONCILIATION");
    let row = &reply["records"][0];
    assert_eq!(row["state"], "OUTCOME_UNKNOWN");
    assert_eq!(row["state_source"], "retired");
    assert!(row["job_state"].is_null());
    let mut input = Record::command_reply(RID, Some(PID), None, "OUTCOME_UNKNOWN");
    input.operation_type = "send_input".into();
    input.state_source = "input".into();
    let input = routed(input).unwrap();
    assert_eq!(input.next_tool.as_deref(), Some("review_status"));
    assert_eq!(input.required_action, "MANUAL_RECONCILIATION");
    assert!(routed(Record { state: Some("TIMED_OUT".into()), ..input }).unwrap().next_tool.is_none());
    let job = Record { request_id: None, ..Record::job(RID, SID.into(), "RUNNING") };
    assert_eq!(routed(job).unwrap().next_tool.as_deref(), Some("list_sessions"));
    let edit = Record { operation_type: "text_edit".into(),
        ..Record::command_reply(RID, Some(PID), None, "OUTCOME_UNKNOWN") };
    assert_eq!(routed(edit).unwrap().required_action, "MANUAL_RECONCILIATION");
}

#[test]
fn activity_failed_publish_invalidates_instead_of_reading_other_sources() {
    let (store, _) = fake_clock();
    store.publish(Record::command_reply(RID, Some(PID), None, "DENY"));
    store.publish(Record::command_reply(RID, Some(RID), None, "DENY"));
    let query = Query::Lookup(RID);
    assert_eq!(observe(&store, query, || panic!("approval snapshot after invalidation"),
        || panic!("review snapshot after invalidation"), |_| panic!("runner snapshot after invalidation")),
        error_reply(Some(query), "InvalidMetadata"));
    store.invalidate();
    assert_eq!(view(&store, Query::Recent(10)), error_reply(Some(Query::Recent(10)), "InvalidMetadata"));
}
