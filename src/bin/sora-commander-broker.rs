use std::{env, io, path::PathBuf, process::ExitCode};

use sora_commander_rust::broker_main::{Environment, run};

const UNIFIED_SEAL_ENV: &str = "SORA_NEXT_UNIFIED_BROKER_SEAL";
const UNIFIED_SEALED_LINE: &[u8] = b"[SEALED] Standard handles v1.\n";

const UNIFIED_SEAL_FAILED: &[u8] = b"[HOLD] Standard handle seal failed.\n";
const UNIFIED_MARKER_INVALID: &[u8] = b"[HOLD] Invalid unified Broker launch marker.\n";
const UNIFIED_REPORT_FAILED: &[u8] = b"[HOLD] Could not report standard handle seal.\n";

fn seal_or_report(
    marker: &std::ffi::OsStr, seal: impl FnOnce() -> io::Result<()>,
    mut out: impl io::Write, mut diagnostic: impl io::Write,
) -> bool {
    let failure = if marker != "1" {
        UNIFIED_MARKER_INVALID
    } else if seal().is_err() {
        UNIFIED_SEAL_FAILED
    } else if out.write_all(UNIFIED_SEALED_LINE).and_then(|()| out.flush()).is_err() {
        UNIFIED_REPORT_FAILED
    } else {
        return true;
    };
    // Reporting is best-effort only. Never send details, mix into the
    // control stream, panic on a broken diagnostic pipe, or continue startup.
    let _ = diagnostic.write_all(failure);
    let _ = diagnostic.flush();
    false
}

fn seal_current_standard_handles() -> io::Result<()> {
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    let handles = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .map(|id| unsafe { GetStdHandle(id) });
    seal_standard_handles(handles)
}

fn seal_standard_handles(handles: [windows_sys::Win32::Foundation::HANDLE; 3]) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    for (i, &handle) in handles.iter().enumerate() {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE || handles[..i].contains(&handle) {
            return Err(io::Error::other("invalid unified standard handle"));
        }
    }
    for handle in handles {
        let mut flags = 0;
        // The handles remain owned by the current process; no replacement or close.
        if unsafe { GetHandleInformation(handle, &mut flags) } == 0 || flags & HANDLE_FLAG_INHERIT == 0
            || unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
            || unsafe { GetHandleInformation(handle, &mut flags) } == 0 || flags & HANDLE_FLAG_INHERIT != 0 {
            return Err(io::Error::other("unified standard handle seal not confirmed"));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let sealed = if let Some(marker) = env::var_os(UNIFIED_SEAL_ENV) {
        if !seal_or_report(&marker, seal_current_standard_handles, io::stdout().lock(), io::stderr().lock()) {
            return ExitCode::FAILURE;
        }
        true
    } else {
        false
    };
    let mut environment = Environment::default();
    environment.configure_unified_receipts(env::var_os(Environment::UNIFIED_RECEIPTS_ENV).as_deref(), sealed);
    environment.local_app_data = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    environment.user_profile = env::var_os("USERPROFILE").map(PathBuf::from);
    environment.configure_log_level(env::var_os(Environment::LOG_LEVEL_ENV).as_deref());
    // Saved output may hold secrets: off unless the Owner opts in exactly.
    environment.result_archive = env::var_os("SORA_NEXT_RESULT_ARCHIVE_PILOT").is_some_and(|value| value == "1");
    environment.source_review_pilot = Environment::source_review_opt_in(env::var_os("SORA_NEXT_SOURCE_REVIEW_PILOT").as_deref());
    environment.window_action_pilot = Environment::window_action_opt_in(env::var_os("SORA_NEXT_WINDOW_ACTION_PILOT").as_deref());
    environment.unified_screen_apps = Environment::window_action_opt_in(env::var_os("SORA_NEXT_UNIFIED_SCREEN_APPS").as_deref());
    environment.interactive_pilot = Environment::interactive_opt_in(env::var_os("SORA_NEXT_INTERACTIVE_PILOT").as_deref());
    if environment.interactive_pilot {
        environment.interactive_python = env::var_os("SORA_NEXT_INTERACTIVE_PYTHON").map(PathBuf::from);
    }
    if env::var_os("SORA_NEXT_EDIT_PILOT").is_some_and(|value| value == "1") {
        environment.edit_pilot_executable = env::current_exe().ok();
        environment.create_pilot = env::var_os("SORA_NEXT_CREATE_PILOT").is_some_and(|value| value == "1");
    }
    ExitCode::from(run(env::args_os().skip(1), io::stdin(), io::stdout().lock(), io::stderr().lock(), environment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn unified_marker_requires_successful_seal_before_writing() {
        let mut out = Vec::new();
        let mut diagnostic = Vec::new();
        assert!(!seal_or_report(OsStr::new("0"), || panic!("wrong marker"), &mut out, &mut diagnostic));
        assert_eq!(diagnostic, UNIFIED_MARKER_INVALID);
        diagnostic.clear();
        assert!(!seal_or_report(OsStr::new("1"), || Err(io::Error::other("private detail")), &mut out, &mut diagnostic));
        assert!(out.is_empty());
        assert_eq!(diagnostic, UNIFIED_SEAL_FAILED);
        diagnostic.clear();
        let mut called = false;
        assert!(seal_or_report(OsStr::new("1"), || { called = true; Ok(()) }, &mut out, &mut diagnostic));
        assert!(called && diagnostic.is_empty());
        assert_eq!(out, UNIFIED_SEALED_LINE);
    }

    #[test]
    fn unified_diagnostic_failure_does_not_unblock_startup() {
        struct Broken;
        impl io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "private detail"))
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let mut diagnostic = Vec::new();
        assert!(!seal_or_report(OsStr::new("1"), || Ok(()), Broken, &mut diagnostic));
        assert_eq!(diagnostic, UNIFIED_REPORT_FAILED);
        let mut out = Vec::new();
        assert!(!seal_or_report(OsStr::new("1"), || Err(io::Error::other("private detail")), &mut out, Broken));
        assert!(out.is_empty());
    }
    #[test]
    fn unified_seal_clears_real_synthetic_handles_and_refuses_bad_layouts() {
        use std::{mem::size_of, os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            ptr::null_mut};
        use windows_sys::Win32::{
            Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT},
            Security::SECURITY_ATTRIBUTES,
            System::Pipes::CreatePipe,
        };

        let pair = || {
            let (mut input, mut output) = (null_mut(), null_mut());
            let attr = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: null_mut(),
                bInheritHandle: 1,
            };
            assert_ne!(unsafe { CreatePipe(&mut input, &mut output, &attr, 0) }, 0);
            unsafe { (OwnedHandle::from_raw_handle(input), OwnedHandle::from_raw_handle(output)) }
        };
        let a = pair();
        let b = pair();
        let c = pair();
        let handles = [&a.0, &b.1, &c.1].map(|h| h.as_raw_handle());
        assert!(seal_standard_handles([handles[0], handles[0], handles[2]]).is_err());
        assert!(seal_standard_handles([null_mut(), handles[1], handles[2]]).is_err());
        let inherit = |handle| {
            let mut flags = 0;
            assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
            flags & HANDLE_FLAG_INHERIT != 0
        };
        assert!(handles.iter().copied().all(inherit));
        let mut out = Vec::new();
        assert!(seal_or_report(OsStr::new("1"), || seal_standard_handles(handles), &mut out, io::sink()));
        assert!(handles.iter().copied().all(|h| !inherit(h)));
        assert_eq!(out, UNIFIED_SEALED_LINE);
        let mut diagnostic = Vec::new();
        assert!(!seal_or_report(OsStr::new("1"), || seal_standard_handles(handles), &mut Vec::new(), &mut diagnostic));
        assert_eq!(diagnostic, UNIFIED_SEAL_FAILED);
    }
}
