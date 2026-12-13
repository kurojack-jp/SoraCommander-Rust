//! The private kill-on-close job contains the client and all of its Host children.
//! No PID lookup for stopping, global console events, detached shells or relaunch.
use super::*;
use crate::git_remote_transport::{CommandSpec, create_suspended, kill_on_close_job, open_null};
use std::{mem::size_of_val, os::windows::io::{AsRawHandle, OwnedHandle}, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        JobObjects::{JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            AssignProcessToJobObject, QueryInformationJobObject, TerminateJobObject},
        Threading::{GetExitCodeProcess, ResumeThread, TerminateProcess, WaitForSingleObject},
    },
};

pub(super) struct ClientJob {
    job: OwnedHandle,
    process: OwnedHandle,
}

/// No user code has run when assigning. Even an interrupted start must reclaim
/// the exact suspended process if it never became a member of the job.
fn admit_suspended(
    assign: impl FnOnce() -> bool, check: impl FnOnce() -> Result<(), Hold>,
    resume: impl FnOnce() -> bool, abort: impl FnOnce() -> bool,
) -> Result<(), Hold> {
    let result = if !assign() { Err(START_REFUSED) } else {
        check().and_then(|()| if resume() { Ok(()) } else { Err(START_REFUSED) })
    };
    if result.is_err() && !abort() { return Err(CLEANUP); }
    result
}

impl ClientJob {
    pub(super) fn start(
        ready: &Checked<'_>, environment: &Environment, check: impl FnMut() -> Result<(), Hold>,
    ) -> Result<Self, Hold> {
        let command = CommandSpec {
            executable: ready.client.replace('/', "\\").into(),
            cwd: ready.input.checkout.into(),
            argv: arguments(ready).into_iter().map(OsString::from).collect(),
            environment: environment.clone(),
        };
        Self::contained(command, check)
    }

    fn contained(command: CommandSpec, mut check: impl FnMut() -> Result<(), Hold>) -> Result<Self, Hold> {
        let job = kill_on_close_job().map_err(|_| START_REFUSED)?;
        // Explicit handle list: no parent stdin, Broker writer, configuration,
        // job handle or other console/pipe is passed to the tunnel runtime.
        let input = open_null(GENERIC_READ).map_err(|_| START_REFUSED)?;
        let out = open_null(GENERIC_WRITE).map_err(|_| START_REFUSED)?;
        let err = open_null(GENERIC_WRITE).map_err(|_| START_REFUSED)?;
        let handles = [input.as_raw_handle(), out.as_raw_handle(), err.as_raw_handle()];
        check()?;
        let (process, primary) = create_suspended(&command, &handles, true).map_err(|_| START_REFUSED)?;
        drop((input, out, err));
        admit_suspended(
            // SAFETY: our private job and owned, suspended process are both live.
            || unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) != 0 },
            check,
            // SAFETY: only after containment and one final cancellation/liveness check.
            || unsafe { ResumeThread(primary.as_raw_handle()) == 1 },
            // SAFETY: this is the child we just created; never terminate an unrelated PID.
            || unsafe {
                TerminateProcess(process.as_raw_handle(), 1);
                WaitForSingleObject(process.as_raw_handle(), 2_000) == WAIT_OBJECT_0
            },
        )?;
        Ok(Self { job, process })
    }

    pub(super) fn exit_code(&self) -> Result<Option<u32>, Hold> {
        // SAFETY: retained process handle, zero-timeout observation only.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: the process is signalled and code is writable.
                if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
                    return Err(WAIT_FAILED);
                }
                Ok(Some(code))
            }
            _ => Err(WAIT_FAILED),
        }
    }

    fn empty(&self) -> Result<bool, Hold> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the accounting class, buffer and byte count agree; the job is held.
        if unsafe { QueryInformationJobObject(self.job.as_raw_handle(), JobObjectBasicAccountingInformation,
            (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
            size_of_val(&info) as u32, null_mut()) } == 0 { return Err(CLEANUP); }
        Ok(info.ActiveProcesses == 0)
    }

    fn drain(&self, grace: Duration) -> Result<Option<u32>, Hold> {
        let deadline = Instant::now() + grace;
        loop {
            if let Some(code) = self.exit_code()? {
                if self.empty()? { return Ok(Some(code)); }
            }
            if Instant::now() >= deadline { return Ok(None); }
            thread::sleep(POLL);
        }
    }

    pub(super) fn stop(self, ctrl: bool) -> Result<(), Hold> {
        // A natural Ctrl+C goes to the shared console. Loss of the Broker,
        // by contrast, must not leave a running tunnel during a grace period.
        let grace = if ctrl { Duration::from_secs(3) } else { Duration::ZERO };
        if let Ok(Some(code)) = self.drain(grace) {
            // STATUS_CONTROL_C_EXIT is expected only on a console interruption.
            return if !ctrl || code == 0 || code == 0xc000_013a { Ok(()) } else { Err(CLEANUP) };
        }
        // SAFETY: no external member was adopted, and this handle was never inherited.
        unsafe { TerminateJobObject(self.job.as_raw_handle(), 1); }
        // Force is never a clean stop. Confirm containment before releasing
        // the kill-on-close handle, but report HOLD even if forced cleanup worked.
        let _confirmed = self.drain(Duration::from_secs(3))?.ok_or(CLEANUP)?;
        Err(CLEANUP)
    }
}

#[cfg(test)]
#[test]
fn unified_private_job_confirms_exit_of_a_synthetic_test_child() {
    // Only this test harness's --help. No Host, Broker, client, pipe or network.
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    let command = || CommandSpec {
        executable: std::env::current_exe().unwrap(), cwd: target.clone(),
        argv: vec![OsString::from("--help")],
        environment: child_environment(target.to_str().unwrap(), |key| match key {
            "SystemRoot" | "WINDIR" => std::env::var_os(key),
            _ => None,
        }),
    };
    let mut checks = 0;
    let interrupted = ClientJob::contained(command(), || {
        checks += 1;
        if checks == 2 { Err(CANCELLED) } else { Ok(()) }
    });
    assert!(matches!(interrupted, Err(Hold(18, _))));
    assert_eq!(checks, 2);
    let child = ClientJob::contained(command(), || Ok(())).unwrap_or_else(|e| panic!("{}", e.1));
    assert!(matches!(child.drain(Duration::from_secs(10)), Ok(Some(0))));
    assert!(child.stop(false).is_ok());
}

#[cfg(test)]
#[test]
fn unified_never_resumes_an_unassigned_or_cancelled_client() {
    use std::cell::RefCell;
    for (failure, expected) in [
        ("assign", vec!["assign", "abort"]),
        ("check", vec!["assign", "check", "abort"]),
        ("resume", vec!["assign", "check", "resume", "abort"]),
        ("", vec!["assign", "check", "resume"]),
    ] {
        let events = RefCell::new(Vec::new());
        let record = |name| { events.borrow_mut().push(name); name != failure };
        let result = admit_suspended(|| record("assign"),
            || if record("check") { Ok(()) } else { Err(CANCELLED) },
            || record("resume"), || record("abort"));
        assert_eq!(result.is_ok(), failure.is_empty());
        assert_eq!(*events.borrow(), expected);
    }
    assert!(matches!(admit_suspended(|| false, || unreachable!(), || unreachable!(), || false), Err(Hold(22, _))));
}
