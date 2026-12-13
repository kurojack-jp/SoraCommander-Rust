use super::*;
use crate::{broker_runner::{SessionId, tests::fixture}, owner_storage::{StorageError, ensure_owner_storage}};
use std::{fs, io, os::windows::fs::symlink_file};

fn row(id: u32, status: &str) -> Value {
    json!({"session_id": format!("{id:048x}"), "status": status, "pid": 4242,
        "exit_code": 0, "captured_bytes": 10, "output_incomplete": false})
}

fn bytes(rows: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"version": 1, "sessions": rows})).unwrap()
}

fn invalid(raw: &[u8]) {
    assert_eq!(read_previous(raw), Err(JournalError::InvalidSnapshot));
}

#[test]
fn validates_each_journal_field_and_its_type() {
    for (field, replacement) in [
        ("session_id", json!(1)), ("session_id", json!("a".repeat(47))),
        ("session_id", json!("A".repeat(48))), ("session_id", json!("g".repeat(48))),
        ("status", json!(1)), ("status", json!("DEFERRED")), ("status", json!("CANCELLING")),
        ("status", json!("INTERRUPTED_UNKNOWN")), ("pid", json!(true)), ("pid", json!(-1)),
        ("pid", json!(1.0)), ("exit_code", json!(false)), ("exit_code", json!(0.0)),
        ("exit_code", json!("0")), ("captured_bytes", json!(true)), ("captured_bytes", json!(-1)),
        ("captured_bytes", json!(16_777_217)), ("captured_bytes", json!(0.0)),
        ("output_incomplete", json!(0)), ("output_incomplete", json!("true")),
        ("request_id", json!("unexpected")),
    ] {
        let mut candidate = row(1, "COMPLETED");
        candidate[field] = replacement;
        invalid(&bytes(&[candidate]));
    }
    for field in ["session_id", "status", "pid", "exit_code", "captured_bytes", "output_incomplete"] {
        let mut candidate = row(1, "COMPLETED");
        candidate.as_object_mut().unwrap().remove(field).unwrap();
        invalid(&bytes(&[candidate]));
    }
    let mut edge = row(1, "FAILED");
    edge["pid"] = json!(u64::MAX);
    edge["captured_bytes"] = json!(MAX_CAPTURE);
    for code in [json!(i64::MIN), json!(u64::MAX), Value::Null] {
        edge["exit_code"] = code;
        let previous = read_previous(&bytes(std::slice::from_ref(&edge))).unwrap();
        assert_eq!(previous_reply(&previous)["sessions"][0], edge);
    }
    let raw = |pid, exit, captured| format!(r#"{{"version":1,"sessions":[{{"session_id":"{:048x}","status":"FAILED","pid":{pid},"exit_code":{exit},"captured_bytes":{captured},"output_incomplete":false}}]}}"#, 1);
    let zero = read_previous(raw("-0", "-0", "-0").as_bytes()).unwrap();
    assert_eq!(zero[0].pid, 0);
    assert_eq!(zero[0].exit_code, Some(Number::from(0)));
    assert_eq!(zero[0].captured_bytes, 0);
    invalid(raw("18446744073709551616", "0", "0").as_bytes());
    invalid(raw("0", "-9223372036854775809", "0").as_bytes());
    invalid(raw("0", "18446744073709551616", "0").as_bytes());
}

#[test]
fn refuses_nonobjects_versions_duplicate_keys_and_non_utf8() {
    for raw in [
        r#"{"sessions":[]}"#, r#"{"version":1}"#, r#"{"version":true,"sessions":[]}"#,
        r#"{"version":1.0,"sessions":[]}"#, r#"{"version":2,"sessions":[]}"#,
        r#"{"version":1,"sessions":{}}"#, r#"{"version":1,"sessions":[],"extra":0}"#,
        r#"{"version":1,"version":1,"sessions":[]}"#, r#"{"version":1,"sessions":[],"sessions":[]}"#,
        r#"[1,[]]"#, r#"{"version":1,"sessions":[]}{}"#,
    ] {
        invalid(raw.as_bytes());
    }
    let sid = "a".repeat(48);
    invalid(format!(r#"{{"version":1,"sessions":[["{sid}","COMPLETED",0,0,0,false]]}}"#).as_bytes());
    invalid(format!(r#"{{"version":1,"sessions":[{{"session_id":"{sid}","status":"COMPLETED","pid":0,"pid":0,"exit_code":0,"captured_bytes":0,"output_incomplete":false}}]}}"#).as_bytes());
    invalid(format!(r#"{{"version":1,"sessions":[{{"session_id":"{sid}","status":"COMPLETED","pid":0,"exit_code":null,"exit_code":null,"captured_bytes":0,"output_incomplete":false}}]}}"#).as_bytes());
    invalid(b"{\"version\":1,\"sessions\":[],\"\xff\":0}");
}

#[test]
fn enforces_size_and_unique_session_ids_on_read_and_write() {
    let rows: Vec<_> = (0..=256).map(|index| row(index, "COMPLETED")).collect();
    let parsed = read_previous(&bytes(&rows[..256])).unwrap();
    assert_eq!(parsed.len(), 256);
    assert!(encode(&parsed).unwrap().len() < MAX_BYTES);
    invalid(&bytes(&rows));
    let overflow = serde_json::from_value(row(256, "COMPLETED")).unwrap();
    let mut parsed = parsed;
    parsed.push(overflow);
    assert_eq!(encode(&parsed), Err(JournalError::InvalidSnapshot));
    invalid(&bytes(&[row(1, "COMPLETED"), row(1, "FAILED")]));
    parsed = read_previous(&bytes(&[row(1, "COMPLETED")])).unwrap();
    parsed.push(serde_json::from_value(row(1, "FAILED")).unwrap());
    assert_eq!(encode(&parsed), Err(JournalError::InvalidSnapshot));

    let mut at_limit = bytes(&rows[..256]);
    at_limit.resize(MAX_BYTES, b' ');
    assert_eq!(read_previous(&at_limit).unwrap().len(), 256);
    at_limit.push(b' ');
    invalid(&at_limit);
}

#[test]
fn compact_metadata_and_interrupted_recovery_preserve_terminal_rows() {
    let rows: Vec<_> = [row(1, "RUNNING"), row(2, "COMPLETED")].into_iter()
        .map(|row| serde_json::from_value(row).unwrap()).collect();
    let encoded = encode(&rows).unwrap();
    let expected = format!(concat!(
        "{{\"version\":1,\"sessions\":[{{\"session_id\":\"{:048x}\",\"status\":\"RUNNING\",",
        "\"pid\":4242,\"exit_code\":0,\"captured_bytes\":10,\"output_incomplete\":false}},",
        "{{\"session_id\":\"{:048x}\",\"status\":\"COMPLETED\",",
        "\"pid\":4242,\"exit_code\":0,\"captured_bytes\":10,\"output_incomplete\":false}}]}}",
    ), 1, 2);
    assert_eq!(encoded, expected.as_bytes());
    let previous = read_previous(&encoded).unwrap();
    assert_eq!(previous[0].status, Status::InterruptedUnknown);
    assert!(previous[0].exit_code.is_none());
    assert_eq!(previous[1], rows[1]);
    assert_eq!(encode(&previous), Err(JournalError::InvalidSnapshot));
}

#[test]
fn cancelling_projects_as_running_for_both_journal_and_recovery() {
    let session = SessionId::parse_wire(&"a".repeat(48)).unwrap();
    let job = JobSnapshot {
        session, request_id: "synthetic".into(), status: JobStatus::Cancelling,
        exit_code: None, terminal: None, captured_bytes: 3, overflow: false, output_incomplete: false,
        error: None, cleanup_error: None, ledger_error: None,
    };
    let row = SessionRow::from_job(&job, 4242);
    let encoded = encode(std::slice::from_ref(&row)).unwrap();
    let raw: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(raw["sessions"][0]["status"], "RUNNING");
    assert_eq!(read_previous(&encoded).unwrap()[0].status, Status::InterruptedUnknown);
    let live = recovery_reply(&[], [(row, job.request_id)], ArchiveView::NotEnabled);
    assert_eq!(live["sessions"][0]["status"], "RUNNING");
    assert_eq!(live["sessions"][0]["next_step"], "OBSERVE_EXISTING_SESSION");
    assert_eq!(job.status, JobStatus::Cancelling);
}

fn native_result<T>(result: Result<T, JournalError>) -> T {
    result.unwrap_or_else(|error| match error {
        JournalError::File(PrivateFileError::Io(code))
        | JournalError::File(PrivateFileError::Storage(StorageError::System(code) | StorageError::AclUnavailable(code))) => {
            panic!("synthetic journal file operation: {}", io::Error::from_raw_os_error(code as i32))
        }
        JournalError::File(PrivateFileError::Storage(StorageError::NtStatus(status))) => {
            panic!("synthetic journal file operation: NTSTATUS 0x{:08X}", status as u32)
        }
        _ => panic!("synthetic journal file operation: {error:?}"),
    })
}

#[test]
#[ignore = "Windows native synthetic journal files, ACLs and links"]
fn native_write_replace_and_refuse_unsafe_targets() {
    let parent = fixture();
    let storage = native_result(ensure_owner_storage(&parent).map_err(|error| PrivateFileError::from(error).into()));
    let target = storage.join(NAME);
    let source = storage.join("synthetic-link-source");
    let mut journal = native_result(SessionJournal::open(&storage, false));
    assert!(journal.previous.is_empty());
    // Each write requires the ACL check on the open stage and the reopened replacement.
    let first = serde_json::from_value(row(1, "RUNNING")).unwrap();
    native_result(journal.writer.write(&[first]));
    let initial = native_result(SessionJournal::open(&storage, false));
    assert_eq!(initial.previous[0].status, Status::InterruptedUnknown);
    let next = serde_json::from_value(row(2, "COMPLETED")).unwrap();
    native_result(journal.writer.write(&[next]));
    let replaced = native_result(SessionJournal::open(&storage, false));
    assert_eq!(previous_reply(&replaced.previous), json!({"sessions": [row(2, "COMPLETED")], "count": 1}));
    assert_eq!(initial.previous[0].status, Status::InterruptedUnknown);
    assert!(journal.previous.is_empty());
    drop((initial, replaced));

    fs::rename(&target, &source).unwrap_or_else(|error| panic!("move synthetic target: {error}"));
    fs::hard_link(&source, &target).unwrap_or_else(|error| panic!("create synthetic hard link: {error}"));
    for result in [SessionJournal::open(&storage, false).map(|_| ()), journal.writer.write(&[])] {
        assert_eq!(result, Err(JournalError::File(PrivateFileError::InvalidFile)));
    }
    assert!(fs::symlink_metadata(&target).expect("inspect synthetic hard link").file_type().is_file());
    fs::remove_file(&target).unwrap_or_else(|error| panic!("remove synthetic hard link: {error}"));

    symlink_file(&source, &target).unwrap_or_else(|error| panic!("create synthetic symbolic link: {error}"));
    for result in [SessionJournal::open(&storage, false).map(|_| ()), journal.writer.write(&[])] {
        assert_eq!(result, Err(JournalError::File(PrivateFileError::InvalidFile)));
    }
    assert_eq!(fs::read_link(&target).expect("inspect synthetic symbolic link"), source);
    fs::remove_file(&target).unwrap_or_else(|error| panic!("remove synthetic symbolic link: {error}"));
    assert!(fs::symlink_metadata(&source).expect("inspect synthetic source").file_type().is_file());
    fs::remove_file(&source).unwrap_or_else(|error| panic!("remove synthetic source: {error}"));
    drop(journal);
    fs::remove_dir(&storage).unwrap_or_else(|error| panic!("remove synthetic storage directory: {error}"));
    fs::remove_dir(&parent).unwrap_or_else(|error| panic!("remove synthetic fixture directory: {error}"));
}
