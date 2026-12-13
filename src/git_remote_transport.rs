//! Bounded, credential-free HTTPS transport for the opt-in Git remote check.

use crate::git_remote_check::{MAX_OUTPUT, valid_https};
use crate::windows_broker_pipe::owned;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs, io,
    marker::PhantomData,
    mem::{size_of, size_of_val},
    os::windows::{ffi::OsStrExt, fs::MetadataExt, io::{AsRawHandle, OwnedHandle}},
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, GENERIC_READ, GENERIC_WRITE,
        GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_FAILED,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetDriveTypeW, OPEN_EXISTING, ReadFile,
    },
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Pipes::{CreatePipe, PeekNamedPipe},
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

const INSTALL_INVALID: &str = "GIT_INSTALL_INVALID";
const INSTALL_LINK: &str = "GIT_INSTALL_LINK";
const NOT_INSTALLED: &str = "GIT_NOT_INSTALLED";
const REMOTE_FAILED: &str = "REMOTE_READ_FAILED";
const OUTPUT_LIMIT: &str = "GIT_OUTPUT_LIMIT";
const DRIVE_FIXED: u32 = 3;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(10);

pub(crate) const OPTIONS: &[&str] = &[
    "-c", "core.fsmonitor=false", "-c", "core.hooksPath=NUL",
    "-c", "core.pager=cat", "-c", "diff.external=", "-c", "core.untrackedCache=false",
    "-c", "protocol.allow=never", "-c", "protocol.https.allow=always",
    "-c", "credential.helper=", "-c", "log.showSignature=false", "-c", "core.quotePath=false",
    "-c", "core.askPass=", "-c", "http.emptyAuth=false", "-c", "http.followRedirects=false",
    "--no-pager", "--literal-pathspecs",
];

/// Execute one fixed ls-remote request. Repository admission and the final
/// local identity check belong to `ReadRoots::git_remote_check_with`.
pub fn read_remote(upstream: &str, reference: &str) -> Result<Vec<u8>, &'static str> {
    if !valid_https(upstream) {
        return Err("HTTPS_UPSTREAM_REQUIRED");
    }
    if !reference.starts_with("refs/") || reference.contains('\0') {
        return Err("INVALID_REF");
    }
    read_with(upstream, reference, |key| std::env::var_os(key), run)
}

fn read_with(
    upstream: &str, reference: &str, env: impl Fn(&str) -> Option<OsString>,
    runner: impl FnOnce(&CommandSpec) -> Result<ProcessOutput, RunFailure>,
) -> Result<Vec<u8>, &'static str> {
    let install = discover(&env)?;
    ensure_neutral_directory(&install.directory)?;
    let command = build_command(&install, upstream, reference, env);
    read_output(&command, reference, runner)
}

fn read_output(
    command: &CommandSpec, reference: &str,
    runner: impl FnOnce(&CommandSpec) -> Result<ProcessOutput, RunFailure>,
) -> Result<Vec<u8>, &'static str> {
    let output = runner(command).map_err(RunFailure::code)?;
    if output.stdout.len() > MAX_OUTPUT {
        return Err(OUTPUT_LIMIT);
    }
    if output.exit_code != 0 {
        return Err(REMOTE_FAILED);
    }
    Ok(exact_ref_line(&output.stdout, reference))
}

fn exact_ref_line(output: &[u8], reference: &str) -> Vec<u8> {
    let mut matches = output.split(|&byte| byte == b'\n').filter_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let tab = line.iter().position(|&byte| byte == b'\t')?;
        (&line[tab + 1..] == reference.as_bytes()).then_some(line)
    });
    match (matches.next(), matches.next()) {
        (Some(line), None) => line.to_vec(),
        // The existing comparison handles a missing or ambiguous exact ref
        // after the repository has rechecked its local snapshots.
        _ => Vec::new(),
    }
}

#[derive(Debug)]
pub(crate) struct Install {
    pub(crate) directory: PathBuf,
    ceiling: PathBuf,
    launcher: PathBuf,
    helper_tree: PathBuf,
}

pub(crate) fn discover(env: impl Fn(&str) -> Option<OsString>) -> Result<Install, &'static str> {
    for key in ["ProgramFiles", "ProgramW6432"] {
        let Some(root) = env(key).and_then(|value| local_root(Path::new(&value))) else { continue };
        if !existing_directory_path(&root)? {
            continue;
        }
        let directory = root.join("Git");
        let cmd = directory.join("cmd");
        let launcher = cmd.join("git.exe");
        if !directory_exists(&directory)? || !directory_exists(&cmd)? || !file_exists(&launcher)? {
            continue;
        }

        // A present ucrt64 tree wins. An invalid chosen tree fails closed.
        let mut helper_tree = directory.join("ucrt64");
        if !directory_exists(&helper_tree)? {
            helper_tree = directory.join("mingw64");
            if !directory_exists(&helper_tree)? {
                return Err(INSTALL_INVALID);
            }
        }
        let bin = helper_tree.join("bin");
        let libexec = helper_tree.join("libexec");
        let git_core = libexec.join("git-core");
        if !directory_exists(&bin)? || !file_exists(&bin.join("git.exe"))?
            || !directory_exists(&libexec)? || !directory_exists(&git_core)?
            || !file_exists(&git_core.join("git-remote-https.exe"))?
        {
            return Err(INSTALL_INVALID);
        }
        // The Git for Windows launcher may add these installation directories
        // to its descendants' PATH. Inspect present components before launch.
        directory_exists(&directory.join("bin"))?;
        for parent in ["usr", "mingw"] {
            let parent = directory.join(parent);
            if directory_exists(&parent)? {
                directory_exists(&parent.join("bin"))?;
            }
        }
        return Ok(Install { directory, ceiling: root, launcher, helper_tree });
    }
    Err(NOT_INSTALLED)
}

fn local_root(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else { return None };
    let Prefix::Disk(drive) = prefix.kind() else { return None };
    if components.next()? != Component::RootDir {
        return None;
    }
    // Reject DOS path aliases and separators meaningful to PATH/ceiling lists.
    let root_wide = [drive as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: this is a NUL-terminated absolute DOS drive root.
    if unsafe { GetDriveTypeW(root_wide.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    let mut root = PathBuf::from(format!("{}:\\", char::from(drive)));
    for component in components {
        let Component::Normal(name) = component else { return None };
        let name = name.to_str()?;
        if name.ends_with(['.', ' ']) || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, ';' | ':' | '"' | '<' | '>' | '|' | '?' | '*')
        }) {
            return None;
        }
        root.push(name);
    }
    Some(root)
}

fn existing_directory_path(path: &Path) -> Result<bool, &'static str> {
    let mut components: Vec<_> = path.ancestors().filter(|part| !part.as_os_str().is_empty()).collect();
    components.reverse();
    for directory in components {
        if !directory_exists(directory)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(INSTALL_INVALID),
    }
}

fn checked_entry(path: &Path, kind: impl FnOnce(&fs::Metadata) -> bool) -> Result<bool, &'static str> {
    let Some(info) = metadata(path)? else { return Ok(false) };
    if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(INSTALL_LINK);
    }
    if !kind(&info) {
        return Err(INSTALL_INVALID);
    }
    Ok(true)
}

fn directory_exists(path: &Path) -> Result<bool, &'static str> {
    checked_entry(path, fs::Metadata::is_dir)
}

fn file_exists(path: &Path) -> Result<bool, &'static str> {
    checked_entry(path, fs::Metadata::is_file)
}

pub(crate) fn ensure_neutral_directory(directory: &Path) -> Result<(), &'static str> {
    // HEAD is required even when a bare repository delegates refs and
    // objects to a commondir. Inspect markers without opening their contents.
    for marker in [".git", "HEAD"] {
        if metadata(&directory.join(marker))?.is_some() {
            return Err(INSTALL_INVALID);
        }
    }
    Ok(())
}

pub(crate) struct CommandSpec {
    pub(crate) executable: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) argv: Vec<OsString>,
    pub(crate) environment: BTreeMap<&'static str, OsString>,
}

fn build_command(
    install: &Install, upstream: &str, reference: &str, env: impl Fn(&str) -> Option<OsString>,
) -> CommandSpec {
    let argv = OPTIONS.iter().copied().chain(["ls-remote", "--refs", upstream, reference])
        .map(OsString::from).collect();
    base_command(install, argv, env)
}

pub(crate) fn base_command(
    install: &Install, argv: Vec<OsString>, env: impl Fn(&str) -> Option<OsString>,
) -> CommandSpec {
    let mut environment: BTreeMap<_, _> = ["SystemRoot", "TEMP", "TMP"].into_iter()
        .filter_map(|key| env(key).map(|value| (key, value))).collect();
    environment.extend([
        ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "NUL"),
        ("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_ASKPASS", ""), ("SSH_ASKPASS", ""), ("GIT_PAGER", "cat"), ("PAGER", "cat"), ("LANG", "C"),
    ].map(|(key, value)| (key, OsString::from(value))));
    let mut path = install.directory.join("cmd").into_os_string();
    path.push(";");
    path.push(install.helper_tree.join("bin"));
    environment.insert("PATH", path);
    environment.insert("GIT_EXEC_PATH", install.helper_tree.join("libexec").join("git-core").into_os_string());
    environment.insert("GIT_CEILING_DIRECTORIES", install.ceiling.as_os_str().to_owned());
    CommandSpec { executable: install.launcher.clone(), cwd: install.directory.clone(), argv, environment }
}

pub(crate) struct ProcessOutput {
    pub(crate) exit_code: u32,
    pub(crate) stdout: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum RunFailure {
    Launch(&'static str, u32),
    Output(&'static str, u32),
    Limit,
    Timeout,
}

impl RunFailure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Launch(_, _) => "GIT_LAUNCH_FAILED",
            Self::Output(_, _) => "GIT_OUTPUT_FAILED",
            Self::Limit => OUTPUT_LIMIT,
            Self::Timeout => "GIT_TIMEOUT",
        }
    }
}

impl std::fmt::Display for RunFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Launch(operation, code) | Self::Output(operation, code) => {
                write!(formatter, "{operation}: {}", io::Error::from_raw_os_error(*code as i32))
            }
            Self::Limit => formatter.write_str(OUTPUT_LIMIT),
            Self::Timeout => formatter.write_str("GIT_TIMEOUT"),
        }
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

pub(crate) fn command_line(executable: &OsStr, argv: &[OsString]) -> Vec<u16> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut line: Vec<_> = [QUOTE].into_iter().chain(executable.encode_wide()).chain([QUOTE]).collect();
    for argument in argv {
        line.extend([b' ' as u16, QUOTE]);
        let mut slashes = 0;
        for unit in argument.encode_wide() {
            if unit == SLASH {
                slashes += 1;
                continue;
            }
            // Apply the Windows argv quoting rules to preserve the URL as one argument.
            let escapes = if unit == QUOTE { slashes * 2 + 1 } else { slashes };
            line.extend(std::iter::repeat_n(SLASH, escapes));
            line.push(unit);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n(SLASH, slashes * 2));
        line.push(QUOTE);
    }
    line.push(0);
    line
}

fn environment_block(environment: &BTreeMap<&str, OsString>) -> Vec<u16> {
    let mut block = Vec::new();
    for (key, value) in environment {
        block.extend(key.encode_utf16().chain([b'=' as u16]).chain(value.encode_wide()).chain([0]));
    }
    block.push(0);
    block
}

fn last_error() -> u32 {
    // SAFETY: retrieval from the calling thread after a Win32 failure.
    unsafe { GetLastError() }
}

fn launch_ok(result: i32, operation: &'static str) -> Result<(), RunFailure> {
    if result == 0 { Err(RunFailure::Launch(operation, last_error())) } else { Ok(()) }
}

fn launch_handle(handle: HANDLE, operation: &'static str) -> Result<OwnedHandle, RunFailure> {
    owned(handle).map_err(|code| RunFailure::Launch(operation, code))
}

pub(crate) fn open_null(access: u32) -> Result<OwnedHandle, RunFailure> {
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: fixed NUL-terminated device name and initialized security attributes.
    let handle = unsafe {
        CreateFileW(windows_sys::w!("NUL"), access, FILE_SHARE_READ | FILE_SHARE_WRITE,
            &security, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut())
    };
    launch_handle(handle, "CreateFileW(NUL)")
}

fn stdout_pipe() -> Result<(OwnedHandle, OwnedHandle), RunFailure> {
    let (mut reader, mut writer) = (null_mut(), null_mut());
    // SAFETY: writable output pointers; null attributes leave both handles non-inheritable.
    launch_ok(unsafe { CreatePipe(&mut reader, &mut writer, null(), 0) }, "CreatePipe")?;
    let reader = launch_handle(reader, "CreatePipe(reader)")?;
    let writer = launch_handle(writer, "CreatePipe(writer)")?;
    // SAFETY: only this live writer is eligible for the child's handle list.
    launch_ok(unsafe {
        SetHandleInformation(writer.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
    }, "SetHandleInformation")?;
    Ok((reader, writer))
}

pub(crate) fn kill_on_close_job() -> Result<OwnedHandle, RunFailure> {
    // SAFETY: null name creates a private job and null attributes prevent inheritance.
    let job = launch_handle(unsafe { CreateJobObjectW(null(), null()) }, "CreateJobObjectW")?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the live job, information class and initialized structure match.
    launch_ok(unsafe {
        SetInformationJobObject(job.as_raw_handle(), JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), size_of_val(&limits) as u32)
    }, "SetInformationJobObject")?;
    Ok(job)
}

#[repr(align(16))]
struct AttributeStorage { _bytes: [u8; 16] }

struct Attributes<'a> {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<AttributeStorage>,
    _handles: PhantomData<&'a [HANDLE; 3]>,
}

impl<'a> Attributes<'a> {
    fn new(handles: &'a [HANDLE; 3]) -> Result<Self, RunFailure> {
        let mut size = 0;
        // SAFETY: passing null queries the allocation size without writing any list.
        let probe = unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        let error = last_error();
        if probe != 0 || error != ERROR_INSUFFICIENT_BUFFER || size == 0 {
            return Err(RunFailure::Launch("InitializeProcThreadAttributeList(size)", error));
        }
        let mut storage: Vec<_> = (0..size.div_ceil(size_of::<AttributeStorage>()))
            .map(|_| AttributeStorage { _bytes: [0; 16] }).collect();
        let list = storage.as_mut_ptr().cast();
        // SAFETY: storage is aligned and at least as large as the queried size.
        launch_ok(unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) },
            "InitializeProcThreadAttributeList")?;
        let attributes = Self { list, _storage: storage, _handles: PhantomData };
        // SAFETY: the caller keeps the handle array live until the attributes are dropped.
        launch_ok(unsafe {
            UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(), size_of_val(handles), null_mut(), null())
        }, "UpdateProcThreadAttribute")?;
        Ok(attributes)
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialized successfully and its storage is still live.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

/// Git never inherits a console. The supervised tunnel client shares its
/// launcher's console so Windows delivers the Owner's original Ctrl+C.
pub(crate) fn create_suspended(command: &CommandSpec, handles: &[HANDLE; 3], share_console: bool)
    -> Result<(OwnedHandle, OwnedHandle), RunFailure>
{
    let attrs = Attributes::new(handles)?;
    let startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: handles[0],
            hStdOutput: handles[1],
            hStdError: handles[2],
            ..Default::default()
        },
        lpAttributeList: attrs.list,
    };
    let executable = wide(command.executable.as_os_str());
    let cwd = wide(command.cwd.as_os_str());
    let mut line = command_line(command.executable.as_os_str(), &command.argv);
    let environment = environment_block(&command.environment);
    let mut info = PROCESS_INFORMATION::default();
    let console = if share_console { 0 } else { CREATE_NO_WINDOW };
    // SAFETY: initialized buffers and the explicit inherited handles live through this call.
    launch_ok(unsafe {
        CreateProcessW(executable.as_ptr(), line.as_mut_ptr(), null(), null(), 1,
            console | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(), cwd.as_ptr(), &startup.StartupInfo, &mut info)
    }, "CreateProcessW")?;
    Ok((launch_handle(info.hProcess, "CreateProcessW(process)")?,
        launch_handle(info.hThread, "CreateProcessW(thread)")?))
}

fn run(command: &CommandSpec) -> Result<ProcessOutput, RunFailure> {
    run_with(command, Instant::now() + TIMEOUT, None).map(|(output, _)| output)
}

/// When paged, drain the whole stream but retain only the specified window.
pub(crate) fn run_with(
    command: &CommandSpec, deadline: Instant, page: Option<(usize, usize)>,
) -> Result<(ProcessOutput, usize), RunFailure> {
    let job = kill_on_close_job()?;
    let stdin = open_null(GENERIC_READ)?;
    let stderr = open_null(GENERIC_WRITE)?;
    let (reader, writer) = stdout_pipe()?;
    if Instant::now() >= deadline {
        return Err(RunFailure::Timeout);
    }
    let inherited = [stdin.as_raw_handle(), writer.as_raw_handle(), stderr.as_raw_handle()];
    let (process, primary) = create_suspended(command, &inherited, false)?;
    drop((stdin, stderr, writer));
    // SAFETY: these are the live private job and the still-suspended process it will contain.
    let assigned = unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) };
    if let Err(error) = launch_ok(assigned, "AssignProcessToJobObject") {
        // SAFETY: we own the suspended process and no child code has run.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(error);
    }
    let result = if Instant::now() >= deadline {
        Err(RunFailure::Timeout)
    } else {
        // SAFETY: this is the primary thread, still suspended and confined to our job.
        if unsafe { ResumeThread(primary.as_raw_handle()) } != 1 {
            Err(RunFailure::Launch("ResumeThread", last_error()))
        } else {
            collect(process.as_raw_handle(), reader.as_raw_handle(), deadline, page)
        }
    };
    if result.is_err() {
        // SAFETY: we own the job. Closing it also kills every remaining member.
        unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
    }
    result
}

fn collect(
    process: HANDLE, pipe: HANDLE, deadline: Instant, page: Option<(usize, usize)>,
) -> Result<(ProcessOutput, usize), RunFailure> {
    let mut stdout = Vec::new();
    let mut total = 0usize;
    let mut buffer = [0; 8192];
    let mut eof = false;
    loop {
        if Instant::now() >= deadline {
            return Err(RunFailure::Timeout);
        }
        if !eof {
            let mut available = 0;
            // SAFETY: this live pipe has a sole reader and a writable availability count.
            let peek = unsafe { PeekNamedPipe(pipe, null_mut(), 0, null_mut(), &mut available, null_mut()) };
            if peek == 0 {
                let error = last_error();
                if error != ERROR_BROKEN_PIPE {
                    return Err(RunFailure::Output("PeekNamedPipe", error));
                }
                eof = true;
            } else if available != 0 {
                if page.is_none() && available as usize > MAX_OUTPUT - stdout.len() {
                    return Err(RunFailure::Limit);
                }
                let size = (available as usize).min(buffer.len()) as u32;
                let mut read = 0;
                // SAFETY: this sole reader requests only bytes already buffered in the pipe.
                if unsafe { ReadFile(pipe, buffer.as_mut_ptr(), size, &mut read, null_mut()) } == 0 {
                    return Err(RunFailure::Output("ReadFile", last_error()));
                }
                let end = total.checked_add(read as usize).ok_or(RunFailure::Limit)?;
                if let Some((offset, count)) = page {
                    let first = total.max(offset);
                    let last = end.min(offset.saturating_add(count));
                    if first < last {
                        stdout.extend_from_slice(&buffer[first - total..last - total]);
                    }
                } else {
                    stdout.extend_from_slice(&buffer[..read as usize]);
                }
                total = end;
                continue;
            }
        }
        if eof {
            // SAFETY: process is live, and the zero timeout only observes its signal state.
            match unsafe { WaitForSingleObject(process, 0) } {
                WAIT_OBJECT_0 => {
                    let mut exit_code = 0;
                    // SAFETY: the process has terminated and the exit-code pointer is writable.
                    if unsafe { GetExitCodeProcess(process, &mut exit_code) } == 0 {
                        return Err(RunFailure::Output("GetExitCodeProcess", last_error()));
                    }
                    return Ok((ProcessOutput { exit_code, stdout }, total));
                }
                WAIT_TIMEOUT => {}
                WAIT_FAILED => return Err(RunFailure::Output("WaitForSingleObject", last_error())),
                other => return Err(RunFailure::Output("WaitForSingleObject(result)", other)),
            }
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_remote_check::GitRemoteCheck;
    use std::{cell::Cell, time::{SystemTime, UNIX_EPOCH}};

    const URL: &str = "https://example.invalid/project.git";
    const REF: &str = "refs/heads/main";
    const SHA: &str = "0123456789012345678901234567890123456789";

    fn install(layout: &str) -> Install {
        let ceiling = PathBuf::from(r"C:\Program Files");
        let directory = ceiling.join("Git");
        Install {
            launcher: directory.join("cmd").join("git.exe"), helper_tree: directory.join(layout),
            directory, ceiling,
        }
    }

    #[test]
    fn command_passes_only_fixed_arguments_and_allowlisted_environment() {
        for layout in ["ucrt64", "mingw64"] {
            let install = install(layout);
            let command = build_command(&install, URL, REF, |key| Some(OsString::from(format!("ambient-{key}"))));
            assert_eq!(command.executable, PathBuf::from(r"C:\Program Files\Git\cmd\git.exe"));
            assert_eq!(command.cwd, PathBuf::from(r"C:\Program Files\Git"));
            assert_eq!(command.argv, [
                "-c", "core.fsmonitor=false", "-c", "core.hooksPath=NUL", "-c", "core.pager=cat",
                "-c", "diff.external=", "-c", "core.untrackedCache=false", "-c", "protocol.allow=never",
                "-c", "protocol.https.allow=always", "-c", "credential.helper=", "-c", "log.showSignature=false",
                "-c", "core.quotePath=false", "-c", "core.askPass=", "-c", "http.emptyAuth=false",
                "-c", "http.followRedirects=false", "--no-pager", "--literal-pathspecs",
                "ls-remote", "--refs", URL, REF,
            ].map(OsString::from));
            let mut expected = BTreeMap::from([
                ("SystemRoot", "ambient-SystemRoot"), ("TEMP", "ambient-TEMP"), ("TMP", "ambient-TMP"),
                ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "NUL"), ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_OPTIONAL_LOCKS", "0"), ("GIT_ASKPASS", ""), ("SSH_ASKPASS", ""),
                ("GIT_PAGER", "cat"), ("PAGER", "cat"), ("LANG", "C"),
                ("GIT_CEILING_DIRECTORIES", r"C:\Program Files"),
            ].map(|(key, value)| (key, OsString::from(value))));
            expected.insert("PATH", OsString::from(format!(r"C:\Program Files\Git\cmd;C:\Program Files\Git\{layout}\bin")));
            expected.insert("GIT_EXEC_PATH", OsString::from(format!(r"C:\Program Files\Git\{layout}\libexec\git-core")));
            assert_eq!(command.environment, expected);
            for key in ["HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA", "NETRC"] {
                assert!(!command.environment.contains_key(key));
                let sentinel = OsString::from(format!("ambient-{key}"));
                assert!(!command.environment.values().any(|value| value == &sentinel));
            }
        }
    }

    #[test]
    fn windows_command_line_preserves_quote_inside_one_argument() {
        let executable = OsStr::new(r"C:\Program Files\Git\cmd\git.exe");
        let line = command_line(executable, &[OsString::from("https://example.invalid/a\"b")]);
        assert_eq!(line, String::from(r#""C:\Program Files\Git\cmd\git.exe" "https://example.invalid/a\"b""#)
            .encode_utf16().chain([0]).collect::<Vec<_>>());
    }

    #[test]
    fn one_exact_line_reaches_compare_even_with_a_non_utf8_tail_match() {
        let config = format!("branch.main.remote\norigin\0remote.origin.url\n{URL}\0");
        let check = GitRemoteCheck::prepare("main", "main", config.as_bytes()).unwrap();
        let command = build_command(&install("ucrt64"), URL, REF, |_| None);
        let exact = format!("{SHA}\t{REF}\r\n");
        let tail = [format!("{SHA}\trefs/tags/").as_bytes(), b"\xff/refs/heads/main\n"].concat();
        let compare = |stdout| {
            let bytes = read_output(&command, REF, |_| Ok(ProcessOutput { exit_code: 0, stdout })).unwrap();
            check.compare(SHA.as_bytes(), &bytes)
        };
        let good = compare([tail.as_slice(), exact.as_bytes()].concat()).unwrap();
        assert_eq!(good, serde_json::json!({"local_sha":SHA,"remote_sha":SHA,"matches":true}));
        assert_eq!(compare(tail), Err("REMOTE_REF_AMBIGUOUS"));
        assert_eq!(compare(exact.repeat(2).into_bytes()), Err("REMOTE_REF_AMBIGUOUS"));
        assert_eq!(compare(format!("bad\t{REF}\n").into_bytes()), Err("REMOTE_REF_AMBIGUOUS"));
    }

    #[test]
    fn raw_output_limit_and_runner_failures_are_terminal() {
        let command = build_command(&install("ucrt64"), URL, REF, |_| None);
        let calls = Cell::new(0);
        let run = |result| read_output(&command, REF, |_| {
            calls.set(calls.get() + 1);
            result
        });
        let ok = |stdout| Ok(ProcessOutput { exit_code: 0, stdout });
        let mut at_limit = format!("{SHA}\t{REF}\n").into_bytes();
        at_limit.resize(MAX_OUTPUT, b'x');
        assert_eq!(run(ok(at_limit)).unwrap(), format!("{SHA}\t{REF}").into_bytes());
        assert_eq!(run(ok(vec![b'x'; MAX_OUTPUT + 1])), Err(OUTPUT_LIMIT));
        assert_eq!(run(Ok(ProcessOutput { exit_code: 128, stdout: b"private detail".to_vec() })), Err(REMOTE_FAILED));
        assert_eq!(run(Err(RunFailure::Timeout)), Err("GIT_TIMEOUT"));
        assert_eq!(run(Err(RunFailure::Limit)), Err(OUTPUT_LIMIT));
        assert_eq!(run(Err(RunFailure::Launch("test", 5))), Err("GIT_LAUNCH_FAILED"));
        assert_eq!(run(Err(RunFailure::Output("test", 5))), Err("GIT_OUTPUT_FAILED"));
        assert_eq!(calls.get(), 7);
    }

    fn fixture() -> PathBuf {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        assert!(existing_directory_path(&target).unwrap());
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let fixture = target.join(format!("git-remote-transport-{}-{time}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        fixture
    }

    fn launcher(program_files: &Path) -> PathBuf {
        let install = program_files.join("Git");
        fs::create_dir_all(install.join("cmd")).unwrap();
        fs::write(install.join("cmd/git.exe"), []).unwrap();
        install
    }

    fn layout(install: &Path, name: &str, with_https_helper: bool) {
        let tree = install.join(name);
        fs::create_dir_all(tree.join("libexec/git-core")).unwrap();
        fs::create_dir(tree.join("bin")).unwrap();
        fs::write(tree.join("bin/git.exe"), []).unwrap();
        if with_https_helper {
            fs::write(tree.join("libexec/git-core/git-remote-https.exe"), []).unwrap();
        }
    }

    fn locate_at(program_files: &Path) -> Result<Install, &'static str> {
        discover(|key| (key == "ProgramFiles").then(|| program_files.as_os_str().to_owned()))
    }

    #[test]
    #[ignore = "requires native Windows Git install discovery in target fixtures"]
    fn native_discovery_prefers_ucrt64_and_validates_the_selected_tree() {
        let fixture = fixture();
        assert_eq!(locate_at(&fixture).unwrap_err(), NOT_INSTALLED);
        assert_eq!(discover(|key| (key == "PATH").then(|| fixture.as_os_str().to_owned())).unwrap_err(), NOT_INSTALLED);
        let mingw_parent = fixture.join("legacy Program Files");
        let mingw = launcher(&mingw_parent);
        layout(&mingw, "mingw64", true);
        let ucrt_parent = fixture.join("modern Program Files");
        let ucrt = launcher(&ucrt_parent);
        layout(&ucrt, "ucrt64", true);
        for (parent, install, name) in [(&mingw_parent, &mingw, "mingw64"), (&ucrt_parent, &ucrt, "ucrt64")] {
            let found = locate_at(parent).unwrap();
            assert_eq!(found.directory, *install);
            assert_eq!(found.launcher, install.join("cmd/git.exe"));
            assert_eq!(found.helper_tree, install.join(name));
            assert_eq!(build_command(&found, URL, REF, |_| Some("ignored".into())).environment["GIT_CEILING_DIRECTORIES"],
                parent.as_os_str());
        }
        let search = |key: &str| match key {
            "ProgramFiles" => Some(mingw_parent.as_os_str().to_owned()),
            "ProgramW6432" => Some(ucrt_parent.as_os_str().to_owned()),
            _ => None,
        };
        assert_eq!(discover(search).unwrap().directory, mingw);
        let fallback = discover(|key| match key {
            "ProgramFiles" => Some(fixture.join("missing").into_os_string()),
            _ => search(key),
        }).unwrap();
        assert_eq!(fallback.directory, ucrt);
        layout(&ucrt, "mingw64", true);
        assert_eq!(locate_at(&ucrt_parent).unwrap().helper_tree, ucrt.join("ucrt64"));
        let invalid_parent = fixture.join("invalid");
        let invalid = launcher(&invalid_parent);
        assert_eq!(locate_at(&invalid_parent).unwrap_err(), INSTALL_INVALID);
        layout(&invalid, "ucrt64", false);
        layout(&invalid, "mingw64", true);
        assert_eq!(locate_at(&invalid_parent).unwrap_err(), INSTALL_INVALID);
    }

    fn junction(link: &Path, target: &Path) -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
            System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_MOUNT_POINT},
        };

        let directory = fs::OpenOptions::new().access_mode(GENERIC_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(link)?;
        let print: Vec<_> = target.as_os_str().encode_wide().collect();
        let substitute: Vec<_> = r"\??\".encode_utf16().chain(print.iter().copied()).collect();
        let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
        let print_len = u16::try_from(print.len() * 2).unwrap();
        let print_offset = substitute_len + 2;
        let data_len = 8 + print_offset + print_len + 2;
        let mut buffer = Vec::new();
        buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        for field in [data_len, 0, 0, substitute_len, print_offset, print_len] {
            buffer.extend(field.to_le_bytes());
        }
        for unit in substitute.into_iter().chain([0]).chain(print).chain([0]) {
            buffer.extend(unit.to_le_bytes());
        }
        let mut returned = 0;
        // SAFETY: the fixture handle, initialized mount-point record and output count stay live.
        if unsafe {
            DeviceIoControl(directory.as_raw_handle(), FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr().cast(), buffer.len() as u32, null_mut(), 0, &mut returned, null_mut())
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a native Windows junction under target"]
    fn native_discovery_rejects_junctions_in_launcher_and_helper_paths() {
        let fixture = fixture();
        let real_parent = fixture.join("real");
        let install = launcher(&real_parent);
        layout(&install, "ucrt64", true);
        let linked_parent = fixture.join("linked");
        fs::create_dir(&linked_parent).unwrap();
        junction(&linked_parent, &real_parent).unwrap();
        assert_eq!(locate_at(&linked_parent).unwrap_err(), INSTALL_LINK);

        let other_parent = fixture.join("other");
        let other = launcher(&other_parent);
        let helper_tree = other.join("ucrt64");
        let helper_bin = helper_tree.join("bin");
        fs::create_dir_all(&helper_bin).unwrap();
        junction(&helper_bin, &install.join("ucrt64/bin")).unwrap();
        assert_eq!(locate_at(&other_parent).unwrap_err(), INSTALL_LINK);
    }

    fn bare_fixture(path: &Path) {
        fs::create_dir_all(path.join("refs/heads")).unwrap();
        fs::create_dir_all(path.join("refs/tags")).unwrap();
        fs::create_dir_all(path.join("objects/info")).unwrap();
        fs::create_dir_all(path.join("objects/pack")).unwrap();
        fs::write(path.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
        fs::write(path.join("config"), b"[core]\nrepositoryformatversion = 0\nbare = true\n").unwrap();
    }

    #[test]
    #[ignore = "requires native Windows Git installation fixtures under target"]
    fn native_repository_markers_refuse_launch_in_the_working_directory() {
        let fixture = fixture();
        for name in ["gitfile", "git-directory", "bare"] {
            let root = fixture.join(name);
            let install = launcher(&root);
            layout(&install, "ucrt64", true);
            match name {
                "gitfile" => fs::write(install.join(".git"), b"gitdir: other\n").unwrap(),
                "git-directory" => fs::create_dir(install.join(".git")).unwrap(),
                _ => bare_fixture(&install),
            }
            let calls = Cell::new(0);
            let result = read_with(URL, REF, |key| (key == "ProgramFiles").then(|| root.as_os_str().to_owned()), |_| {
                calls.set(calls.get() + 1);
                Ok(ProcessOutput { exit_code: 0, stdout: Vec::new() })
            });
            assert_eq!(result, Err(INSTALL_INVALID));
            assert_eq!(calls.get(), 0);
        }
    }

    #[test]
    #[ignore = "starts the installed Git once, locally against a denied file URL"]
    fn native_git_refuses_file_protocol_in_the_real_transport() {
        let fixture = fixture();
        let repo = fixture.join("fixture.git");
        bare_fixture(&repo);
        let url = format!("file:///{}", repo.to_str().unwrap().replace('\\', "/"));
        let calls = Cell::new(0);
        let actual = read_with(&url, REF, |key| match key {
            "TEMP" | "TMP" => Some(fixture.as_os_str().to_owned()),
            _ => std::env::var_os(key),
        }, |command| {
            calls.set(calls.get() + 1);
            let output = run(command).unwrap_or_else(|error| panic!("native Git: {error}"));
            assert_eq!(output.exit_code, 128);
            assert!(output.stdout.is_empty());
            Ok(output)
        });
        assert_eq!(actual, Err(REMOTE_FAILED), "installed Git discovery or invocation failed");
        assert_eq!(calls.get(), 1);
    }
}
