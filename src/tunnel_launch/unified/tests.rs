use super::*;

const APP: &str = "Synthetic.App_0123456789abc";
const CHILD: ExpectedBroker = ExpectedBroker { pid: 99, created: 771 };

#[test]
fn unified_requires_both_ready_and_the_exact_effective_app_before_the_pipe() {
    let parse = |lines: Vec<String>| {
        let data = format!("{}\r\n{}\r\n", std::str::from_utf8(broker_spawn::SEALED).unwrap(), lines.join("\r\n"));
        let (tx, rx) = mpsc::sync_channel(1);
        let clean = transcript(data.as_bytes(), APP, tx);
        (matches!(rx.try_recv(), Ok(Ok(()))), clean)
    };
    let ready = String::from_utf8(READY.to_vec()).unwrap();
    let stopped = String::from_utf8(STOPPED.to_vec()).unwrap();
    let app = format!("[INFO] Window action pilot: on ({APP})");
    let details = "[INFO] Window language: ja (Windows setting)".to_owned();
    assert_eq!(parse(vec![ready.clone(), details, app.clone(), stopped.clone()]), (true, true));
    assert_eq!(parse(vec![ready.clone(), app.clone()]), (true, false));
    assert_eq!(parse(vec![app.clone(), ready.clone()]), (false, false));
    for invalid in [
        "not a report".to_owned(), ready.clone(), "[INFO] Window action pilot: off (app setting unavailable)".to_owned(),
        format!("[INFO] Window action pilot: on (Other.{APP})"),
        format!("[INFO] Window action pilot: on ({APP}) extra"), "X".repeat(MAX_REPORT),
    ] {
        assert_eq!(parse(vec![ready.clone(), invalid, app.clone(), stopped.clone()]), (false, false));
    }
    assert_eq!(parse(vec![ready]), (false, false));
    let (tx, rx) = mpsc::sync_channel(1);
    assert!(!transcript(std::iter::repeat(b'x').take(MAX_REPORT * 2).collect::<Vec<_>>().as_slice(), APP, tx));
    assert!(rx.try_recv().is_err());
}

#[test]
fn unified_environment_and_argv_are_fixed_and_only_broker_gets_the_window_pilot() {
    let checkout = r"D:\synthetic";
    let env = child_environment("test-profile", |name| {
        assert!(CHILD_ENV.contains(&name));
        assert_ne!(name, "USERPROFILE");
        Some(OsString::from("synthetic"))
    });
    assert_eq!(env.len(), CHILD_ENV.len());
    assert_eq!(env["USERPROFILE"], "test-profile");
    assert!(!env.contains_key("SORA_NEXT_WINDOW_ACTION_PILOT"));
    let command = broker_command(checkout, &env, crate::commander_log_level::Level::Debug);
    assert_eq!(command.executable, r"D:\synthetic\target\debug\sora-commander-broker.exe");
    assert_eq!(command.cwd, checkout);
    assert_eq!(command.argv, ["--owner-settings", checkout].map(OsString::from));
    let vars = command.environment;
    let level = crate::commander_log_level::ENV;
    let receipts = crate::broker_main::Environment::UNIFIED_RECEIPTS_ENV;
    assert_eq!(vars.len(), CHILD_ENV.len() + 5);
    assert_eq!(vars[receipts], "1");
    assert!(!env.contains_key(receipts));
    assert_eq!(vars[broker_spawn::SEAL_ENV], "1");
    assert!(!env.contains_key(broker_spawn::SEAL_ENV));
    assert_eq!(vars["SORA_NEXT_UNIFIED_SCREEN_APPS"],"1");
    assert!(!env.contains_key("SORA_NEXT_UNIFIED_SCREEN_APPS"));
    assert_eq!(vars["SORA_NEXT_WINDOW_ACTION_PILOT"], "1");
    assert_eq!(vars[level], "DEBUG");
    assert!(!env.contains_key(level));
    assert!(vars.keys().all(|key| CHILD_ENV.contains(key) || matches!(*key,"SORA_NEXT_WINDOW_ACTION_PILOT"|"SORA_NEXT_UNIFIED_SCREEN_APPS") || *key == level || *key == broker_spawn::SEAL_ENV || *key == receipts));
    let mut line = "x".repeat(MAX_COMMAND_CHARS - MAX_IDENTITY_CHARS);
    let max = ExpectedBroker { pid: u32::MAX, created: u64::MAX };
    assert!(bind_child(&mut line, max).is_ok());
    assert_eq!(line.len(), MAX_COMMAND_CHARS);
    assert!(bind_child(&mut line, max).is_err());
    assert!(bind_child(&mut String::new(), ExpectedBroker { pid: 0, ..CHILD }).is_err());
    assert!(bind_child(&mut String::new(), ExpectedBroker { created: 0, ..CHILD }).is_err());
}

#[test]
fn unified_announces_receipts_once_after_start_is_accepted() {
    let mut lines = Vec::new();
    assert!(supervise(&mut Fake::default(), &mut |line| lines.push(line.to_owned())).is_ok());
    assert_eq!(lines, [RECEIPTS_MSG, CONNECTED_MSG]);
    let mut failed = Fake { failure: "pipe", ..Fake::default() };
    lines.clear();
    assert!(supervise(&mut failed, &mut |line| lines.push(line.to_owned())).is_err());
    assert!(!lines.iter().any(|line| line == RECEIPTS_MSG));
}

#[derive(Default)]
struct Fake {
    events: Vec<&'static str>,
    failure: &'static str,
    stop_after: Option<usize>,
    client_exit: bool,
    stop_unconfirmed: bool,
}

impl Fake {
    fn step(&mut self, event: &'static str) -> Result<(), Hold> {
        self.events.push(event);
        if self.failure == event { Err(NOT_READY) } else { Ok(()) }
    }
}

impl Session for Fake {
    fn cancelled(&self) -> bool { self.stop_after == Some(self.events.len()) }
    fn spawn_broker(&mut self) -> Result<ExpectedBroker, Hold> {
        self.step("broker")?;
        Ok(CHILD)
    }
    fn await_app(&mut self, _: Instant) -> Result<(), Hold> { self.step("app").map_err(|_| APP_REFUSED) }
    fn verify(&mut self, child: ExpectedBroker, _: Instant) -> Result<(), Hold> {
        assert_eq!(child, CHILD);
        self.step("pipe")
    }
    fn spawn_client(&mut self, child: ExpectedBroker) -> Result<(), Hold> {
        assert_eq!(child, CHILD);
        self.step("client")
    }
    fn monitor(&mut self) -> Result<End, Hold> {
        self.step("observe")?;
        Ok(if self.client_exit { End::ClientExit } else { End::Interrupted })
    }
    fn close_broker_input(&mut self) { self.events.push("eof"); }
    fn stop_client(&mut self, ctrl: bool) -> Result<(), Hold> {
        self.step(if ctrl { "grace" } else { "contain" })
    }
    fn stopped(&mut self, _: Instant) -> Result<(), Hold> {
        self.step("stopped")?;
        if self.stop_unconfirmed { Err(CLEANUP) } else { Ok(()) }
    }
}

#[test]
fn unified_start_is_ordered_one_shot_and_cleanup_includes_all_early_failures() {
    let steps = ["broker", "app", "pipe", "client", "observe"];
    for (i, fault) in steps.iter().enumerate() {
        let mut fake = Fake { failure: fault, ..Fake::default() };
        assert!(supervise(&mut fake, &mut |_| {}).is_err());
        assert_eq!(fake.events[..=i], steps[..=i]);
        assert_eq!(fake.events[i + 1..], ["eof", "contain", "stopped"]);
    }
    for i in 0..=3 {
        let mut fake = Fake { stop_after: Some(i), ..Fake::default() };
        assert!(matches!(supervise(&mut fake, &mut |_| {}), Err(Hold(18, _))));
        assert!(!fake.events.contains(&"client"));
        if i == 0 { assert!(fake.events.is_empty()); }
        else { assert_eq!(fake.events[i..], ["eof", "contain", "stopped"]); }
    }
}

#[test]
fn unified_ctrl_c_during_broker_initialization_uses_eof_without_opening_the_tunnel() {
    let mut fake = Fake { stop_after: Some(1), ..Fake::default() };
    let mut log = Vec::new();
    let result = supervise(&mut fake, &mut |message| log.push(message.to_owned()));
    assert!(matches!(result, Err(Hold(18, _))));
    assert_eq!(fake.events, ["broker", "eof", "contain", "stopped"]);
    assert!(log.is_empty());
}

#[test]
fn unified_app_refusal_and_unconfirmed_shutdown_are_not_conflated() {
    for confirmed in [false, true] {
        let mut report = broker_spawn::SEALED.to_vec();
        report.push(b'\n');
        report.extend_from_slice(READY);
        report.extend_from_slice(b"\n[INFO] Window action pilot: on (Other.App_0123456789abc)\n");
        if confirmed { report.extend_from_slice(STOPPED); report.push(b'\n'); }
        let (tx, rx) = mpsc::sync_channel(1);
        assert_eq!(transcript(report.as_slice(), APP, tx), confirmed);
        assert!(matches!(rx.try_recv(), Ok(Err(Hold(20, line))) if line == APP_REFUSED.1));
        let mut fake = Fake { failure: "app", stop_unconfirmed: !confirmed, ..Fake::default() };
        let mut log = Vec::new();
        let result = supervise(&mut fake, &mut |line| log.push(line.to_owned()));
        let Err(reason) = result else { panic!("reported success without the confirmed app") };
        log.push(reason.1.to_owned()); // final HOLD from the outer launch handler
        assert_eq!(fake.events, ["broker", "app", "eof", "contain", "stopped"]);
        if confirmed { assert_eq!(log, [APP_REFUSED.1]); }
        else { assert_eq!(log, [APP_REFUSED.1, CLEANUP.1]); }
    }
}

#[test]
fn unified_one_ctrl_c_and_client_exit_both_require_verified_shutdown() {
    for (client_exit, tail) in [(false, "grace"), (true, "contain")] {
        for failure in ["", tail, "stopped"] {
            let mut fake = Fake { client_exit, failure, ..Fake::default() };
            let outcome = supervise(&mut fake, &mut |_| {});
            assert_eq!(fake.events, ["broker", "app", "pipe", "client", "observe", "eof", tail, "stopped"]);
            if failure.is_empty() { assert!(matches!(outcome, Ok(0))); }
            else { assert!(matches!(outcome, Err(Hold(22, _)))); }
        }
    }
}


#[test]
fn unified_receipts_pending_attestation_does_not_own_the_cleanup_path() {
    use crate::command_receipts::synthetic::unified::with_blocked_query;
    assert_eq!(STOP_BUDGET, Duration::from_secs(30));
    with_blocked_query(|| {
        let mut fake = Fake { client_exit: true, ..Fake::default() };
        assert_eq!(supervise(&mut fake, &mut |_| {}).ok(), Some(0));
        assert_eq!(fake.events, ["broker", "app", "pipe", "client", "observe", "eof", "contain", "stopped"]);
    });
}


#[path = "receipt_ab.rs"]
mod receipt_ab;


#[test]
fn a1_three_handles_only_and_drop_does_not_kill_the_fake_broker() {
    use broker_spawn::{duplicate, pipe, wait, synthetic::fake};
    use std::{fs::File, io::Read, os::windows::io::AsRawHandle};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    use std::ptr::null_mut;
    fn drain(handle: std::os::windows::io::OwnedHandle) -> String {
        let mut file = File::from(handle);
        let mut bytes = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut n = 0;
            if unsafe { PeekNamedPipe(file.as_raw_handle(), null_mut(), 0, null_mut(), &mut n, null_mut()) } == 0 {
                let error = std::io::Error::last_os_error().raw_os_error().unwrap_or_default() as u32;
                assert!(matches!(error, ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED));
                return String::from_utf8(bytes).unwrap();
            }
            assert!(Instant::now() < deadline, "synthetic EOF not confirmed");
            if n == 0 { thread::sleep(Duration::from_millis(5)); continue; }
            assert!(bytes.len() + n as usize <= 8_192);
            let start = bytes.len();
            bytes.resize(start + n as usize, 0);
            file.read_exact(&mut bytes[start..]).unwrap();
        }
    }

    for unwind in [false, true] {
        let (r, stop) = pipe().unwrap();
        let (transcript, w) = pipe().unwrap();
        let (diagnostic, e) = pipe().unwrap();
        let (extra_input, extra_output) = pipe().unwrap();
        let copies = [r, w, e].each_ref().map(|h| duplicate(h.as_raw_handle(), true).unwrap());
        let handles = copies.each_ref().map(|h| h.as_raw_handle());
        let omitted = duplicate(stop.as_raw_handle(), true).unwrap();
        let omitted_2 = duplicate(extra_output.as_raw_handle(), true).unwrap();
        let excluded = [omitted.as_raw_handle(), omitted_2.as_raw_handle(),
            stop.as_raw_handle(), transcript.as_raw_handle(), diagnostic.as_raw_handle(), extra_input.as_raw_handle()];
        assert!(fake(&[handles[0], handles[0], handles[2]], &excluded, false).is_err());
        assert!(fake(&handles, &excluded, true).is_err());
        let child = fake(&handles, &excluded, false).unwrap();
        drop((copies, omitted, omitted_2, extra_output, extra_input));

        let observer = duplicate(child.raw(), false).unwrap();
        if unwind {
            assert!(std::panic::catch_unwind(move || {
                let _drop_via_unwind = child;
                panic!("synthetic early unwind");
            }).is_err());
        } else {
            fn discard_on_error(_child: broker_spawn::ObservedProcess) -> Result<(), Hold> { Err(CLEANUP) }
            assert!(matches!(discard_on_error(child), Err(Hold(22, _))));
        }
        assert_eq!(wait(observer.as_raw_handle(), 0).unwrap(), None);
        drop(stop);
        assert_eq!(wait(observer.as_raw_handle(), 10_000).unwrap(), Some(0));
        let stdout = drain(transcript);
        let stderr = drain(diagnostic);
        assert!(stdout.contains("A1-SEALED") && stdout.contains("A1-STOPPED"));
        assert!(stdout.contains("A1-STD-REPLICATED") && !stdout.contains("A1-RAW-SEPARATE"));
        assert!(stderr.contains("A1-DIAGNOSTIC") && !stdout.contains("A1-DIAGNOSTIC"));
    }
}

/// Recognize process imports that span lines. This is a source tripwire,
/// not a parser or a proof of Broker reachability.
fn process_import_violation(source: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut line = 1_usize;
    let mut tokens = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") { depth += 1; i += 2; continue; }
        if depth != 0 {
            if bytes[i..].starts_with(b"*/") { depth -= 1; i += 2; }
            else { if bytes[i] == b'\n' { line += 1; } i += 1; }
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            if bytes[i] == b'\n' { line += 1; }
            i += 1;
            continue;
        }
        let raw_prefix = if bytes[i..].starts_with(b"br") || bytes[i..].starts_with(b"cr") { 2 }
            else if bytes[i] == b'r' { 1 } else { 0 };
        if raw_prefix != 0 {
            let mut quote = i + raw_prefix;
            while bytes.get(quote) == Some(&b'#') { quote += 1; }
            if bytes.get(quote) == Some(&b'"') {
                let hashes = quote - (i + raw_prefix);
                i = quote + 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' && bytes.get(i+1..i+1+hashes)
                        .is_some_and(|suffix| suffix.iter().all(|&b| b == b'#')) {
                        i += 1 + hashes;
                        break;
                    }
                    if bytes[i] == b'\n' { line += 1; }
                    i += 1;
                }
                continue;
            }
        }
        if bytes[i] == b'\'' {
            let width = if bytes.get(i+1) == Some(&b'\\') { 3 } else { 2 };
            if bytes.get(i+width) == Some(&b'\'') { i += width + 1; continue; }
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                let byte = bytes[i];
                i += 1;
                if byte == b'\n' { line += 1; }
                if byte == b'\\' && i < bytes.len() {
                    if bytes[i] == b'\n' { line += 1; }
                    i += 1;
                } else if byte == b'"' { break; }
            }
            continue;
        }
        let start = i;
        i += 1;
        if bytes[start].is_ascii_alphanumeric() || bytes[start] == b'_' {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }
        }
        // Non-ASCII bytes are irrelevant to the small ASCII token set.
        tokens.push((&bytes[start..i], line));
    }
    for (idx, (token, line)) in tokens.iter().enumerate() {
        if *token != b"process" { continue; }
        let mut tail = tokens[idx+1..].iter().map(|(token,_)| *token);
        if tail.next() != Some(b":") || tail.next() != Some(b":") { continue; }
        match tail.next() {
            Some(b"Command" | b"Stdio") => return Some(*line),
            Some(b"{") => {
                let mut nesting = 1;
                for item in tail {
                    match item {
                        b"{" => nesting += 1,
                        b"}" => { nesting -= 1; if nesting == 0 { break; } }
                        b";" => break,
                        b"Command" | b"Stdio" if nesting == 1 => return Some(*line),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

#[test]
fn a1_tripwire_catches_multiline_process_imports() {
    for input in [
        "use std::{\n    process::{\n        Command,\n    },\n};",
        "use std::process::{\n    // comment between tokens\n    Stdio as ChildIo,\n};",
        "use std::process::\n    Command as Launcher;",
        "use std::{ process /* outer /* inner */ comment */ :: { \n Command \n } };",
    ] {
        assert!(process_import_violation(input).is_some(), "{input:?}");
    }
    for input in [
        "use std::{process::{\n ExitCode,\n}};\nlet x = DialogSubject::Command;",
        "// use std::process::{Command};\n/* use std::process::Stdio; */",
        "use std::os::windows::process::CommandExt;",
        r#"let s = "process::{Command}";"#,
    ] {
        assert_eq!(process_import_violation(input), None, "{input:?}");
    }
}


#[test]
fn a1_broker_child_launch_source_tripwire() {
    // Source tripwire over src, not a Rust reachability proof. Only known
    // pre-existing CLI uses and exact test-only scopes may use these symbols.
    fn scan(root: &Path, here: &Path) {
        for entry in std::fs::read_dir(here).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            use std::os::windows::fs::MetadataExt;
            let attributes = entry.metadata().unwrap().file_attributes();
            assert!(!kind.is_symlink() && attributes & 0x400 == 0, "source audit refuses reparse points");
            let path = entry.path();
            if kind.is_dir() { scan(root, &path); continue; }
            if path.extension().and_then(|s| s.to_str()) != Some("rs") { continue; }
            let relative = path.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
            let parent_test = match relative.as_str() {
                "tunnel_launch/unified/tests.rs" => Some(("tunnel_launch/unified.rs", "#[cfg(test)]\nmod tests;")),
                "broker_runner/native_tests.rs" => Some(("broker_runner.rs", "#[cfg(test)]\npub(crate) mod tests;")),
                "broker_server/kernel_tests.rs" => Some(("broker_server/windows.rs", "#[cfg(test)]\n#[path = \"kernel_tests.rs\"]\nmod kernel_tests;")),
                _ => None,
            };
            if let Some((parent, marker)) = parent_test {
                let source = std::fs::read_to_string(root.join(parent)).unwrap().replace("\r\n", "\n");
                assert!(source.contains(marker), "test-only reachability changed: {relative}");
                if relative == "broker_runner/native_tests.rs" {
                    let tests = std::fs::read_to_string(root.join("broker_runner/tests.rs")).unwrap();
                    assert!(tests.contains("pub(crate) mod native_tests;"));
                }
                continue;
            }
            let boundary = match relative.as_str() {
                "git_local_read.rs" => Some("\n#[cfg(test)]\nmod tests {"),
                "git_untracked.rs" | "window_action/uia.rs" => Some("\n#[cfg(test)]\nmod "),
                "tunnel_launch/unified/broker_spawn.rs" => Some("\n#[cfg(test)]\npub(super) mod synthetic {"),
                "tunnel_launch.rs" => Some("\n#[cfg(test)]\nmod tests {"),
                _ => None,
            };
            let production = boundary.map_or(text.as_str(), |marker|
                text.split_once(marker).expect("test-only boundary changed").0);
            // Remove only the pinned legacy import, leaving a blank line so
            // the new multi-line scan preserves source line numbers.
            let import_source = if relative == "tunnel_launch.rs" {
                production.lines().map(|line| {
                    if line.trim() == "path::Path, process::{Command, Stdio}, sync::Mutex," { "" } else { line }
                }).collect::<Vec<_>>().join("\n")
            } else { production.to_owned() };
            if let Some(line) = process_import_violation(&import_source) {
                panic!("new process import at {relative}:{line}");
            }

            for (index, line) in production.lines().enumerate() {
                let compact: String = line.split("//").next().unwrap_or("").chars()
                    .filter(|c| !c.is_whitespace()).collect();
                let candidate = ["process::Command", "process::Stdio", "Command::", "Stdio::"]
                    .iter().any(|token| compact.match_indices(token).any(|(offset,_)|
                        compact[..offset].chars().next_back().is_none_or(|c| c != '_' && !c.is_alphanumeric())))
                    || (compact.contains("process::{") && line.split(|c: char| c != '_' && !c.is_alphanumeric())
                        .any(|word| matches!(word, "Command" | "Stdio")));
                let known_cli = relative == "tunnel_launch.rs" && (
                    compact == "path::Path,process::{Command,Stdio},sync::Mutex,"
                    || compact == "letmutclient=Command::new(&ready.client);"
                    || compact == ".stdin(Stdio::null()).stdout(Stdio::inherit()).stderr(Stdio::inherit()).env_clear();");
                assert!(!candidate || known_cli, "new child-launch reference at {relative}:{}", index + 1);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    scan(&root, &root);
    let native = include_str!("../../broker_runner/native.rs");
    assert!(!native.contains(broker_spawn::SEAL_ENV));
    assert!(!CHILD_ENV.contains(&broker_spawn::SEAL_ENV));
    assert!(native.contains("PROC_THREAD_ATTRIBUTE_HANDLE_LIST"));
    assert!(include_str!("../../git_remote_transport.rs").contains("PROC_THREAD_ATTRIBUTE_HANDLE_LIST"));
    let bin = include_str!("../../bin/sora-commander-broker.rs");
    assert!(bin.contains(broker_spawn::SEAL_ENV));
    assert!(bin.contains(std::str::from_utf8(broker_spawn::SEALED).unwrap()));
}

#[test]
fn a1_actual_readiness_path_and_redirected_diagnostics_use_only_a_fake_child() {
    use std::{fs::OpenOptions, os::windows::io::AsRawHandle, sync::atomic::{AtomicUsize, Ordering}};
    use broker_spawn::{synthetic::fake_report, wait};

    struct Trial<'a> {
        stderr: &'a File,
        mode: &'static str,
        fixture: Option<broker_spawn::Broker>,
        receiver: Option<Receiver<Result<(), Hold>>>,
        reader: Option<JoinHandle<bool>>,
        client: bool,
        events: Vec<&'static str>,
    }
    impl Session for Trial<'_> {
        fn cancelled(&self) -> bool { false }
        fn spawn_broker(&mut self) -> Result<ExpectedBroker, Hold> {
            let child = self.fixture.insert(fake_report(self.stderr.as_raw_handle(), self.mode).map_err(|_| NOT_READY)?);
            let output = child.output.take().ok_or(NOT_READY)?;
            let (tx, rx) = mpsc::sync_channel(1);
            self.receiver = Some(rx);
            self.reader = Some(thread::spawn(move || {
                // Libtest surrounds output; remove only the synthetic wrapper.
                // All protocol bytes between the wrapper and STOPPED are sent
                // through the real transcript parser.
                struct Wire { input: io::BufReader<io::Take<File>>, frame: io::Cursor<Vec<u8>>, done: bool }
                impl Read for Wire {
                    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                        if self.frame.position() as usize == self.frame.get_ref().len() {
                            if self.done { return Ok(0); }
                            let mut line = Vec::new();
                            if self.input.read_until(b'\n', &mut line)? == 0 { return Ok(0); }
                            self.done = one_line(&line, MAX_REPORT) == Some(STOPPED);
                            self.frame = io::Cursor::new(line);
                        }
                        self.frame.read(out)
                    }
                }
                let mut input = io::BufReader::new(output.take(12_288));
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match input.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => return false,
                        Ok(_) if line.ends_with(b"A1-WIRE-START\n") || line.ends_with(b"A1-WIRE-START\r\n") => break,
                        _ => {}
                    }
                }
                let mut wire = Wire { input, frame: io::Cursor::new(Vec::new()), done: false };
                let result = transcript(&mut wire, APP, tx);
                // Let the fixture exit after the real EOF without failing
                // libtest's own final printing, even for rejected transcripts.
                let _ = io::copy(&mut wire.input, &mut io::sink());
                result
            }));
            ExpectedBroker::inspect(child.process.pid, &child.process).map_err(|_| NOT_READY)
        }
        fn await_app(&mut self, deadline: Instant) -> Result<(), Hold> {
            await_broker_app(self.receiver.as_ref().ok_or(NOT_READY)?, deadline,
                || false, || broker_live(self.fixture.as_ref().ok_or(NOT_READY)?))
        }
        fn verify(&mut self, _: ExpectedBroker, _: Instant) -> Result<(), Hold> {
            broker_live(self.fixture.as_ref().ok_or(NOT_READY)?)
        }
        fn spawn_client(&mut self, _: ExpectedBroker) -> Result<(), Hold> {
            self.client = true;
            Ok(())
        }
        fn monitor(&mut self) -> Result<End, Hold> { Ok(End::ClientExit) }
        fn close_broker_input(&mut self) {
            self.events.push("eof");
            if let Some(child) = &mut self.fixture { drop(child.stop.take()); }
        }
        fn stop_client(&mut self, _: bool) -> Result<(), Hold> {
            self.events.push("client-stop");
            Ok(())
        }
        fn stopped(&mut self, _: Instant) -> Result<(), Hold> {
            self.events.push("broker-stop");
            let child = self.fixture.as_ref().ok_or(CLEANUP)?;
            // Bounded test wait, no forced process termination.
            if wait(child.process.raw(), 5_000).map_err(|_| CLEANUP)? != Some(0) { return Err(CLEANUP); }
            let reader = self.reader.take().ok_or(CLEANUP)?;
            let limit = Instant::now()+Duration::from_secs(2);
            while !reader.is_finished() && Instant::now() < limit { thread::sleep(POLL); }
            if reader.is_finished() && reader.join().unwrap_or(false) { Ok(()) } else { Err(CLEANUP) }
        }
    }

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for mode in ["report-ok", "report-no-seal", "report-double-seal"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target")
            .join(format!("a1-redirect-{}-{}.txt", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        // create_new ensures the test never opens an existing file. No
        // cleanup through an unknown path; fixtures remain under target.
        let stderr = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
        let mut trial = Trial { stderr: &stderr, mode, fixture: None, receiver: None,
            reader: None, client: false, events: Vec::new() };
        let result = supervise(&mut trial, &mut |_| {});
        let allow = mode == "report-ok";
        assert_eq!(trial.client, allow);
        assert_eq!(result.is_ok(), allow);
        assert_eq!(trial.events, ["eof", "client-stop", "broker-stop"]);
        drop(trial);
        drop(stderr);
        assert!(std::fs::read_to_string(path).unwrap().contains("A1-REDIRECTED-DIAGNOSTIC"));
    }
}
#[path = "relay_a.rs"] mod relay_a;
