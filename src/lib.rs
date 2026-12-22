mod activity;
mod broker_files;
pub mod broker_link;
pub mod broker_main;
mod commander_log_level;
mod window_action_log;
pub mod broker_runner;
pub mod broker_server;
pub mod broker_service;
pub mod broker_policy;
pub mod owner_review;
pub mod owner_storage;
mod session_journal;
pub mod broker_wire;
pub mod windows_broker_identity;
pub mod windows_broker_pipe;
pub mod git_remote_check;
pub mod git_remote_transport;

/// One admitted local Git process request (without its fixed launch profile).
pub struct GitLocalCommand<'a> {
    pub root: &'a std::path::Path,
    pub args: &'a [String],
    pub deadline: std::time::Instant,
    pub page: Option<(usize, usize)>,
    pub index_copy: Option<&'a std::path::Path>,
}

pub struct GitLocalOutput {
    pub exit_code: u32,
    pub stdout: Vec<u8>,
    pub total: usize,
}

pub type GitLocalRunner<'ctx> = dyn Fn(GitLocalCommand<'_>) -> Result<GitLocalOutput, &'static str> + Send + Sync + 'ctx;
pub mod ogf_cue;
pub mod ogf_bridge;
pub mod interactive_input;
pub mod launch_checks;
pub mod tunnel_launch;
pub mod screen_capture;
mod window_action;
pub use window_action::run_text_field_probe;
pub mod window_action_feedback;
pub mod recover_request;
pub mod command_receipts;
mod window_action_receipts;
pub mod hermes_handoff;
pub mod launch_ledger;
mod output_archive;
pub mod doctor;
pub mod git_index;
pub mod git_staged;
mod python_casefold;
pub mod read_files;

fn sha1_matches(data: &[u8], expected: &[u8]) -> bool {
    matches!(sha1_checked::Sha1::try_digest(data),
        sha1_checked::CollisionResult::Ok(hash) if &hash[..] == expected)
}
pub mod task_presets;
pub mod process_list;
pub mod update_release;
pub mod update_idle;
pub mod pre_push_guard;
mod release_checks;
