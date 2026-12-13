use super::*;
use crate::broker_runner::SessionId;
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_800_000_000;

fn rid(index: u32) -> String { format!("{index:032x}") }
fn sid(index: u32) -> String { format!("{index:048x}") }

fn entry(index: u32, status: &str, exit: Value, data: &[(&str, &[u8])], saved_at: u64) -> Value {
    let mut offset = 0;
    let chunks: Vec<Value> = data.iter().map(|(stream, bytes)| {
        let chunk = json!({"offset": offset, "stream": stream, "data_base64": STANDARD.encode(bytes)});
        offset += bytes.len();
        chunk
    }).collect();
    json!({"request_id": rid(index), "session_id": sid(index), "status": status, "exit_code": exit,
        "captured_bytes": offset, "output_incomplete": false, "saved_at": saved_at,
        "chunks": chunks, "archived_truncated": false})
}

fn file(results: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"version": 1, "results": results})).unwrap()
}

fn record(value: Value) -> Record { serde_json::from_value(value).unwrap() }

fn clock(now: u64) -> Clock { Box::new(move || Ok(now)) }

type Stored = Arc<Mutex<Vec<Vec<u8>>>>;

fn archive(raw: Option<&[u8]>, now: u64) -> (OutputArchive, Stored) {
    let stored = Stored::default();
    let sink = Arc::clone(&stored);
    let archive = OutputArchive::synthetic(raw, clock(now), Box::new(move |bytes| {
        sink.lock().unwrap().push(bytes.to_vec());
        Ok(())
    })).unwrap();
    (archive, stored)
}

fn last(stored: &Stored) -> Value {
    serde_json::from_slice(stored.lock().unwrap().last().unwrap()).unwrap()
}

#[test]
fn validates_each_record_field_like_python() {
    let good = entry(1, "COMPLETED", json!(0), &[("stdout", b"out"), ("stderr", b"err")], NOW);
    assert_eq!(load(&file(std::slice::from_ref(&good))).unwrap().len(), 1);
    for (field, value) in [
        ("request_id", json!("x")), ("request_id", json!("A".repeat(32))), ("request_id", json!(1)),
        ("session_id", json!("a".repeat(47))), ("session_id", json!("A".repeat(48))),
        ("status", json!("INTERRUPTED_UNKNOWN")), ("status", json!("CANCELLING")), ("status", json!(1)),
        ("exit_code", json!(1)), ("exit_code", json!(0.0)), ("exit_code", json!("0")),
        ("captured_bytes", json!(2)), ("captured_bytes", json!(65_537)), ("captured_bytes", json!(-1)),
        ("captured_bytes", json!(true)), ("output_incomplete", json!(0)), ("archived_truncated", json!(1)),
        ("saved_at", json!(0)), ("saved_at", json!(1_u64 << 63)), ("saved_at", json!(1.5)),
        ("chunks", json!({})), ("safe_command", json!({"executable": "x", "argv": [], "cwd": "c"})),
    ] {
        let mut candidate = good.clone();
        candidate[field] = value;
        assert_eq!(load(&file(&[candidate])), Err(ArchiveError::Invalid), "{field}");
    }
    for field in ["request_id", "session_id", "status", "exit_code", "captured_bytes", "output_incomplete",
        "saved_at", "chunks", "archived_truncated"] {
        let mut candidate = good.clone();
        candidate.as_object_mut().unwrap().remove(field);
        assert_eq!(load(&file(&[candidate])), Err(ArchiveError::Invalid), "missing {field}");
    }
    for exit in [json!(-(1_i64 << 31) - 1), json!(1_i64 << 32)] {
        let candidate = entry(1, "FAILED", exit, &[], NOW);
        assert_eq!(load(&file(&[candidate])), Err(ArchiveError::Invalid));
    }
    for exit in [json!(-(1_i64 << 31)), json!((1_i64 << 32) - 1), Value::Null] {
        assert!(load(&file(&[entry(1, "FAILED", exit, &[], NOW)])).is_ok());
    }
    // RUNNING has no exit code; COMPLETED needs an observed zero.
    assert!(load(&file(&[entry(1, "RUNNING", json!(0), &[], NOW)])).is_err());
    assert!(load(&file(&[entry(1, "COMPLETED", Value::Null, &[], NOW)])).is_err());
    assert!(load(&file(&[entry(1, "RUNNING", Value::Null, &[], NOW)])).is_ok());
}

#[test]
fn validates_chunks_counts_and_truncation() {
    let base = entry(1, "FAILED", json!(1), &[("stdout", b"ab"), ("stderr", b"cd")], NOW);
    for (path, value) in [
        ("/chunks/1/offset", json!(3)), ("/chunks/0/offset", json!(1)), ("/chunks/0/stream", json!("STDOUT")),
        ("/chunks/0/data_base64", json!("!!")), ("/chunks/0/data_base64", json!("")),
        ("/chunks/0/data_base64", json!("YWI")), ("/chunks/0/data_base64", json!(" YWI=")),
        ("/captured_bytes", json!(3)),
    ] {
        let mut candidate = base.clone();
        *candidate.pointer_mut(path).unwrap() = value;
        assert_eq!(load(&file(&[candidate])), Err(ArchiveError::Invalid), "{path}");
    }
    let mut extra = base.clone();
    extra["chunks"][0]["extra"] = json!(1);
    assert!(load(&file(&[extra])).is_err());
    // Fewer archived than captured bytes needs the truncation marker.
    let mut short = base.clone();
    short["captured_bytes"] = json!(10);
    assert!(load(&file(std::slice::from_ref(&short))).is_err());
    short["archived_truncated"] = json!(true);
    assert!(load(&file(&[short])).is_ok());
    let big = vec![b'x'; MAX_CAPTURE + 1];
    assert!(load(&file(&[entry(1, "FAILED", json!(1), &[("stdout", &big)], NOW)])).is_err());
    let pieces: Vec<(&str, &[u8])> = (0..=MAX_CHUNKS).map(|i| (if i % 2 == 0 { "stdout" } else { "stderr" }, &b"x"[..])).collect();
    assert!(load(&file(&[entry(1, "FAILED", json!(1), &pieces, NOW)])).is_err());
}

#[test]
fn refuses_bad_files_whole() {
    let one = entry(1, "FAILED", json!(1), &[], NOW);
    for raw in [
        Vec::new(), b"[]".to_vec(), b"{\"version\":2,\"results\":[]}".to_vec(),
        b"{\"version\":1,\"results\":[],\"x\":1}".to_vec(),
        b"{\"version\":1,\"version\":1,\"results\":[]}".to_vec(), b"\xff".to_vec(),
        b"{\"version\":1,\"results\":[]} x".to_vec(), file(&[one.clone(), one.clone()]),
        file(&(1..=33).map(|i| entry(i, "FAILED", json!(1), &[], NOW)).collect::<Vec<_>>()),
        vec![b' '; MAX_BYTES + 1],
    ] {
        assert!(load(&raw).is_err());
        assert!(OutputArchive::synthetic(Some(&raw), clock(NOW), Box::new(|_| Ok(()))).is_err());
    }
    let mut duplicate = String::from_utf8(file(&[one])).unwrap();
    duplicate = duplicate.replacen("\"status\":\"FAILED\"", "\"status\":\"FAILED\",\"status\":\"FAILED\"", 1);
    assert!(load(duplicate.as_bytes()).is_err());
}

#[test]
fn reads_previous_results_as_detached_unknowns_without_replay() {
    let raw = file(&[
        entry(1, "RUNNING", Value::Null, &[("stdout", b"partial")], NOW - 10),
        entry(2, "COMPLETED", json!(0), &[("stdout", b"done\n"), ("stderr", b"warn")], NOW - 5),
        entry(3, "FAILED", json!(1), &[], NOW - MAX_AGE - 1),
    ]);
    let (archive, stored) = archive(Some(&raw), NOW);
    assert_eq!(archive.previous.len(), 2, "records older than seven days are skipped");
    assert!(stored.lock().unwrap().is_empty(), "opening never writes");
    let index = previous_output_reply(&archive.previous, None);
    assert_eq!(index["status"], "OK");
    assert_eq!(index["count"], 2);
    assert_eq!(index["sessions"][0], json!({"request_id": rid(1), "session_id": sid(1),
        "status": "INTERRUPTED_UNKNOWN", "exit_code": null, "captured_bytes": 7, "output_incomplete": true,
        "saved_at": NOW - 10, "archived_truncated": false, "command_identified": false}));
    assert!(index["sessions"][1].get("chunks").is_none(), "the index never carries output");
    let one = previous_output_reply(&archive.previous, Some(&sid(2)));
    assert_eq!(one["status"], "COMPLETED");
    assert_eq!(one["stdout"], "done\n");
    assert_eq!(one["stderr"], "warn");
    assert_eq!(one["chunks"].as_array().unwrap().len(), 2);
    assert_eq!(previous_output_reply(&archive.previous, Some(&sid(3))), json!({"status": "UNKNOWN", "session_id": sid(3)}));
    // A future-dated record needs manual review: the archive does not open.
    let future = file(&[entry(1, "FAILED", json!(1), &[], NOW + FUTURE_SLACK + 1)]);
    assert!(matches!(OutputArchive::synthetic(Some(&future), clock(NOW), Box::new(|_| Ok(()))), Err(ArchiveError::Clock)));
    let edge = file(&[entry(1, "FAILED", json!(1), &[], NOW + FUTURE_SLACK)]);
    assert!(OutputArchive::synthetic(Some(&edge), clock(NOW), Box::new(|_| Ok(()))).is_ok());
}

#[test]
fn checkpoints_keep_saved_bytes_and_final_states_immutable() {
    let (mut archive, stored) = archive(None, NOW);
    let writer = &mut archive.writer;
    writer.checkpoint(record(entry(1, "RUNNING", Value::Null, &[], NOW))).unwrap();
    writer.checkpoint(record(entry(1, "RUNNING", Value::Null, &[("stdout", b"ab")], NOW))).unwrap();
    // Appending and coalescing are allowed; the stream-labelled prefix is not changed.
    writer.checkpoint(record(entry(1, "COMPLETED", json!(0), &[("stdout", b"abc")], NOW + 1))).unwrap();
    let saved = last(&stored);
    for (candidate, why) in [
        (entry(1, "COMPLETED", json!(0), &[("stdout", b"xbc")], NOW + 2), "bytes changed"),
        (entry(1, "COMPLETED", json!(0), &[("stderr", b"abc")], NOW + 2), "stream changed"),
        (entry(1, "FAILED", json!(1), &[("stdout", b"abc")], NOW + 2), "final state changed"),
        (entry(1, "COMPLETED", json!(0), &[("stdout", b"abcd")], NOW), "older checkpoint"),
        (entry(1, "COMPLETED", json!(0), &[("stdout", b"ab")], NOW + 2), "fewer bytes"),
    ] {
        assert_eq!(writer.checkpoint(record(candidate)), Err(ArchiveError::Conflict), "{why}");
    }
    let mut other_request = entry(1, "COMPLETED", json!(0), &[("stdout", b"abc")], NOW + 2);
    other_request["request_id"] = json!(rid(9));
    assert_eq!(writer.checkpoint(record(other_request)), Err(ArchiveError::Conflict));
    let future = entry(2, "RUNNING", Value::Null, &[], NOW + FUTURE_SLACK + 1);
    assert_eq!(writer.checkpoint(record(future)), Err(ArchiveError::Clock));
    assert_eq!(last(&stored), saved, "refused checkpoints write nothing");
    assert_eq!(stored.lock().unwrap().len(), 3);
}

#[test]
fn keeps_the_newest_thirty_two_and_drops_old_records() {
    let old = file(&[entry(40, "FAILED", json!(1), &[], NOW - MAX_AGE - 1)]);
    let (mut archive, stored) = archive(Some(&old), NOW);
    for index in 1..=33 {
        archive.writer.checkpoint(record(entry(index, "FAILED", json!(1), &[], NOW + u64::from(index)))).unwrap();
    }
    let saved = last(&stored);
    let ids: Vec<_> = saved["results"].as_array().unwrap().iter().map(|row| row["session_id"].clone()).collect();
    assert_eq!(ids.len(), MAX_RECORDS);
    assert_eq!(ids[0], sid(2));
    assert_eq!(ids[31], sid(33));
    assert!(!ids.contains(&json!(sid(40))));
}

#[test]
fn a_failed_store_keeps_the_last_history_and_batches_skip_conflicts() {
    let fail = Arc::new(Mutex::new(false));
    let stored = Stored::default();
    let (sink, failing) = (Arc::clone(&stored), Arc::clone(&fail));
    let mut archive = OutputArchive::synthetic(None, clock(NOW), Box::new(move |bytes| {
        if *failing.lock().unwrap() {
            return Err(ArchiveError::File(PrivateFileError::Changed));
        }
        sink.lock().unwrap().push(bytes.to_vec());
        Ok(())
    })).unwrap();
    let writer = &mut archive.writer;
    writer.checkpoint(record(entry(1, "FAILED", json!(1), &[("stdout", b"a")], NOW))).unwrap();
    *fail.lock().unwrap() = true;
    assert!(writer.checkpoint(record(entry(2, "RUNNING", Value::Null, &[], NOW))).is_err());
    *fail.lock().unwrap() = false;
    // Record 1 conflicts (final state changed) and keeps its old copy;
    // record 3 is new. Record 2 was never stored.
    writer.checkpoint_all(vec![
        record(entry(1, "TIMEOUT", Value::Null, &[("stdout", b"a")], NOW)),
        record(entry(3, "RUNNING", Value::Null, &[], NOW)),
    ]).unwrap();
    let saved = last(&stored);
    let rows = saved["results"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["status"], "FAILED");
    assert_eq!(rows[1]["session_id"], sid(3));
    let count = stored.lock().unwrap().len();
    writer.checkpoint_all(vec![record(entry(3, "RUNNING", Value::Null, &[], NOW))]).unwrap();
    assert_eq!(stored.lock().unwrap().len(), count, "an unchanged batch writes nothing");
}

#[test]
fn job_records_coalesce_and_bound_the_prefix() {
    let session = SessionId::parse_wire(&sid(5)).unwrap();
    let mut job = JobSnapshot {
        session, request_id: rid(5), status: JobStatus::Cancelling, exit_code: Some(3), terminal: None,
        captured_bytes: 10_000, overflow: true, output_incomplete: false, error: None, cleanup_error: None,
        ledger_error: None,
    };
    let big = vec![b'z'; 9_000];
    let pieces = [(true, &b"ab"[..]), (true, b"c"), (false, b"d"), (true, &big[..])];
    let running = Record::from_job(&job, pieces, NOW);
    assert_eq!(running.status, Status::Running);
    assert_eq!(running.exit_code, None, "a running job never records an exit code");
    assert!(running.output_incomplete && running.archived_truncated);
    let pairs = running.decoded().unwrap();
    assert_eq!(pairs.len(), MAX_CAPTURE);
    assert_eq!(running.chunks.len(), 3);
    assert_eq!(&pairs[..4], &[(Stream::Stdout, b'a'), (Stream::Stdout, b'b'), (Stream::Stdout, b'c'), (Stream::Stderr, b'd')]);
    job.status = JobStatus::Failed;
    let failed = Record::from_job(&job, pieces, NOW);
    assert_eq!((failed.status, failed.exit_code), (Status::Failed, Some(3)));
    // Alternating one-byte output keeps a bounded prefix of 128 pieces.
    let alternating: Vec<(bool, &[u8])> = (0..300).map(|i| (i % 2 == 0, &b"x"[..])).collect();
    job.captured_bytes = 300;
    let bounded = Record::from_job(&job, alternating, NOW);
    assert_eq!(bounded.chunks.len(), MAX_CHUNKS);
    assert!(bounded.archived_truncated);
    assert!(bounded.decoded().is_ok());
}

#[test]
#[ignore = "Windows native synthetic archive files and ACLs"]
fn native_archive_writes_private_file_reopens_and_refuses_links() {
    use crate::{broker_runner::tests::fixture, owner_storage::ensure_owner_storage};
    use std::fs;
    let parent = fixture();
    let storage = ensure_owner_storage(&parent).expect("synthetic private storage");
    let target = storage.join(NAME);
    let now = unix_now().unwrap();
    let mut archive = OutputArchive::open(&storage).expect("open empty synthetic archive");
    assert!(archive.previous.is_empty());
    archive.writer.checkpoint(record(entry(1, "RUNNING", Value::Null, &[("stdout", b"x")], now))).expect("first write");
    archive.writer.checkpoint(record(entry(1, "FAILED", json!(2), &[("stdout", b"xy")], now))).expect("replace");
    let reopened = OutputArchive::open(&storage).expect("reopen synthetic archive");
    assert_eq!(previous_output_reply(&reopened.previous, Some(&sid(1)))["stdout"], "xy");
    drop((archive, reopened));

    let source = storage.join("synthetic-archive-source");
    fs::rename(&target, &source).expect("move synthetic archive");
    fs::hard_link(&source, &target).expect("create synthetic hard link");
    assert!(matches!(OutputArchive::open(&storage), Err(ArchiveError::File(PrivateFileError::InvalidFile))));
    fs::remove_file(&target).expect("remove synthetic hard link");
    fs::remove_file(&source).expect("remove synthetic archive");
    fs::remove_dir(&storage).expect("remove synthetic storage directory");
    fs::remove_dir(&parent).expect("remove synthetic fixture directory");
}

#[test]
fn unchanged_records_keep_saved_at_and_final_exit_codes_are_fixed() {
    let (mut archive, stored) = archive(None, NOW);
    archive.writer.checkpoint(record(entry(1, "FAILED", json!(1), &[("stdout", b"a")], NOW))).unwrap();
    archive.writer.checkpoint_all(vec![record(entry(1, "FAILED", json!(1), &[("stdout", b"a")], NOW + 30))]).unwrap();
    assert_eq!(stored.lock().unwrap().len(), 1);
    assert_eq!(archive.writer.history[0].saved_at, NOW);
    assert_eq!(archive.writer.checkpoint(record(entry(1, "FAILED", json!(2), &[("stdout", b"a")], NOW + 30))),
        Err(ArchiveError::Conflict));
}
