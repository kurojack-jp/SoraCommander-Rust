//! Evaluate supplied updater process, task and journal observations.
use crate::{python_casefold::fold, read_files::DosPath, update_release::read_evidence};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::io::Read;

const MAX_PROCESSES: usize = 4096;
const RUNTIME_MARKERS: &[&str] = &[
    r"\.venv\scripts\python", r"\tools\start-", "sora_commander_next",
    "scn_muse_bridge.py", "scn_muse_autostart.py", "scn_broker_autostart.py",
    "tunnel-client.exe", "tunnel-client-runtime.exe", "watch-tunnel",
];
const PYTHON_ENTRY_POINTS: &[&str] = &[
    "scn_muse_bridge.py", "scn_muse_autostart.py", "scn_broker_autostart.py",
];
const LAUNCHERS: &[&str] = &[
    "start-broker.cmd", "start-broker-tunnel.cmd", "start-vm-tunnel.cmd", "start-tunnel-readonly.cmd",
    "start-tunnel-command.cmd", "start-tunnel-screen.cmd", "start-tunnel-window-action.cmd",
    "start-usual-mode.cmd", "start-owner-broker-dev.cmd",
    "start-sora-commander-broker-dev.cmd", "start-sora-commander-local.cmd",
    "mcp-broker-client.cmd", "mcp-broker-client-vm.cmd", "mcp-direct.cmd",
    "mcp-direct-vm.cmd", "next-development.cmd", "next-development-broker-client.cmd",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessRow {
    name: String,
    pid: u32,
    #[serde(deserialize_with = "nullable_text")]
    executable_path: Option<String>,
    #[serde(deserialize_with = "nullable_text")]
    command_line: Option<String>,
}

fn nullable_text<'de, D: Deserializer<'de>>(value: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(value)
}

#[derive(Deserialize)]
#[serde(tag = "query", rename_all = "snake_case", deny_unknown_fields)]
enum Task {
    Missing,
    Unavailable,
    Listed {
        name: String,
        state: String,
        numeric_exit: Option<i32>,
        numeric_state: Option<i32>,
    },
}

impl Task {
    fn is_idle(&self, expected: &str) -> Result<(), &'static str> {
        match self {
            Self::Missing => Ok(()),
            Self::Unavailable => Err("A logon task could not be inspected."),
            Self::Listed { name, state, numeric_exit, numeric_state } => {
                if name != expected {
                    return Err("A logon task returned an unexpected name.");
                }
                match fold(state.trim()).as_str() {
                    "ready" | "disabled" => Ok(()),
                    "running" | "queued" => Err("A logon task is active."),
                    _ if *numeric_exit == Some(0) && matches!(numeric_state, Some(1 | 3)) => Ok(()),
                    _ => Err("A logon task's idle state could not be verified."),
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Journal {
    Acquired,
    Held,
    Unavailable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdleEvidence {
    checkout: String,
    own_pids: Vec<u32>,
    processes: Vec<ProcessRow>,
    broker_task: Task,
    muse_task: Task,
    journal: Journal,
}

fn word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn boundary(ch: Option<char>) -> bool {
    !ch.is_some_and(|ch| word(ch) || matches!(ch, '.' | '-'))
}

fn matches_entry(command: &str, entry: &str, module: bool) -> bool {
    command.match_indices(entry).any(|(index, _)| {
        if !boundary(command[..index].chars().next_back()) {
            return false;
        }
        let mut tail = &command[index + entry.len()..];
        if module {
            while let Some(component) = tail.strip_prefix('.') {
                let end = component.find(|ch| !word(ch)).unwrap_or(component.len());
                if end == 0 {
                    break;
                }
                tail = &component[end..];
            }
        }
        boundary(tail.chars().next())
    })
}

fn folded_path(value: &str) -> String {
    fold(&value.replace('/', "\\"))
}

fn runtime_present(evidence: &IdleEvidence) -> Result<bool, &'static str> {
    DosPath::parse(&evidence.checkout)?;
    if evidence.processes.is_empty() || evidence.processes.len() > MAX_PROCESSES
        || evidence.own_pids.len() > 3
    {
        return Err("Could not read the Windows process listing.");
    }
    let prefix = format!("{}\\", folded_path(&evidence.checkout).trim_end_matches('\\'));
    let mut running = false;
    for row in &evidence.processes {
        let name = fold(&row.name);
        if name.is_empty() || !name.chars().all(|ch| word(ch) || matches!(ch, '.' | '-')) {
            return Err("Could not read the Windows process listing.");
        }
        if evidence.own_pids.contains(&row.pid) {
            continue;
        }
        let path = folded_path(row.executable_path.as_deref().unwrap_or_default());
        let command = folded_path(row.command_line.as_deref().unwrap_or_default());
        let text = format!("{path} {command}");
        let python = matches!(name.as_str(), "python.exe" | "pythonw.exe" | "py.exe");
        running |= matches!(name.as_str(), "tunnel-client.exe" | "tunnel-client-runtime.exe")
            || (text.contains(&prefix) && RUNTIME_MARKERS.iter().any(|marker| text.contains(marker)))
            || (name == "cmd.exe" && LAUNCHERS.iter().any(|name| matches_entry(&command, name, false)))
            || (python && (matches_entry(&command, "sora_commander_next", true)
                || PYTHON_ENTRY_POINTS.iter().any(|name| matches_entry(&command, name, false))
                || (command.is_empty() && (path.is_empty() || path.contains(&prefix)))));
    }
    Ok(running)
}

pub fn verify_idle(input: impl Read) -> Result<Value, &'static str> {
    let evidence: IdleEvidence = read_evidence(input)?;
    if runtime_present(&evidence)? {
        return Err("Processes still running or could not be inspected.");
    }
    evidence.broker_task.is_idle(r"\SoraCommander Broker mode")?;
    evidence.muse_task.is_idle(r"\SoraCommander Muse bridge (read-only)")?;
    if !matches!(evidence.journal, Journal::Acquired) {
        return Err("Owner journal is held or could not be checked.");
    }
    Ok(json!({"supplied_idle_matches": true, "idle_verified": false}))
}

#[cfg(test)]
mod tests {
    use super::{matches_entry, verify_idle};
    use serde_json::json;

    #[test]
    fn recognizes_relative_entry_points_with_the_python_boundaries() {
        assert!(matches_entry("python -m sora_commander_next.stdio_main", "sora_commander_next", true));
        assert!(!matches_entry("python -m x.sora_commander_next", "sora_commander_next", true));
        assert!(!matches_entry("python -m sora_commander_next.bad-module", "sora_commander_next", true));
        assert!(matches_entry(r"cmd /c tools\start-broker.cmd", "start-broker.cmd", false));
        assert!(!matches_entry("cmd /c start-broker.cmd.bak", "start-broker.cmd", false));
        assert!(super::LAUNCHERS.contains(&"start-tunnel-command.cmd"));
        assert!(matches_entry(r"cmd /c tools\start-tunnel-command.cmd", "start-tunnel-command.cmd", false));
        assert!(!matches_entry("cmd /c start-tunnel-command.cmd.bak", "start-tunnel-command.cmd", false));
        assert!(super::LAUNCHERS.contains(&"start-tunnel-screen.cmd"));
        assert!(matches_entry(r"cmd /c tools\start-tunnel-screen.cmd", "start-tunnel-screen.cmd", false));
        assert!(!matches_entry("cmd /c start-tunnel-screen.cmd.bak", "start-tunnel-screen.cmd", false));
        assert!(super::LAUNCHERS.contains(&"start-tunnel-window-action.cmd"));
        assert!(matches_entry(r"cmd /c tools\start-tunnel-window-action.cmd", "start-tunnel-window-action.cmd", false));
        assert!(!matches_entry("cmd /c start-tunnel-window-action.cmd.bak", "start-tunnel-window-action.cmd", false));
    }

    #[test]
    fn refuses_active_or_unobservable_runtime_without_returning_process_data() {
        let mut data = json!({
            "checkout": r"D:\Synthetic",
            "own_pids": [10],
            "processes": [{"name": "python.exe", "pid": 10,
                "executable_path": null, "command_line": null}],
            "broker_task": {"query": "listed", "name": r"\SoraCommander Broker mode",
                "state": "localized", "numeric_exit": 0, "numeric_state": 3},
            "muse_task": {"query": "missing"},
            "journal": "acquired",
        });
        let run = |value: &serde_json::Value| verify_idle(value.to_string().as_bytes());
        assert_eq!(run(&data).unwrap()["idle_verified"], false);
        data["processes"][0] = json!({"name":"Tunnel-Client-Runtime.exe", "pid":11,
            "executable_path":null, "command_line":null});
        assert_eq!(run(&data).unwrap_err(), "Processes still running or could not be inspected.");
        data["processes"][0] = json!({"name":"python.exe", "pid":10,
            "executable_path":null, "command_line":null});
        data["journal"] = "held".into();
        assert_eq!(run(&data).unwrap_err(), "Owner journal is held or could not be checked.");
        data["broker_task"]["state"] = "running".into();
        assert_eq!(run(&data).unwrap_err(), "A logon task is active.");
        data["processes"][0]["pid"] = 11.into();
        data["processes"][0]["command_line"] = "python -m sora_commander_next.stdio_main".into();
        assert_eq!(run(&data).unwrap_err(), "Processes still running or could not be inspected.");
    }
}
