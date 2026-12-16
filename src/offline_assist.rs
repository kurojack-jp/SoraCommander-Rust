//! Explicit local-only entry point. Inputs are supplied by the operator, not
//! authenticated live outcomes. This module opens no application or connection.
use std::io::{Read, Write};
use std::process::ExitCode;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
type Evaluate = fn(serde_json::Value) -> serde_json::Value;

fn select(mode: &str) -> Option<Evaluate> {
    use sora_commander_rust::{hermes_handoff, recover_request, window_action_feedback};
    match mode {
        "window-feedback" => Some(window_action_feedback::evaluate),
        "recover-request" => Some(recover_request::evaluate),
        "hermes-handoff" => Some(hermes_handoff::evaluate),
        _ => None,
    }
}

fn evaluate(input: impl Read, output: &mut impl Write, handler: Evaluate) -> Result<(), &'static str> {
    let mut bytes = Vec::new();
    input.take((MAX_REQUEST_BYTES + 1) as u64).read_to_end(&mut bytes)
        .map_err(|_| "Could not read standard input.")?;
    if bytes.len() > MAX_REQUEST_BYTES { return Err("Offline input exceeds 16 KiB."); }
    let value = serde_json::from_slice(&bytes).map_err(|_| "Expected one JSON document.")?;
    let reply = handler(value);
    // Use UTF-8 bytes directly; if stdout is a closed pipe, return a fixed error.
    serde_json::to_writer(&mut *output, &reply).map_err(|_| "Could not write the result.")?;
    output.write_all(b"\n").map_err(|_| "Could not write the result.")
}

pub(super) fn run(args: &[std::ffi::OsString]) -> ExitCode {
    let handler = match args {
        [_, mode] => mode.to_str().and_then(select),
        _ => None,
    };
    let Some(handler) = handler else {
        eprintln!("Usage: sora-commander-rust --offline-assist <window-feedback|recover-request|hermes-handoff>");
        return ExitCode::from(2);
    };
    match evaluate(std::io::stdin().lock(), &mut std::io::stdout().lock(), handler) {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("[HOLD] {reason}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn accepted(_: serde_json::Value) -> serde_json::Value { json!({"status":"FIXTURE"}) }
    fn never(_: serde_json::Value) -> serde_json::Value { panic!("invalid input reached a helper") }

    #[test]
    fn offline_assist_enforces_one_bounded_json_document() {
        let mut out = Vec::new();
        let payload = format!("{{}}{}", " ".repeat(MAX_REQUEST_BYTES - 2));
        assert_eq!(evaluate(payload.as_bytes(), &mut out, accepted), Ok(()));
        assert_eq!(out, b"{\"status\":\"FIXTURE\"}\n");
        out.clear();
        let payload = payload + " ";
        assert_eq!(evaluate(payload.as_bytes(), &mut out, never), Err("Offline input exceeds 16 KiB."));
        for invalid in [b"{}{}".as_slice(), b"not json", b"", b"\xff"] {
            assert_eq!(evaluate(invalid, &mut out, never), Err("Expected one JSON document."));
        }
        assert!(out.is_empty());
    }

    #[test]
    fn offline_assist_refuses_unknown_or_effect_modes() {
        for unsupported in ["", "run-command", "capture-window", "--start-tunnel-unified"] {
            assert!(select(unsupported).is_none());
        }
        for supported in ["window-feedback", "recover-request", "hermes-handoff"] {
            assert!(select(supported).is_some());
        }
    }
}
