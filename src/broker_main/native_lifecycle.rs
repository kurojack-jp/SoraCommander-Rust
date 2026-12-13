use super::*;
use crate::{
    broker_link::DeadlineConnection,
    broker_wire::{MAX_REPLY, VERSION, decode_frame, encode_frame},
    launch_ledger::{LEDGER_NAME, LaunchLedger, ReserveOutcome},
    owner_storage::{OwnerLease, ensure_owner_storage},
    windows_broker_identity::local_owner_evidence,
    windows_broker_pipe::{Gate, WindowsPipeBackend, WindowsPipeConnection},
};
use serde_json::{Value, json};
use std::{
    fs,
    os::windows::fs::MetadataExt,
    panic::catch_unwind,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const WAIT: Duration = Duration::from_secs(20);
// Own gate: the process-wide PIPE_GATE is held by other native pipe tests
// running in parallel, which would refuse this synthetic client.
static TEST_GATE: Gate = Gate::for_test();
const REQUEST: &str = "11111111111111111111111111111111";
const CALL: &str = "22222222222222222222222222222222";

struct EndOnClose(mpsc::Receiver<()>);

impl Read for EndOnClose {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        assert!(self.0.recv().is_err(), "unexpected synthetic stdin data");
        Ok(0)
    }
}

struct ServingOutput {
    tx: mpsc::Sender<()>,
    bytes: Vec<u8>,
    ready: bool,
}

impl Write for ServingOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.ready && self.bytes.starts_with(b"[READY] ") {
            self.tx.send(()).map_err(|_| io::ErrorKind::BrokenPipe)?;
            self.ready = true;
        }
        Ok(())
    }
}

enum FixtureError {
    Check(&'static str),
    Hold(String),
}

fn check(condition: bool, message: &'static str) -> Result<(), FixtureError> {
    if condition { Ok(()) } else { Err(FixtureError::Check(message)) }
}

fn hold(label: &str, error: impl std::fmt::Debug) -> FixtureError {
    FixtureError::Hold(format!("{label}: {error:?}"))
}

#[test]
#[ignore = "Windows native synthetic mutex, storage and named pipe"]
fn native_serves_status_drains_after_eof_and_lists_synthetic_unknown() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let nonce = (u128::from(std::process::id()) << 64) | (now & u128::from(u64::MAX));
    let pipe_name = format!(r"\\.\pipe\SoraCommanderNext-Broker-99999-{nonce:024x}");
    assert!(valid_pipe_name(&pipe_name), "B7b synthetic pipe name grammar verification is required");
    let lease_name = format!(r"Local\SoraCommanderRust.Test.B7b.{nonce:024x}");
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
    assert_directory(&target);
    let fixture = target.join(format!("b7b-broker-startup-{nonce:024x}"));
    fs::create_dir(&fixture).expect("create synthetic B7b fixture");
    let storage = fixture.join("SoraCommanderRust");
    let ledger_path = storage.join(LEDGER_NAME);

    let failure = match exercise_fixture(&fixture, &storage, &ledger_path, &pipe_name, &lease_name) {
        Ok(()) => None,
        Err(FixtureError::Check(message)) => Some(message),
        Err(FixtureError::Hold(error)) => panic!("B7b HOLD; synthetic fixture retained: {error}"),
    };
    clean_fixture(&fixture, &storage, &ledger_path);
    if let Some(message) = failure {
        panic!("{message}");
    }
}

fn exercise_fixture(
    fixture: &Path, storage: &Path, ledger_path: &Path, pipe_name: &str, lease_name: &str,
) -> Result<(), FixtureError> {
    let opened = ensure_owner_storage(fixture).map_err(|error| hold("create synthetic B7b storage", error))?;
    check(opened == storage, "unexpected B7b storage path")?;
    let mut ledger = LaunchLedger::open(ledger_path).map_err(|error| hold("open synthetic B7b ledger", error))?;
    let reserved = ledger.reserve(REQUEST, b"fixture-command", "fixture-program")
        .map_err(|error| hold("seed synthetic B7b ledger", error))?;
    drop(ledger);
    check(reserved == ReserveOutcome::New, "B7b ledger did not reserve a fresh row")?;

    let env = || Environment {
        local_app_data: Some(fixture.into()),
        user_profile: Some(fixture.into()),
        result_archive: true,
        synthetic_lease: Some(lease_name.to_owned()),
        fake_dialog: true,
        ..Environment::default()
    };
    let (input_tx, input_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let args = [
        "--owner-settings".into(), fixture.as_os_str().to_owned(),
        "--pipe-name".into(), pipe_name.into(),
    ];
    let serve_env = env();
    let broker = thread::Builder::new().spawn(move || {
        let mut out = ServingOutput { tx: ready_tx, bytes: Vec::new(), ready: false };
        let mut err = Vec::new();
        let code = run(args, Input::Synthetic(Box::new(EndOnClose(input_rx))), &mut out, &mut err, serve_env);
        let _ = finished_tx.send(());
        (code, out.bytes, err)
    }).map_err(|error| hold("start synthetic B7b worker", error))?;
    let ready = ready_rx.recv_timeout(WAIT);
    let status = if ready.is_ok() {
        catch_unwind(|| synthetic_status(pipe_name))
            .unwrap_or_else(|_| Err(FixtureError::Hold("B7b status check panicked".to_owned())))
            .map(Some)
    } else {
        Ok(None)
    };
    drop(input_tx);
    let stopped = match finished_rx.recv_timeout(WAIT) {
        Err(mpsc::RecvTimeoutError::Timeout) => Err("B7b shutdown deadline expired; worker join unconfirmed".to_owned()),
        _ => match broker.join() {
            Ok((0, out, err)) => Ok((out, err)),
            Ok((code, _, err)) => Err(format!("B7b startup/shutdown exit {code}: {}", String::from_utf8_lossy(&err))),
            Err(_) => Err("B7b worker panicked".to_owned()),
        },
    };
    let (out, err) = match (stopped, &status) {
        (Err(stop), Err(FixtureError::Hold(status))) => return Err(FixtureError::Hold(format!("{status}; {stop}"))),
        (result, _) => result.map_err(FixtureError::Hold)?,
    };
    let status = status?.ok_or(FixtureError::Check("B7b readiness was never observed"))?;

    check(status["status"] == "OK", "unexpected B7b status result")?;
    check(status["remote_ready"] == false && status["rust_gates"] == "NOT_ACCEPTED", "unexpected B7b gates")?;
    check(out.starts_with(b"[READY]") && out.ends_with(b"[STOPPED] Owner Broker stopped.\n"), "unexpected B7b output")?;
    check(err.starts_with(b"[WARN] 1 earlier launch(es)"), "missing B7b UNKNOWN warning")?;
    let replacement = OwnerLease::acquire_synthetic(lease_name).map_err(|error| hold("reacquire synthetic B7b lease", error))?;
    replacement.release().map_err(|error| hold("release replacement synthetic B7b lease", error))?;

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(["--list-unknown", "--pipe-name", pipe_name], Input::Synthetic(Box::new(io::empty())),
        &mut out, &mut err, env());
    if code != 0 {
        return Err(FixtureError::Hold(format!("B7b listing exit {code}: {}", String::from_utf8_lossy(&err))));
    }
    let out = String::from_utf8_lossy(&out);
    check(out.starts_with(REQUEST) && out.contains("fixture-program")
        && out.ends_with("[INFO] 1 launch(es) with an unknown outcome.\n"), "unexpected B7b listing")
}

fn clean_fixture(fixture: &Path, storage: &Path, ledger_path: &Path) {
    // Confirm the tree contains only paths created by this test before deleting.
    assert_directory(fixture);
    if has_only_expected_child(fixture, storage) {
        assert_directory(storage);
        if has_only_expected_child(storage, ledger_path) {
            let ledger = fs::symlink_metadata(ledger_path).expect("inspect synthetic B7b ledger");
            assert!(ledger.is_file() && ledger.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
            fs::remove_file(ledger_path).expect("remove synthetic B7b ledger");
        }
        fs::remove_dir(storage).expect("remove synthetic B7b storage");
    }
    fs::remove_dir(fixture).expect("remove synthetic B7b fixture");
}

fn assert_directory(path: &Path) {
    let metadata = fs::symlink_metadata(path).expect("inspect synthetic B7b directory");
    assert!(metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
}

fn has_only_expected_child(parent: &Path, child: &Path) -> bool {
    let mut entries = fs::read_dir(parent).expect("inspect synthetic B7b directory contents");
    let Some(entry) = entries.next() else { return false };
    let entry = entry.expect("inspect synthetic B7b child");
    assert!(entry.path() == child && entries.next().is_none());
    true
}

fn synthetic_status(name: &str) -> Result<Value, FixtureError> {
    let deadline = Instant::now() + WAIT;
    let wide = name.encode_utf16().chain([0]).collect::<Vec<_>>();
    let lease = TEST_GATE.acquire().map_err(|error| hold("synthetic B7b pipe I/O lease", error))?;
    let handle = WindowsPipeBackend::open(&wide)
        .map_err(|code| hold("synthetic B7b pipe open", io::Error::from_raw_os_error(code as i32)))?;
    let mut connection = WindowsPipeConnection { handle: Some(handle), lease };
    let owner = local_owner_evidence().map_err(|error| hold("B7b fixture Owner identity", error))?;
    let peer = connection.peer(deadline).map_err(|error| hold("synthetic B7b pipe peer", error))?;
    check(owner.eligible() && peer.owner_sid == owner.sid && peer.server_session == owner.session, "unexpected B7b pipe peer")?;

    let request = encode_frame(&json!({"v": VERSION, "call_id": CALL, "action": "status", "arguments": {}}), MAX_REPLY).unwrap();
    let mut sent = 0;
    while sent < request.len() {
        sent += connection.write(&request[sent..], deadline).map_err(|error| hold("write synthetic B7b status", error))?;
    }

    let mut header = [0; 4];
    read_exact(&mut connection, &mut header, deadline)?;
    let size = u32::from_le_bytes(header) as usize;
    check((1..=MAX_REPLY).contains(&size), "invalid B7b reply length")?;
    let mut reply = vec![0; 4 + size];
    reply[..4].copy_from_slice(&header);
    read_exact(&mut connection, &mut reply[4..], deadline)?;
    let reply = decode_frame(&reply, MAX_REPLY).map_err(|_| FixtureError::Check("invalid B7b status reply"))?;
    check(reply["v"] == VERSION && reply["call_id"] == CALL && reply["action"] == "status", "unexpected B7b reply envelope")?;
    Ok(reply["result"].clone())
}

fn read_exact(connection: &mut WindowsPipeConnection, buffer: &mut [u8], deadline: Instant) -> Result<(), FixtureError> {
    for chunk in buffer.chunks_mut(65_536) {
        let mut read = 0;
        while read < chunk.len() {
            read += connection.read(&mut chunk[read..], deadline).map_err(|error| hold("read synthetic B7b status", error))?;
        }
    }
    Ok(())
}
