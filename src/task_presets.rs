//! The startup preset catalog stores command descriptions as inert data.
use crate::broker_wire::effect_plan::CommandWait;
use crate::read_files::DosPath;
use crate::read_files::allowed_roots_config::{OwnerSetting, read_owner_setting};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) const MAX_BYTES: usize = 65_536;
const INVALID: &str = "Invalid or inaccessible task preset file.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskFile {
    tasks: Vec<TaskPreset>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPreset {
    name: String,
    description: String,
    cwd: String,
    executable: String,
    argv: Vec<String>,
    timeout: f64,
    output_limit: u32,
}

impl TaskPreset {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn cwd(&self) -> &str {
        &self.cwd
    }

    pub(crate) fn command_wait<'a>(
        &'a self, name: &str, wait_seconds: f64, request_id: &'a str,
    ) -> Option<CommandWait<'a>> {
        if self.name != name || !self.valid() {
            return None;
        }
        Some(CommandWait {
            executable: &self.executable, argv: &self.argv, cwd: &self.cwd,
            timeout: self.timeout, output_limit: self.output_limit, wait_seconds, request_id,
        })
    }

    fn valid(&self) -> bool {
        let name = self.name.as_bytes();
        let ascii_word = |c: u8| c.is_ascii_digit() || c.is_ascii_lowercase();
        if !(1..=40).contains(&name.len()) || !ascii_word(name[0])
            || !name.iter().all(|&c| ascii_word(c) || c == b'-')
            || !(1..=200).contains(&self.description.chars().count())
            || self.description.chars().any(char::is_control)
        {
            return false;
        }
        valid_command_shape(&self.executable, &self.cwd, &self.argv, self.timeout, self.output_limit)
    }
}

pub(crate) fn valid_command_shape(
    executable: &str, cwd: &str, argv: &[String], timeout: f64, output_limit: u32,
) -> bool {
    if DosPath::parse(cwd).is_err() || DosPath::parse(executable).is_err()
        || !(0.01..=3600.0).contains(&timeout)
        || !(128..=65_536).contains(&output_limit)
        || argv.len() > 128
    {
        return false;
    }
    let executable = executable.to_ascii_lowercase();
    let batch = executable.ends_with(".bat") || executable.ends_with(".cmd");
    argv.iter().all(|arg| {
        !arg.contains('\0') && arg.chars().count() <= 8192
            && (!batch || !arg.contains(['&', '|', '<', '>', '^', '%', '!', '"', '\r', '\n']))
    })
}

/// Open only the fixed Owner tasks file and validate the startup snapshot.
pub fn load_owner_presets(profile: &str) -> Result<Vec<TaskPreset>, &'static str> {
    match read_owner_setting(profile, OwnerSetting::Tasks) {
        Ok(None) => Ok(Vec::new()),
        Ok(Some(bytes)) => parse(&bytes).map_err(|_| "invalid task presets"),
        Err(error) => Err(error.reason),
    }
}

/// The fixed Owner file used by load_owner_presets, independent of explicit presets.
pub(crate) fn owner_presets_path(profile: &Path) -> PathBuf {
    profile.join(".config").join("sora-commander").join(OwnerSetting::Tasks.spec().0)
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<TaskPreset>, &'static str> {
    if bytes.len() > MAX_BYTES {
        return Err(INVALID);
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let file: TaskFile = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    if !(1..=32).contains(&file.tasks.len()) {
        return Err(INVALID);
    }
    let mut names = HashSet::with_capacity(file.tasks.len());
    if !file.tasks.iter().all(|task| task.valid() && names.insert(task.name.as_str())) {
        return Err(INVALID);
    }
    Ok(file.tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn candidate() -> Value {
        json!({"name": "example", "description": "Synthetic", "cwd": "D:\\Work",
               "executable": "D:\\Work\\test.EXE", "argv": ["one", ""],
               "timeout": 0.01, "output_limit": 128})
    }

    fn document(tasks: &[Value]) -> Vec<u8> {
        serde_json::to_vec(&json!({"tasks": tasks})).unwrap()
    }

    #[test]
    fn accepts_bom_and_preserves_fields_and_order() {
        let mut high = candidate();
        high["name"] = json!("second-task");
        high["timeout"] = json!(3600);
        high["output_limit"] = json!(65536);
        let bytes = [b"\xef\xbb\xbf".as_slice(), &document(&[candidate(), high])].concat();
        let data = parse(&bytes).unwrap();
        assert_eq!(data[0].name, "example");
        assert_eq!(data[1].argv, ["one", ""]);
        assert_eq!(data[1].output_limit, 65_536);
    }

    #[test]
    fn refuses_invalid_or_partial_configuration() {
        assert!(parse(&document(&[])).is_err());
        assert!(parse(&document(&[candidate(), candidate()])).is_err());
        let duplicate = br#"{"tasks":[],"tasks":[]}"#;
        assert!(parse(duplicate).is_err());
        assert!(parse(&vec![b' '; MAX_BYTES + 1]).is_err());
        for (key, value) in [
            ("timeout", json!(true)), ("timeout", json!(3600.01)),
            ("output_limit", json!(127)), ("output_limit", json!(256.5)),
            ("argv", json!(["\0"])), ("argv", json!(vec!["test"; 129])),
            ("cwd", json!("D:\\Temp\\..\\Work")), ("unknown", json!(0)),
        ] {
            let mut invalid = candidate();
            invalid[key] = value;
            assert!(parse(&document(&[invalid])).is_err(), "{key}");
        }
        let mut invalid_batch = candidate();
        invalid_batch["executable"] = json!("D:\\Work\\example.CMD");
        invalid_batch["argv"] = json!(["bad%value"]);
        assert!(parse(&document(&[invalid_batch])).is_err());
    }
}
