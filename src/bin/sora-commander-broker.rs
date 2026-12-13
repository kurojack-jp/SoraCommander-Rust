use std::{env, io, path::PathBuf, process::ExitCode};

use sora_commander_rust::broker_main::{Environment, run};

fn main() -> ExitCode {
    let mut environment = Environment::default();
    environment.local_app_data = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    environment.user_profile = env::var_os("USERPROFILE").map(PathBuf::from);
    // Saved output may hold secrets: off unless the Owner opts in exactly.
    environment.result_archive = env::var_os("SORA_NEXT_RESULT_ARCHIVE_PILOT").is_some_and(|value| value == "1");
    environment.source_review_pilot = Environment::source_review_opt_in(env::var_os("SORA_NEXT_SOURCE_REVIEW_PILOT").as_deref());
    environment.window_action_pilot = Environment::window_action_opt_in(env::var_os("SORA_NEXT_WINDOW_ACTION_PILOT").as_deref());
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
