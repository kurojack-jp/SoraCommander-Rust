//! The three child stdio handles are inheritable between `prepare` and `seal_parent_handles`.
//! A concurrent `bInheritHandles=TRUE` spawn can inherit them. Account for this in B6.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    marker::PhantomData,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, IntoRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA, GENERIC_READ,
        GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_FAILED,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND, ReadFile,
    },
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_HANDLES,
            JobObjectBasicAccountingInformation, JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Pipes::{CreateNamedPipeW, CreatePipe, GetNamedPipeClientProcessId, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_TYPE_BYTE, PIPE_WAIT, PeekNamedPipe},
        Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcessId, GetExitCodeProcess,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
            PROCESS_NAME_NATIVE, QueryFullProcessImageNameW,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

use crate::{
    broker_link::DeadlineConnection,
    owner_storage::native_final_name,
    windows_broker_pipe::{PIPE_GATE, WindowsPipeConnection, owned},
};

use super::{Child, Duration, InputOutcome, Instant, InteractiveLaunch, LaunchCommand, OperationError, PipeRead, SessionId, Spawner, Stream};
use super::supervisor::wait_for_terminal;

const CHILD_ENV_KEYS: &[&str] = &[
    "SYSTEMROOT", "WINDIR", "PATH", "PATHEXT", "COMSPEC", "TEMP", "TMP",
    "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA",
    "PROGRAMDATA", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROCESSOR_ARCHITECTURE",
    "LANG", "LC_ALL", "PYTHONUTF8", "PYTHONIOENCODING",
    "GIT_CONFIG_NOSYSTEM", "HOME", "XDG_CONFIG_HOME",
];

pub(super) fn new_session_id() -> Result<SessionId, OperationError> {
    let mut bytes = [0; 24];
    // SAFETY: the system-preferred RNG takes no provider and can write the full array.
    let status = unsafe {
        BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status == 0 {
        Ok(SessionId(bytes))
    } else {
        Err(OperationError::new("BCryptGenRandom"))
    }
}

#[cfg(test)]
pub(super) const FIXTURE_ENV: &str = "SORA_RUST_B4_FIXTURE";

#[derive(Default)]
pub(super) struct WindowsSpawner {
    #[cfg(test)]
    pub(super) fixture: Option<OsString>,
}

impl Spawner for WindowsSpawner {
    fn prepare(&self, command: &LaunchCommand) -> Result<Box<dyn Child>, OperationError> {
        self.prepare_at(command, command.executable(), command.cwd(), None)
    }

    fn prepare_interactive(
        &self, command: &LaunchCommand, launch: &InteractiveLaunch,
    ) -> Result<Box<dyn Child>, OperationError> {
        // An embedded manifest requires the DOS application path. Keep the
        // fixed-volume cwd and verify the suspended image against the pinned file.
        let (application, cwd) = launch.spawn_paths();
        let expected_image = launch.python.0._handles.last().and_then(native_final_name)
            .ok_or_else(|| OperationError::new("ImageExpectedNameUnavailable"))?;
        self.prepare_at(command, application, cwd, Some(expected_image))
    }
}

impl WindowsSpawner {
    pub(super) fn prepare_at(
        &self, command: &LaunchCommand, application: &str, cwd: &str, expected_image: Option<Vec<u16>>,
    ) -> Result<Box<dyn Child>, OperationError> {
        #[cfg(test)]
        let synthetic_argv = (self.fixture.as_deref() == Some(std::ffi::OsStr::new("repl-stdin")))
            .then(|| super::tests::native_tests::FIXTURE_ARGS.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
        #[cfg(test)]
        let argv = synthetic_argv.as_deref().unwrap_or(command.argv());
        #[cfg(not(test))]
        let argv = command.argv();
        let line = command_line(command.executable(), argv);
        if line.len() > 32_767 {
            return Err(OperationError::new("CommandLineTooLong"));
        }
        // Only an explicit application is launched. Batch files need an interpreter.
        let extension = command.executable.rsplit('.').next().unwrap_or_default();
        if extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd") {
            return Err(OperationError::new("BatchInterpreterRequired"));
        }
        let environment = child_environment(std::env::vars_os());
        #[cfg(test)]
        let mut environment = environment;
        #[cfg(test)]
        if let Some(value) = &self.fixture {
            environment.insert(FIXTURE_ENV.to_owned(), value.clone());
        }
        let environment = environment_block(environment);
        let job = create_job()?;
        let (stdin, stdin_writer) = if command.interactive() {
            let (reader, writer) = make_stdin_pipe()?;
            (reader, Some(writer))
        } else {
            (open_nul()?, None)
        };
        let (stdout, stdout_writer) = make_pipe()?;
        let (stderr, stderr_writer) = make_pipe()?;
        Ok(Box::new(WindowsChild {
            job: Some(job), stdin: Some(stdin), stdin_writer, stdout: Some(stdout), stderr: Some(stderr),
            stdout_writer: Some(stdout_writer), stderr_writer: Some(stderr_writer),
            process: None, primary: None, assigned: false, pid: 0,
            application: application.encode_utf16().chain([0]).collect(),
            cwd: cwd.encode_utf16().chain([0]).collect(),
            expected_image, line, environment,
        }))
    }
}

pub(super) fn child_environment(
    entries: impl IntoIterator<Item = (OsString, OsString)>,
) -> BTreeMap<String, OsString> {
    entries.into_iter().filter_map(|(key, value)| {
        let key = key.to_str()?.to_ascii_uppercase();
        CHILD_ENV_KEYS.contains(&key.as_str()).then_some((key, value))
    }).collect()
}

fn environment_block(entries: BTreeMap<String, OsString>) -> Vec<u16> {
    let mut block = Vec::new();
    for (key, value) in entries {
        block.extend(key.encode_utf16().chain(['=' as u16]).chain(value.encode_wide()).chain([0]));
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Always quote, using the special argv[0] grammar for the validated path.
/// For later arguments, double backslashes at a closing quote and double
/// plus one at an embedded quote, leaving other backslashes literal.
pub(super) fn command_line(executable: &str, argv: &[String]) -> Vec<u16> {
    let mut line = String::from("\"");
    line.push_str(executable);
    line.push('"');
    for argument in argv {
        line.push_str(" \"");
        let mut slashes = 0;
        for ch in argument.chars() {
            if ch == '\\' {
                slashes += 1;
                continue;
            }
            let escaped = if ch == '"' { slashes * 2 + 1 } else { slashes };
            line.extend(std::iter::repeat_n('\\', escaped));
            line.push(ch);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n('\\', slashes * 2));
        line.push('"');
    }
    line.encode_utf16().chain([0]).collect()
}

struct WindowsChild {
    job: Option<OwnedHandle>,
    stdin: Option<OwnedHandle>,
    stdin_writer: Option<OwnedHandle>,
    stdout: Option<OwnedHandle>,
    stderr: Option<OwnedHandle>,
    stdout_writer: Option<OwnedHandle>,
    stderr_writer: Option<OwnedHandle>,
    process: Option<OwnedHandle>,
    primary: Option<OwnedHandle>,
    assigned: bool,
    pid: u32,
    application: Vec<u16>,
    cwd: Vec<u16>,
    expected_image: Option<Vec<u16>>,
    line: Vec<u16>,
    environment: Vec<u16>,
}

impl Child for WindowsChild {
    fn pid(&self) -> u32 { self.pid }

    fn create_suspended(&mut self) -> Result<(), OperationError> {
        let inherited = [
            raw(&self.stdin, "StdinHandle")?,
            raw(&self.stdout_writer, "StdoutWriter")?,
            raw(&self.stderr_writer, "StderrWriter")?,
        ];
        let attributes = Attributes::new(&inherited)?;
        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: inherited[0],
                hStdOutput: inherited[1],
                hStdError: inherited[2],
                ..Default::default()
            },
            lpAttributeList: attributes.list,
        };
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: strings and environment are terminated, line is writable,
        // and the attribute list and its three live handles outlive the call.
        ok(unsafe {
            CreateProcessW(
                self.application.as_ptr(), self.line.as_mut_ptr(), null(), null(), 1,
                CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                self.environment.as_ptr().cast(), self.cwd.as_ptr(), &startup.StartupInfo,
                &mut process,
            )
        }, "CreateProcessW")?;
        self.process = Some(take_handle(process.hProcess, "CreateProcessW process handle")?);
        self.primary = Some(take_handle(process.hThread, "CreateProcessW thread handle")?);
        self.pid = process.dwProcessId;
        Ok(())
    }

    fn seal_parent_handles(&mut self) -> Result<(), OperationError> {
        let result = close_all([&mut self.stdin, &mut self.stdout_writer, &mut self.stderr_writer]);
        // Release the inherited environment and command copy as soon as the OS has them.
        self.environment = Vec::new();
        self.line = Vec::new();
        result
    }

    fn check_image(&mut self) -> Result<(), OperationError> {
        let expected = self.expected_image.as_deref()
            .ok_or_else(|| OperationError::new("ImageExpectedNameMissing"))?;
        let process = raw(&self.process, "ImageProcessHandle")?;
        let mut name = vec![0u16; 16384];
        let mut length = name.len() as u32;
        // SAFETY: the owned process is live and suspended, and both outputs are writable.
        ok(unsafe {
            QueryFullProcessImageNameW(process, PROCESS_NAME_NATIVE, name.as_mut_ptr(), &mut length)
        }, "ImageQuery")?;
        let length = length as usize;
        if length == 0 || length >= name.len() {
            return Err(OperationError::new("ImageNameLength"));
        }
        if &name[..length] != expected {
            return Err(OperationError::new("ImageMismatch"));
        }
        Ok(())
    }

    fn assign(&mut self) -> Result<(), OperationError> {
        let job = raw(&self.job, "JobHandle")?;
        let process = raw(&self.process, "ProcessHandle")?;
        // SAFETY: both handles are live and the child remains suspended.
        ok(unsafe { AssignProcessToJobObject(job, process) }, "AssignProcessToJobObject")?;
        self.assigned = true;
        Ok(())
    }

    fn resume(&mut self) -> Result<(), OperationError> {
        let primary = raw(&self.primary, "PrimaryThreadHandle")?;
        // SAFETY: primary belongs to the suspended child already assigned to our job.
        match unsafe { ResumeThread(primary) } {
            1 => close_all([&mut self.primary]),
            u32::MAX => Err(last("ResumeThread")),
            _ => Err(OperationError::new("UnexpectedSuspendCount")),
        }
    }

    fn exit_code(&mut self) -> Result<Option<u32>, OperationError> {
        let process = raw(&self.process, "ProcessHandle")?;
        // SAFETY: process is live and the zero timeout makes this a poll.
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: process is signalled and code is writable.
                ok(unsafe { GetExitCodeProcess(process, &mut code) }, "GetExitCodeProcess")?;
                Ok(Some(code))
            }
            WAIT_FAILED => Err(last("WaitForSingleObject")),
            _ => Err(OperationError::new("UnexpectedProcessWait")),
        }
    }

    fn active_processes(&mut self) -> Result<u32, OperationError> {
        let job = raw(&self.job, "JobHandle")?;
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: job is live and the accounting buffer matches the requested class.
        ok(unsafe {
            QueryInformationJobObject(
                job, JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32, null_mut(),
            )
        }, "QueryInformationJobObject")?;
        Ok(info.ActiveProcesses)
    }

    fn terminate(&mut self) -> Result<(), OperationError> {
        let job = raw(&self.job, "JobHandle")?;
        // SAFETY: this unnamed, non-inherited job contains only the assigned child tree.
        ok(unsafe { TerminateJobObject(job, 1) }, "TerminateJobObject")
    }

    fn read(&mut self, stream: Stream, buffer: &mut [u8]) -> Result<PipeRead, OperationError> {
        let pipe = match stream {
            Stream::Stdout => raw(&self.stdout, "StdoutReader")?,
            Stream::Stderr => raw(&self.stderr, "StderrReader")?,
        };
        let mut available = 0;
        // SAFETY: pipe is a live read end owned by the sole reader and available is writable.
        if unsafe { PeekNamedPipe(pipe, null_mut(), 0, null_mut(), &mut available, null_mut()) } == 0 {
            return pipe_failure("PeekNamedPipe");
        }
        let size = (available as usize).min(buffer.len()) as u32;
        if size == 0 {
            return Ok(PipeRead::Pending);
        }
        let mut read = 0;
        // SAFETY: only this supervisor reads the pipe, and size is buffered and within buffer.
        if unsafe { ReadFile(pipe, buffer.as_mut_ptr(), size, &mut read, null_mut()) } == 0 {
            return pipe_failure("ReadFile");
        }
        if read == 0 { Ok(PipeRead::Eof) } else { Ok(PipeRead::Data(read as usize)) }
    }

    fn close_handles(&mut self) -> Result<(), OperationError> {
        close_all([
            &mut self.job, &mut self.primary, &mut self.process, &mut self.stdin, &mut self.stdin_writer,
            &mut self.stdout_writer, &mut self.stderr_writer, &mut self.stdout, &mut self.stderr,
        ])
    }

    fn write_input(&mut self, line: &[u8], deadline: Instant) -> InputOutcome {
        if self.stdin_writer.is_none() || Instant::now() >= deadline {
            return InputOutcome::NotStarted;
        }
        let Ok(lease) = PIPE_GATE.acquire() else { return InputOutcome::NotStarted };
        let mut pipe = WindowsPipeConnection { handle: self.stdin_writer.take(), lease };
        let result = pipe.write(line, deadline);
        self.stdin_writer = pipe.handle.take();
        if result.ok() == Some(line.len()) { InputOutcome::Sent } else { InputOutcome::Unknown }
    }

    fn discard(&mut self) -> Result<(), OperationError> {
        let proof = self.discard_process();
        let closed = self.close_handles();
        proof.and(closed)
    }
}

impl WindowsChild {
    fn discard_process(&mut self) -> Result<(), OperationError> {
        if self.process.is_none() {
            return Ok(());
        }
        if self.assigned {
            if self.active_processes()? != 0 {
                self.terminate()?;
            }
        } else if self.exit_code()?.is_none() {
            let process = raw(&self.process, "ProcessHandle")?;
            // SAFETY: only an owned, still-suspended and unassigned child reaches this branch.
            ok(unsafe { TerminateProcess(process, 1) }, "TerminateProcess")?;
        }
        wait_for_terminal(self, Instant::now() + Duration::from_secs(1))?;
        Ok(())
    }
}

pub(super) fn create_job() -> Result<OwnedHandle, OperationError> {
    // SAFETY: null security and name create a private, non-inheritable job handle.
    let job = take_handle(unsafe { CreateJobObjectW(null(), null()) }, "CreateJobObjectW")?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: job is live and limits matches the information class.
    ok(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(), JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    }, "SetInformationJobObject")?;
    // Commands cannot use USER handles outside their job, including the review window.
    // A GUI program started by a command therefore cannot drive other windows outside the job.
    let ui_limits = JOBOBJECT_BASIC_UI_RESTRICTIONS { UIRestrictionsClass: JOB_OBJECT_UILIMIT_HANDLES };
    // SAFETY: job is live and ui_limits matches the information class.
    ok(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(), JobObjectBasicUIRestrictions,
            (&ui_limits as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
            size_of_val(&ui_limits) as u32,
        )
    }, "SetInformationJobObject")?;
    Ok(job)
}

fn open_nul() -> Result<OwnedHandle, OperationError> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: 1,
        lpSecurityDescriptor: null_mut(),
    };
    // SAFETY: the fixed device name is NUL-terminated and attributes lives through the call.
    take_handle(unsafe {
        CreateFileW(
            windows_sys::w!("NUL"), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut(),
        )
    }, "CreateFileW(NUL)")
}

fn make_pipe() -> Result<(OwnedHandle, OwnedHandle), OperationError> {
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: both output pointers are writable; null attributes create non-inheritable handles.
    ok(unsafe { CreatePipe(&mut read, &mut write, null(), 0) }, "CreatePipe")?;
    let read = take_handle(read, "CreatePipe reader")?;
    let write = take_handle(write, "CreatePipe writer")?;
    // SAFETY: the fresh writer is live, and only it becomes inheritable.
    ok(unsafe {
        SetHandleInformation(write.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
    }, "SetHandleInformation")?;
    Ok((read, write))
}

pub(super) fn make_stdin_pipe() -> Result<(OwnedHandle, OwnedHandle), OperationError> {
    let random = new_session_id()?.wire();
    let name: Vec<u16> = format!(r"\\.\pipe\sora-repl-stdin-{random}").encode_utf16().chain([0]).collect();
    // SAFETY: the name is terminated and null attributes make the writer non-inheritable.
    let writer = take_handle(unsafe {
        CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 1024, 0, 0, null())
    }, "CreateNamedPipeW(stdin)")?;
    // SAFETY: the name is terminated; this opens a non-inheritable, read-only client initially.
    let reader = take_handle(unsafe {
        CreateFileW(name.as_ptr(), GENERIC_READ, 0, null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut())
    }, "CreateFileW(stdin)")?;
    let mut connected = 0;
    // SAFETY: the writer is live and connected-process ID storage is writable.
    ok(unsafe { GetNamedPipeClientProcessId(writer.as_raw_handle(), &mut connected) }, "GetNamedPipeClientProcessId")?;
    // SAFETY: this query has no preconditions.
    if connected != unsafe { GetCurrentProcessId() } {
        return Err(OperationError::new("StdinPipePeer"));
    }
    // SAFETY: the verified reader is live; only this endpoint may be inherited.
    ok(unsafe { SetHandleInformation(reader.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
        "SetHandleInformation(stdin)")?;
    Ok((reader, writer))
}

#[repr(C, align(16))]
struct AttributeWord { _bytes: [u8; 16] }

struct Attributes<'a> {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<AttributeWord>,
    _handles: PhantomData<&'a [HANDLE; 3]>,
}

impl<'a> Attributes<'a> {
    fn new(handles: &'a [HANDLE; 3]) -> Result<Self, OperationError> {
        let mut needed = 0;
        // SAFETY: null requests the required size instead of initializing a list.
        let result = unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut needed) };
        if result != 0 {
            return Err(OperationError::new("UnexpectedAttributeListProbe"));
        }
        let probe = last("InitializeProcThreadAttributeList(size)");
        if probe.win32 != Some(ERROR_INSUFFICIENT_BUFFER) || needed == 0 {
            return Err(probe);
        }
        let mut storage: Vec<_> = (0..needed.div_ceil(size_of::<AttributeWord>()))
            .map(|_| AttributeWord { _bytes: [0; 16] }).collect();
        let list = storage.as_mut_ptr().cast();
        // SAFETY: aligned storage holds at least the reported byte count and remains allocated.
        ok(unsafe {
            InitializeProcThreadAttributeList(list, 1, 0, &mut needed)
        }, "InitializeProcThreadAttributeList")?;
        let attributes = Self { list, _storage: storage, _handles: PhantomData };
        // SAFETY: initialized list and the borrowed three-handle array stay valid until deletion.
        ok(unsafe {
            UpdateProcThreadAttribute(
                list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, handles.as_ptr().cast(),
                size_of_val(handles), null_mut(), null(),
            )
        }, "UpdateProcThreadAttribute")?;
        Ok(attributes)
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: initialization succeeded, and backing storage remains live until after drop.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

fn raw(handle: &Option<OwnedHandle>, operation: &'static str) -> Result<HANDLE, OperationError> {
    handle.as_ref().map(AsRawHandle::as_raw_handle).ok_or(OperationError::new(operation))
}

fn close_all<'a>(
    handles: impl IntoIterator<Item = &'a mut Option<OwnedHandle>>,
) -> Result<(), OperationError> {
    let mut result = Ok(());
    for handle in handles {
        if let Some(handle) = handle.take() {
            // SAFETY: ownership is consumed so the live raw handle is closed at most once.
            let closed = ok(unsafe { CloseHandle(handle.into_raw_handle()) }, "CloseHandle");
            result = result.and(closed);
        }
    }
    result
}

fn take_handle(handle: HANDLE, operation: &'static str) -> Result<OwnedHandle, OperationError> {
    owned(handle).map_err(|code| OperationError { operation, win32: Some(code) })
}

fn ok(value: i32, operation: &'static str) -> Result<(), OperationError> {
    if value != 0 { Ok(()) } else { Err(last(operation)) }
}

fn last(operation: &'static str) -> OperationError {
    // SAFETY: reads the current thread's last Win32 error immediately after failure.
    OperationError { operation, win32: Some(unsafe { GetLastError() }) }
}

fn pipe_failure(operation: &'static str) -> Result<PipeRead, OperationError> {
    let error = last(operation);
    if matches!(error.win32, Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA)) {
        Ok(PipeRead::Eof)
    } else {
        Err(error)
    }
}
