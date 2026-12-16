//! Broker startup with explicit standard-handle inheritance and non-terminating ownership.
use crate::git_remote_transport::command_line;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    marker::PhantomData,
    mem::{size_of, size_of_val},
    os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle}},
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, GetHandleInformation, DUPLICATE_SAME_ACCESS,
        ERROR_INSUFFICIENT_BUFFER, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE},
        Pipes::CreatePipe,
        Threading::{CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
            InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
            CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW},
    },
};

pub(super) const SEAL_ENV: &str = "SORA_NEXT_UNIFIED_BROKER_SEAL";
pub(super) const SEALED: &[u8] = b"[SEALED] Standard handles v1.";

fn ok(result: i32) -> io::Result<()> {
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}
fn valid(handle: HANDLE) -> bool { !handle.is_null() && handle != INVALID_HANDLE_VALUE }
fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if !valid(handle) { return Err(io::Error::other("invalid new handle")); }
    // Only called with newly returned, uniquely owned handles.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
pub(super) fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut r, mut w) = (null_mut(), null_mut());
    ok(unsafe { CreatePipe(&mut r, &mut w, null(), 0) })?;
    Ok((own(r)?, own(w)?))
}
pub(super) fn duplicate(handle: HANDLE, inherit: bool) -> io::Result<OwnedHandle> {
    if !valid(handle) { return Err(io::Error::other("invalid fixture handle")); }
    let current = unsafe { GetCurrentProcess() };
    let mut copy = null_mut();
    ok(unsafe { DuplicateHandle(current, handle, current, &mut copy, 0,
        i32::from(inherit), DUPLICATE_SAME_ACCESS) })?;
    own(copy)
}
fn flags(handle: HANDLE) -> io::Result<u32> {
    if !valid(handle) { return Err(io::Error::other("invalid standard handle")); }
    let mut flags = 0;
    ok(unsafe { GetHandleInformation(handle, &mut flags) })?;
    Ok(flags)
}
fn distinct(handles: &[HANDLE; 3]) -> bool {
    handles.iter().enumerate().all(|(i,h)| valid(*h) && !handles[..i].contains(h))
}
#[repr(align(16))]
struct Slot { _space: [u8; 16] }
struct Attributes<'a> {
    raw: LPPROC_THREAD_ATTRIBUTE_LIST,
    _slots: Vec<Slot>,
    _holds: PhantomData<&'a [HANDLE; 3]>,
}
impl<'a> Attributes<'a> {
    fn new(handles: &'a [HANDLE; 3]) -> io::Result<Self> {
        if !distinct(handles) { return Err(io::Error::other("invalid handle list")); }
        for handle in handles {
            if flags(*handle)? & HANDLE_FLAG_INHERIT == 0 {
                return Err(io::Error::other("non-inheritable list member"));
            }
        }
        let mut size = 0;
        let probe = unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        let error = io::Error::last_os_error();
        if probe != 0 || size == 0 || error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
        let mut slots: Vec<_> = (0..size.div_ceil(size_of::<Slot>()))
            .map(|_| Slot { _space: [0;16] }).collect();
        let raw = slots.as_mut_ptr().cast();
        ok(unsafe { InitializeProcThreadAttributeList(raw, 1, 0, &mut size) })?;
        let attributes = Self { raw, _slots: slots, _holds: PhantomData };
        ok(unsafe { UpdateProcThreadAttribute(raw, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(), size_of_val(handles), null_mut(), null()) })?;
        Ok(attributes)
    }
}
impl Drop for Attributes<'_> {
    fn drop(&mut self) { unsafe { DeleteProcThreadAttributeList(self.raw) }; }
}

// Closing this observer never waits for or terminates the process.
pub(super) struct ObservedProcess {
    handle: OwnedHandle,
    pub(super) pid: u32,
}
impl AsRawHandle for ObservedProcess {
    fn as_raw_handle(&self) -> RawHandle { self.handle.as_raw_handle() }
}
impl ObservedProcess {
    pub(super) fn raw(&self) -> HANDLE { self.as_raw_handle() }
}

pub(super) fn wait(handle: HANDLE, ms: u32) -> io::Result<Option<u32>> {
    match unsafe { WaitForSingleObject(handle, ms) } {
        WAIT_TIMEOUT => Ok(None),
        WAIT_OBJECT_0 => {
            let mut code = 0;
            ok(unsafe { GetExitCodeProcess(handle, &mut code) })?;
            Ok(Some(code))
        }
        _ => Err(io::Error::last_os_error()),
    }
}


pub(super) struct Broker {
    pub(super) process: ObservedProcess,
    pub(super) stop: Option<OwnedHandle>,
    pub(super) output: Option<File>,
}

pub(super) struct Spec {
    pub(super) executable: OsString,
    pub(super) cwd: OsString,
    pub(super) argv: Vec<OsString>,
    pub(super) environment: super::Environment,
}

pub(super) fn spawn(spec: &Spec) -> io::Result<Broker> {
    // A console handle, a redirected file, or a redirected pipe must be
    // duplicated as-is. An unavailable diagnostic endpoint is a refusal.
    spawn_with_stderr(spec, unsafe { GetStdHandle(STD_ERROR_HANDLE) })
}

fn spawn_with_stderr(spec: &Spec, stderr: HANDLE) -> io::Result<Broker> {
    if !Path::new(&spec.executable).is_absolute() || !Path::new(&spec.cwd).is_absolute() {
        return Err(io::Error::other("not absolute"));
    }
    let (input, stop) = pipe()?;
    let (report, output) = pipe()?;
    // This is synchronous on the launcher thread, before any ClientJob or
    // report reader exists. No broader spawn runs in the duplication window.
    let stdin_copy = duplicate(input.as_raw_handle(), true)?;
    let stdout_copy = duplicate(output.as_raw_handle(), true)?;
    let stderr_copy = duplicate(stderr, true)?;
    let list = [&stdin_copy,&stdout_copy,&stderr_copy].map(|h| h.as_raw_handle());
    let process = create(spec, &list, true)?;
    // No fallible work between CreateProcess success and owning EOF+process.
    Ok(Broker { process, stop: Some(stop), output: Some(File::from(report)) })
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) { return Err(io::Error::other("embedded NUL")); }
    units.push(0);
    Ok(units)
}

fn environment_block(values: &super::Environment) -> io::Result<Vec<u16>> {
    let mut entries: Vec<_> = values.iter().collect();
    // Keys are fixed ASCII. Windows sorts the block ignoring case.
    entries.sort_unstable_by_key(|(name,_)| name.to_ascii_uppercase());
    let mut block = Vec::new();
    let mut previous = None;
    for (key,value) in entries {
        if key.is_empty() || !key.is_ascii() || key.contains(['=', '\0'])
            || previous.is_some_and(|prior: &str| prior.eq_ignore_ascii_case(key)) {
            return Err(io::Error::other("invalid environment key"));
        }
        previous = Some(*key);
        block.extend(key.encode_utf16().chain([b'=' as u16]));
        block.extend(wide(value)?);
    }
    if block.is_empty() { block.push(0); }
    block.push(0);
    Ok(block)
}

// The only non-explicit call site is the synthetic Win32 negative control.
fn create(spec: &Spec, handles: &[HANDLE; 3], explicit: bool) -> io::Result<ObservedProcess> {
    let executable = wide(&spec.executable)?;
    let cwd = wide(&spec.cwd)?;
    if spec.argv.iter().any(|a| a.encode_wide().any(|u| u == 0)) {
        return Err(io::Error::other("embedded NUL in argument"));
    }
    let mut cmd = command_line(&spec.executable, &spec.argv);
    let env = environment_block(&spec.environment)?;
    #[cfg(not(test))]
    if !explicit { return Err(io::Error::other("explicit handle list is required")); }
    let attrs = if explicit { Some(Attributes::new(handles)?) } else { None };
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: (if explicit { size_of::<STARTUPINFOEXW>() } else { size_of::<STARTUPINFOW>() }) as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: handles[0], hStdOutput: handles[1], hStdError: handles[2],
            ..Default::default()
        },
        lpAttributeList: attrs.as_ref().map_or(null_mut(), |attrs| attrs.raw),
    };
    let mut info = PROCESS_INFORMATION::default();
    let extended = if explicit { EXTENDED_STARTUPINFO_PRESENT } else { 0 };
    ok(unsafe { CreateProcessW(executable.as_ptr(), cmd.as_mut_ptr(), null(), null(), 1,
        CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT | extended, env.as_ptr().cast(),
        cwd.as_ptr(), &startup.StartupInfo, &mut info) })?;
    // CreateProcessW success provides two new owned handles. Do not run a
    // fallible probe before the caller can close the child's private stdin.
    let process = ObservedProcess {
        handle: unsafe { OwnedHandle::from_raw_handle(info.hProcess) },
        pid: info.dwProcessId,
    };
    drop(unsafe { OwnedHandle::from_raw_handle(info.hThread) });
    Ok(process)
}

#[cfg(test)]
pub(super) mod synthetic {
use super::*;
use std::{io::Read, thread, time::{Duration, Instant}};
use windows_sys::Win32::{
    Foundation::SetHandleInformation,
    System::Console::{STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
};
pub(in super::super) const MARK: &str = "SORA_A1_SYNTHETIC";
const LIMIT_MS: u32 = 5_000;
const UNI: &str = "日本語 folder\\引用\"";

fn seal_all(handles: [HANDLE; 3]) -> io::Result<()> {
    if !distinct(&handles) { return Err(io::Error::other("invalid standard handles")); }
    for handle in handles {
        if flags(handle)? & HANDLE_FLAG_INHERIT == 0 { return Err(io::Error::other("expected inheritable handle")); }
        ok(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) })?;
        if flags(handle)? & HANDLE_FLAG_INHERIT != 0 { return Err(io::Error::other("seal not confirmed")); }
    }
    Ok(())
}
fn standard() -> [HANDLE; 3] {
    [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|id| unsafe { GetStdHandle(id) })
}
fn child_name() -> String {
    format!("{}::a1_private_synthetic_child", module_path!().split_once("::").unwrap().1)
}
fn trailing_arg() -> OsString { OsString::from(format!("{UNI}\\")) }
fn arguments() -> Vec<OsString> {
    // libtest accepts additional exact filters. This one matches no test,
    // but the private child validates the exact Unicode argument it received.
    let mut argv: Vec<_> = ["--exact", &child_name(), "--ignored", "--nocapture", "--test-threads=1"]
        .into_iter().map(OsString::from).collect();
    argv.push(trailing_arg());
    argv
}


fn fixture(pass: &str, witnesses: &[HANDLE], bad_exe: bool) -> io::Result<Spec> {
    let mut environment = super::super::Environment::new();
    environment.insert(MARK, OsString::from(pass));
    environment.insert("SORA_A1_UNICODE", trailing_arg());
    environment.insert("SORA_A1_WITNESSES", OsString::from(witnesses.iter()
        .map(|h| (*h as usize).to_string()).collect::<Vec<_>>().join(",")));
    environment.insert("SystemRoot", std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot"))?);
    let exe = std::env::current_exe()?;
    let cwd = exe.parent().ok_or_else(|| io::Error::other("no fixture directory"))?;
    let executable = if bad_exe {
        let missing = cwd.join("a1-missing-executable.invalid");
        if missing.try_exists()? { return Err(io::Error::other("unexpected negative fixture path")); }
        missing.into_os_string()
    } else { exe.as_os_str().to_owned() };
    Ok(Spec { executable, cwd: cwd.as_os_str().to_owned(), argv: arguments(), environment })
}

pub(in super::super) fn fake(handles: &[HANDLE; 3], witnesses: &[HANDLE], bad_exe: bool) -> io::Result<ObservedProcess> {
    create(&fixture("child", witnesses, bad_exe)?, handles, true)
}

pub(in super::super) fn fake_report(stderr: HANDLE, mode: &'static str) -> io::Result<Broker> {
    spawn_with_stderr(&fixture(mode, &[], false)?, stderr)
}
#[test]
#[ignore = "private synthetic child; exact invocation and synthetic marker required"]
fn a1_private_synthetic_child() {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args != arguments() { return; }
    let Ok(pass) = std::env::var(MARK) else { return; };
    match pass.as_str() {
        "child" => {
            let std = standard();
            let excluded = std::env::var("SORA_A1_WITNESSES").unwrap();
            assert_eq!(std::env::var_os("SORA_A1_UNICODE"), Some(trailing_arg()));
            for handle in excluded.split(',').filter(|s| !s.is_empty()) {
                let handle = handle.parse::<usize>().unwrap() as HANDLE;
                assert!(!flags(handle).is_ok_and(|flags| flags & HANDLE_FLAG_INHERIT != 0));
            }
            assert!(seal_all([std[0], std[0], std[2]]).is_err());
            seal_all(std).unwrap();
            assert!(std.iter().all(|h| flags(*h).unwrap() & HANDLE_FLAG_INHERIT == 0));
            println!("A1-SEALED");
            eprintln!("A1-DIAGNOSTIC");
            // The only writer for this synthetic EOF is controlled by the test.
            let mut ch = [0];
            assert_eq!(io::stdin().read(&mut ch).unwrap(), 0);
            run_grandchildren(std);
            println!("A1-STOPPED");
        }
        "raw-grandchild" => {
            let std = standard();
            assert!(std.iter().all(|h| flags(*h).is_ok_and(|f| f & HANDLE_FLAG_INHERIT != 0)));
            for handle in std::env::var("SORA_A1_WITNESSES").unwrap().split(',') {
                let handle = handle.parse::<usize>().unwrap() as HANDLE;
                assert!(!flags(handle).is_ok_and(|f| f & HANDLE_FLAG_INHERIT != 0));
            }
            println!("A1-RAW-SEPARATE");
        }
        "report-ok" | "report-no-seal" | "report-double-seal" => {
            use std::io::Write;
            // The harness prints to its stdout before this test. The parent
            // consumes that fixture-only prefix; product output has no harness.
            seal_all(standard()).unwrap();
            let mut out = io::stdout().lock();
            writeln!(out, "A1-WIRE-START").unwrap();
            if pass != "report-no-seal" {
                writeln!(out, "{}", std::str::from_utf8(SEALED).unwrap()).unwrap();
                if pass == "report-double-seal" {
                    writeln!(out, "{}", std::str::from_utf8(SEALED).unwrap()).unwrap();
                }
            }
            writeln!(out, "{}", std::str::from_utf8(super::super::READY).unwrap()).unwrap();
            writeln!(out, "[INFO] Window action pilot: on (Synthetic.App_0123456789abc)").unwrap();
            out.flush().unwrap();
            eprintln!("A1-REDIRECTED-DIAGNOSTIC");
            let mut ch = [0];
            assert_eq!(io::stdin().read(&mut ch).unwrap(), 0);
            // STOPPED is the last protocol line, followed by the harness footer.
            writeln!(out, "{}", std::str::from_utf8(super::super::STOPPED).unwrap()).unwrap();
        }
        "rust-grandchild" => println!("A1-STD-REPLICATED"),
        _ => {}
    }
}

fn run_grandchildren(sealed: [HANDLE; 3]) {
    let (input, writer) = pipe().unwrap();
    let (out_reader, output) = pipe().unwrap();
    let (err_reader, error) = pipe().unwrap();
    let copies = [input, output, error].each_ref().map(|h| duplicate(h.as_raw_handle(), true).unwrap());
    let handles = copies.each_ref().map(|h| h.as_raw_handle());
    let raw = create(&fixture("raw-grandchild", &sealed, false).unwrap(), &handles, false).unwrap();
    drop((copies, writer));
    assert_eq!(wait(raw.raw(), LIMIT_MS).unwrap(), Some(0));
    let mut flat = String::new();
    File::from(out_reader).read_to_string(&mut flat).unwrap();
    assert!(flat.contains("A1-RAW-SEPARATE"));
    drop(err_reader);
    // Deliberately forbidden in a real Broker. This is a positive control
    // against a private synthetic stdout pipe, not part of any live route.
    let mut rust = std::process::Command::new(std::env::current_exe().unwrap())
        .args(arguments()).env_clear().env(MARK, "rust-grandchild")
        .env("SystemRoot", std::env::var_os("SystemRoot").unwrap())
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_millis(LIMIT_MS.into());
    loop {
        if let Some(status) = rust.try_wait().unwrap() { assert!(status.success()); break; }
        if Instant::now() >= deadline {
            // This is the test's own known grandchild, not ObservedProcess Drop.
            let _ = rust.kill();
            panic!("synthetic Rust grandchild timed out");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

}
