use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    os::windows::io::{AsHandle, AsRawHandle},
    process::{Command, Stdio},
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_HANDLE, GetHandleInformation, GetLastError, LocalFree},
    Security::SECURITY_ATTRIBUTES,
    System::{Pipes::PeekNamedPipe, Threading::CreateEventW},
    UI::Shell::CommandLineToArgvW,
};

use super::*;
use crate::windows_broker_pipe::owned;

/// Add a minimal manifest to a disposable copy of the test binary, before pinning it.
pub(crate) fn embed_fixture_manifest(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        System::LibraryLoader::{BeginUpdateResourceW, EndUpdateResourceW, UpdateResourceW},
        UI::WindowsAndMessaging::RT_MANIFEST,
    };

    const MANIFEST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0"></assembly>"#;
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: name is NUL-terminated and points at the synthetic fixture copy.
    let update = unsafe { BeginUpdateResourceW(name.as_ptr(), 0) };
    assert!(!update.is_null(), "BeginUpdateResourceW: {}", std::io::Error::last_os_error());
    // SAFETY: the live update handle owns the transaction, type/name are ordinal
    // resources and the manifest has exactly the specified number of readable bytes.
    let ok = unsafe {
        UpdateResourceW(update, RT_MANIFEST, 1 as _, 0x0409, MANIFEST.as_ptr().cast(), MANIFEST.len() as u32)
    };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: discard the still-owned update transaction after failure.
        unsafe { EndUpdateResourceW(update, 1) };
        panic!("UpdateResourceW: {error}");
    }
    // SAFETY: commit and release the still-owned successful update transaction.
    let ok = unsafe { EndUpdateResourceW(update, 0) };
    assert_ne!(ok, 0, "EndUpdateResourceW: {}", std::io::Error::last_os_error());
}

const FIXTURE_NAME: &str = "broker_runner::tests::native_tests::fixture_child";
pub(crate) const FIXTURE_ARGS: &[&str] = &["--exact", FIXTURE_NAME, "--ignored", "--nocapture"];
const RELEASE: &str = "release-exit-fixture";
pub(crate) const VERIFY_STDIN: &str = "verify-repl-stdin-fixture";

#[test]
#[ignore = "only acts as a child of the B4 native fixture test"]
fn fixture_child() {
    if !std::env::args_os().skip(1).eq(FIXTURE_ARGS.iter().copied()) {
        return;
    }
    let Ok(mode) = std::env::var(native::FIXTURE_ENV) else { return };
    if let Some(raw) = mode.strip_prefix("exit:") {
        let handle = raw.parse::<usize>().expect("fixture handle") as _;
        let mut flags = 0;
        // SAFETY: the numeric fixture value is only queried, never read as a pointer.
        let found = unsafe { GetHandleInformation(handle, &mut flags) };
        // SAFETY: read the thread's last Win32 error immediately after the query.
        let code = unsafe { GetLastError() };
        assert_eq!((found, code), (0, ERROR_INVALID_HANDLE), "decoy handle inherited");
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        println!("fixture:stdout");
        eprintln!("fixture:stderr");
        std::io::stdout().flush().unwrap();
        wait_until(|| Path::new(RELEASE).is_file());
        std::process::exit(23);
    }
    match mode.as_str() {
        "repl-stdin" => {
            // Read no more than the approved line, leaving every extra byte
            // in the pipe until the parent has observed the send and replay replies.
            let mut input = File::from(std::io::stdin().as_handle().try_clone_to_owned().unwrap());
            let mut line = [0; 7];
            input.read_exact(&mut line).unwrap();
            assert_eq!(&line, b"987654\n");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !Path::new(VERIFY_STDIN).is_file() {
                assert!(Instant::now() < deadline, "stdin fixture verification deadline");
                thread::sleep(POLL);
            }
            let mut available = 0;
            // SAFETY: input owns the live read handle and available is writable.
            let ok = unsafe {
                PeekNamedPipe(input.as_raw_handle(), null_mut(), 0, null_mut(), &mut available, null_mut())
            };
            assert_ne!(ok, 0, "inspect synthetic stdin: {}", std::io::Error::last_os_error());
            assert_eq!(available, 0, "trailing stdin bytes after the approved line");
            std::io::stdout().write_all(&line).unwrap();
            std::io::stdout().flush().unwrap();
        }
        "b6" => {
            println!("fixture:b6-stdout");
            eprintln!("fixture:b6-stderr");
        }
        "overflow" => {
            std::io::stdout().write_all(&[b'x'; 256]).unwrap();
            std::io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(10));
        }
        "sleep" => {
            println!("fixture:sleeping");
            std::io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(10));
        }
        "grandchild" => {
            let mut child = Command::new(std::env::current_exe().expect("fixture executable"))
                .args(FIXTURE_ARGS)
                .env_clear()
                .envs(native::child_environment(std::env::vars_os()))
                .env(native::FIXTURE_ENV, "grandchild-ready")
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
                .spawn().expect("start only the current test binary as grandchild");
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            loop {
                let read = stdout.read_line(&mut line).expect("read grandchild marker");
                assert!(read != 0, "grandchild exited before announcing readiness");
                if line.trim_end_matches(['\r', '\n']) == "fixture:grandchild-ready" {
                    break;
                }
                line.clear();
            }
            assert!(child.try_wait().expect("poll grandchild").is_none());
            println!("fixture:grandchild-running");
            std::io::stdout().flush().unwrap();
        }
        "grandchild-ready" => {
            println!("fixture:grandchild-ready");
            std::io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(10));
        }
        _ => {}
    }
}

fn launch_fixture(
    runner: &mut JobManager, cwd: &Path, seq: u32, timeout: f64, output_limit: u32,
) -> SessionId {
    let executable = std::env::current_exe().expect("fixture executable");
    let command = LaunchCommand::new(
        executable.to_str().expect("fixture executable is Unicode").into(),
        FIXTURE_ARGS.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd.to_str().expect("fixture directory is Unicode").into(),
        timeout, output_limit, id(seq),
    ).expect("valid test binary command");
    running(runner.start(approved(command, &live_watch())))
}

pub(crate) fn fixture_runner(path: &Path, mode: impl Into<OsString>) -> JobManager {
    JobManager::with_spawner(
        open(path), Box::new(native::WindowsSpawner { fixture: Some(mode.into()) }),
    )
}

pub(crate) fn verify_interactive_stdin_handle_flags() {
    use windows_sys::Win32::Foundation::HANDLE_FLAG_INHERIT;
    let _lock = crate::broker_runner::spawn_inheritance_guard_for_test();
    let (reader, writer) = native::make_stdin_pipe().expect("create synthetic stdin pipe");
    for (handle, expected) in [(reader, HANDLE_FLAG_INHERIT), (writer, 0)] {
        let mut flags = 0;
        // SAFETY: this loop owns the handle and flags is writable.
        let ok = unsafe { GetHandleInformation(handle.as_raw_handle(), &mut flags) };
        assert_ne!(ok, 0, "query stdin pipe handle flags: {}", std::io::Error::last_os_error());
        assert_eq!(flags & HANDLE_FLAG_INHERIT, expected);
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

#[test]
#[ignore = "requires native suspended process creation with manifest-bearing test copies"]
fn native_suspended_image_matches_only_the_expected_pinned_name() {
    let root = fixture();
    let current = std::env::current_exe().expect("current synthetic test binary");
    let copy = |folder| {
        let dir = root.join(folder);
        fs::create_dir(&dir).expect("create synthetic image folder");
        let path = dir.join("python.exe");
        fs::copy(&current, &path).expect("copy synthetic test binary");
        embed_fixture_manifest(&path);
        path
    };
    let a = copy("image-a");
    let b = copy("image-b");
    let pinned = InteractivePython::pin(&a).expect("pin synthetic image A");
    let expected = crate::owner_storage::native_final_name(pinned.0._handles.last().unwrap())
        .expect("native name of pinned image A");
    let cwd = root.to_str().unwrap();
    let cmd = LaunchCommand::new(a.to_str().unwrap().into(), vec![], cwd.into(), 60.0, 8192, id(1)).unwrap();
    let spawner = native::WindowsSpawner::default();
    // No Broker pipe, interactive stdin pipe or review. The stdio handles
    // still follow the normal spawn guard, and the fixture is never resumed.
    for (application, expected, result) in [
        (&a, Some(expected.clone()), Ok(())),
        (&b, Some(expected), Err(OperationError::new("ImageMismatch"))),
        (&a, None, Err(OperationError::new("ImageExpectedNameMissing"))),
    ] {
        let guard = crate::broker_runner::spawn_inheritance_guard_for_test();
        let mut child = spawner.prepare_at(&cmd, application.to_str().unwrap(), cwd, expected)
            .expect("prepare synthetic image");
        let sealed = child.create_suspended().and_then(|()| child.seal_parent_handles());
        let checked = sealed.and_then(|()| child.check_image());
        let discarded = child.discard();
        drop(guard);
        assert_eq!(discarded, Ok(()), "discard the suspended synthetic image");
        assert_eq!(checked, result);
    }
}

#[test]
#[ignore = "queries limits on an empty native Windows Job Object"]
fn native_job_restricts_only_external_user_handles_and_retains_kill_on_close() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_HANDLES,
        JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    };

    let job = native::create_job().expect("create restricted empty job");
    let mut ui_limits = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
    // SAFETY: job is live and ui_limits is writable storage for the requested class.
    let queried = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(), JobObjectBasicUIRestrictions,
            (&mut ui_limits as *mut JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
            size_of_val(&ui_limits) as u32, null_mut(),
        )
    };
    assert_ne!(queried, 0, "query UI restrictions: {}", std::io::Error::last_os_error());
    assert_eq!(ui_limits.UIRestrictionsClass, JOB_OBJECT_UILIMIT_HANDLES);

    let mut extended_limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: job is live and extended_limits is writable storage for the requested class.
    let queried = unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(), JobObjectExtendedLimitInformation,
            (&mut extended_limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&extended_limits) as u32, null_mut(),
        )
    };
    assert_ne!(queried, 0, "query extended limits: {}", std::io::Error::last_os_error());
    assert_ne!(extended_limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
}

#[test]
#[ignore = "requires native Job Object, pipe and process creation access"]
fn native_fixture_lifecycle_and_handle_allowlist() {
    use std::os::windows::io::AsRawHandle;

    let cwd = fixture();
    let ledger = cwd.join(LEDGER_NAME);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: 1,
        lpSecurityDescriptor: null_mut(),
    };
    let mut events = Vec::new();
    // Keep the decoy value beyond the small handle range normally used at child startup.
    for _ in 0..96 {
        // SAFETY: valid attributes create an unnamed event and owned assumes its unique handle.
        let event = owned(unsafe { CreateEventW(&attributes, 1, 0, null()) })
            .expect("CreateEventW for fixture decoy");
        events.push(event);
    }
    let decoy = events.last().unwrap().as_raw_handle() as usize;
    let mut runner = fixture_runner(&ledger, format!("exit:{decoy}"));
    let started = Instant::now();
    let session = launch_fixture(&mut runner, &cwd, 1, 5.0, 4096);
    assert_eq!(row(&ledger, &id(1)).as_deref(), Some("UNKNOWN"));
    fs::write(cwd.join(RELEASE), []).expect("release synthetic exit fixture");
    let snapshot = wait_finished(&runner, session);
    assert_eq!(snapshot.status, JobStatus::Failed,
        "native fixture 1 (exit), elapsed={:?}: {snapshot:?}", started.elapsed());
    assert_eq!(snapshot.terminal, Some(TerminalEvidence { exit_code: 23, active_processes: 0 }));
    let output = runner.read(session, 0).unwrap();
    assert!(contains(&output.stdout, b"fixture:stdout"));
    assert!(contains(&output.stderr, b"fixture:stderr"));
    assert_eq!(row(&ledger, &id(1)).as_deref(), Some("TERMINAL"));
    runner.close().unwrap();
    drop(events);
    drop(runner);

    for (seq, mode, timeout, limit, expected) in [
        (2, "overflow", 5.0, 128, JobStatus::OutputLimit),
        (3, "sleep", 0.10, 4096, JobStatus::Timeout),
        (4, "sleep", 5.0, 4096, JobStatus::Cancelled),
        (5, "grandchild", 5.0, 4096, JobStatus::Completed),
    ] {
        let mut runner = fixture_runner(&ledger, mode);
        let started = Instant::now();
        let session = launch_fixture(&mut runner, &cwd, seq, timeout, limit);
        if expected == JobStatus::Cancelled {
            wait_until(|| contains(&runner.read(session, 0).unwrap().stdout, b"fixture:sleeping"));
            assert_eq!(runner.stop(session).unwrap().status, JobStatus::Cancelling);
        }
        let snapshot = wait_finished(&runner, session);
        assert_eq!(snapshot.status, expected,
            "native fixture {seq} ({mode}), timeout={timeout}s, elapsed={:?}: {snapshot:?}", started.elapsed());
        assert_eq!(snapshot.terminal.unwrap().active_processes, 0);
        assert_eq!(row(&ledger, &id(seq)).as_deref(), Some("TERMINAL"));
        if expected == JobStatus::OutputLimit {
            assert_eq!(snapshot.captured_bytes, 128);
            assert!(snapshot.overflow);
        }
        if mode == "grandchild" {
            assert!(contains(&runner.read(session, 0).unwrap().stdout, b"fixture:grandchild-running"));
        }
        runner.close().unwrap();
    }
}

#[test]
#[ignore = "requires the native Windows command-line parser"]
fn msvc_argument_quoting_round_trips_through_command_line_to_argv() {
    let application = r"C:\Synthetic Space\fixture.exe";
    let mut expected = vec![application.to_owned()];
    expected.extend(["", "plain", "two words", "space\t tab", r#"quote"in"#, r"C:\tail\",
        r"C:\space tail\\", r#"backs\\\"quote"#, "\"", "☃"].map(str::to_owned));
    let line = native::command_line(application, &expected[1..]);
    let mut argc = 0;
    // SAFETY: line is NUL-terminated and argc is a writable result.
    let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut argc) };
    assert!(!argv.is_null(), "CommandLineToArgvW failed");
    let mut actual = Vec::new();
    // SAFETY: the parser returned argc pointers to live NUL-terminated strings in one allocation.
    unsafe {
        for &argument in std::slice::from_raw_parts(argv, argc as usize) {
            let mut size = 0;
            while *argument.add(size) != 0 {
                size += 1;
            }
            actual.push(String::from_utf16_lossy(std::slice::from_raw_parts(argument, size)));
        }
        LocalFree(argv.cast());
    }
    assert_eq!(actual, expected);
}
