//! Read-only local Windows snapshot. No process handles are opened.
use serde::Serialize;
use serde_json::{Value, json};
use std::{mem::size_of, os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle}};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    },
};

const SCAN_CAP: usize = 4096;

#[derive(Serialize)]
struct ProcessRow {
    pid: u32,
    name: String,
}

fn refusal() -> Value {
    json!({"status":"ERROR","error":"ProcessListingUnavailable"})
}

fn listing(limit: usize, snapshot: impl FnOnce() -> Result<Vec<ProcessRow>, ()>) -> Value {
    if !(1..=200).contains(&limit) {
        return refusal();
    }
    let Ok(mut rows) = snapshot() else { return refusal() };
    if rows.len() > SCAN_CAP {
        return refusal();
    }
    rows.retain(|row| {
        (1..=128).contains(&row.name.chars().count())
            && !row.name.chars().any(|c| c < ' ' || matches!(c, '/' | '\\' | ':'))
    });
    rows.sort_by(|a, b| (a.pid, &a.name).cmp(&(b.pid, &b.name)));
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    json!({"processes": rows, "truncated": truncated})
}

fn windows_snapshot(strict: bool) -> Result<Vec<ProcessRow>, ()> {
    // SAFETY: the process-only snapshot takes no pointer and transfers a handle.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(());
    }
    // SAFETY: successful snapshot handle has a single owner.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
    let result = collect_snapshot(&snapshot, strict);
    // SAFETY: the handle is consumed and dropped exactly once here.
    if unsafe { CloseHandle(snapshot.into_raw_handle()) } == 0 {
        return Err(());
    }
    result
}

fn collect_snapshot(snapshot: &OwnedHandle, strict: bool) -> Result<Vec<ProcessRow>, ()> {
    let handle = snapshot.as_raw_handle();
    let mut row = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut output = Vec::new();
    let mut visited = 0;
    // SAFETY: the live snapshot and writable entry have the expected ABI size.
    let mut next = unsafe { Process32FirstW(handle, &mut row) };
    while next != 0 {
        visited += 1;
        if visited > SCAN_CAP {
            return Err(());
        }
        if let Some(name) = process_name(&row.szExeFile) {
            if strict && name.is_empty() { return Err(()); }
            output.push(ProcessRow { pid: row.th32ProcessID, name });
        } else if strict {
            return Err(());
        }
        // SAFETY: the snapshot and writable entry remain valid for iteration.
        next = unsafe { Process32NextW(handle, &mut row) };
    }
    // SAFETY: this is the last error directly from the terminal snapshot call.
    if unsafe { GetLastError() } != ERROR_NO_MORE_FILES {
        return Err(());
    }
    if strict && output.is_empty() { return Err(()); }
    Ok(output)
}

fn process_name(units: &[u16]) -> Option<String> {
    let end = units.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&units[..end]).ok()
}

/// Fail closed even if another Broker is still starting and has no pipe yet.
/// A name can refuse startup; it never grants permission to use or stop a PID.
pub(crate) fn broker_process_present() -> Result<bool, ()> {
    Ok(windows_snapshot(true)?.iter().any(|row| row.name.eq_ignore_ascii_case("sora-commander-broker.exe")))
}

pub(crate) fn tunnel_client_present() -> Result<bool, ()> {
    Ok(windows_snapshot(true)?.iter().any(|row| tunnel_client_name(&row.name)))
}

fn tunnel_client_name(name: &str) -> bool {
    ["tunnel-client.exe", "tunnel-client-runtime.exe"].iter().any(|candidate| name.eq_ignore_ascii_case(candidate))
}

pub fn list_processes(limit: usize) -> Value {
    listing(limit, || windows_snapshot(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, name: &str) -> ProcessRow {
        ProcessRow { pid, name: name.to_owned() }
    }

    #[test]
    fn publishes_only_sorted_bounded_basename_rows() {
        let result = listing(2, || Ok(vec![
            row(100, "third.exe"), row(20, "sample.exe"), row(3, "\u{65e5}\u{672c}.exe"),
            row(1, "C:\\private.exe"), row(2, "line\nbreak.exe"), row(4, ""),
        ]));
        let python: Value = serde_json::from_str(include_str!("../tests/process_float_vectors.json")).unwrap();
        assert_eq!(result, python["listing"]);
        assert_eq!(listing(1, || Ok(vec![row(0, "System")])), json!({
            "processes":[{"pid":0,"name":"System"}],"truncated":false
        }));
    }

    #[test]
    fn tunnel_probe_uses_exact_basename_and_requires_decodable_names() {
        assert!(tunnel_client_name("TUNNEL-CLIENT-RUNTIME.EXE"));
        assert!(tunnel_client_name("Tunnel-Client.exe"));
        assert!(!tunnel_client_name("other-tunnel-client.exe"));
        assert!(!tunnel_client_name("tunnel-client.exe.old"));
        assert_eq!(process_name(&[0]), Some(String::new()));
        assert_eq!(process_name(&[0xd800, 0]), None);
        assert_eq!(process_name(&[65]), None);
    }

    #[test]
    fn refuses_incomplete_or_unbounded_snapshot_and_bad_limit() {
        assert_eq!(listing(1, || Err(())), refusal());
        assert_eq!(listing(1, || Ok((0..=SCAN_CAP).map(|pid| row(pid as u32, "x")).collect())), refusal());
        assert_eq!(listing(0, || panic!("no enumeration for invalid limit")), refusal());
        assert_eq!(listing(201, || panic!("no enumeration for invalid limit")), refusal());
    }
}
