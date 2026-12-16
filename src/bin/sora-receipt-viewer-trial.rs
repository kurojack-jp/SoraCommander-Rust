// Deliberately separate from the Host, Broker and MCP. No input paths or IDs.
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let persisted = match args.as_slice() {
        [] => false,
        [mode] if mode == "--persisted-fixture" => true,
        _ => return ExitCode::FAILURE,
    };
    #[cfg(not(all(windows, debug_assertions)))]
    let _ = persisted;
    #[cfg(all(windows, debug_assertions))]
    if sora_commander_rust::command_receipts::run_synthetic_receipt_viewer_trial(persisted) {
        return ExitCode::SUCCESS;
    }
    // No CLI output, and the exit code never encodes a lookup result.
    ExitCode::FAILURE
}
