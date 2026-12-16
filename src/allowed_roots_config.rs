//! Read-once policy construction from an Owner configuration snapshot.
use super::{COMPONENT_NOT_FOUND, DosPath, EntryKind, MAX_ROOTS, Walk, check_root, denied_name};
use crate::launch_checks::AllowedRoots;
use std::io::Read;
use std::time::SystemTime;
use super::{Identity, identity};

const MAX_CONFIG_BYTES: usize = 65_536;
const CONFIG_UNAVAILABLE: &str = "configuration unavailable or invalid";
const INACCESSIBLE: &str = "folder inaccessible, linked or not a directory";

pub enum ConfigSource<'a> {
    Missing,
    Bytes(&'a [u8]),
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub line: usize,
    pub reason: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AllowedRootsConfig {
    full: Vec<String>,
    read_only: Vec<String>,
    skipped: Vec<usize>,
    default_checkout: bool,
}

struct CheckedPath {
    volume: String,
    missing: bool,
}

impl AllowedRootsConfig {
    pub fn startup(checkout: &str, source: ConfigSource<'_>) -> Result<Self, ConfigError> {
        Self::load_with(checkout, source, inspect)
    }

    /// Read the one fixed Owner configuration path at startup.
    pub fn read_startup(checkout: &str, profile: &str) -> Result<Self, ConfigError> {
        let fallback = Self::checkout_only(checkout, inspect)?;
        match read_owner_setting(profile, OwnerSetting::AllowedRoots)? {
            Some(bytes) => Self::startup(checkout, ConfigSource::Bytes(&bytes)),
            None => Ok(fallback),
        }
    }

    pub fn full(&self) -> &[String] { &self.full }
    pub fn read_only(&self) -> &[String] { &self.read_only }
    pub fn skipped(&self) -> &[usize] { &self.skipped }
    pub(crate) fn defaults_to_checkout(&self) -> bool { self.default_checkout }

    pub fn launch_report(result: Result<Self, ConfigError>) -> AllowedRoots {
        match result {
            Ok(roots) if roots.skipped.is_empty() => AllowedRoots::Valid,
            Ok(roots) => AllowedRoots::Skipped(roots.skipped),
            Err(error) => AllowedRoots::Refused { line: error.line, reason: error.reason },
        }
    }

    fn checkout_only(
        checkout: &str, check: impl FnOnce(&DosPath) -> Result<CheckedPath, &'static str>,
    ) -> Result<Self, ConfigError> {
        let root = parse_path(checkout, 0)?;
        let checked = check(&root).map_err(|reason| error(0, reason))?;
        if checked.missing {
            return Err(error(0, INACCESSIBLE));
        }
        Ok(Self { full: vec![local_path(&root)], read_only: vec![], skipped: vec![], default_checkout: true })
    }

    fn load_with(
        checkout: &str,
        source: ConfigSource<'_>,
        mut check: impl FnMut(&DosPath) -> Result<CheckedPath, &'static str>,
    ) -> Result<Self, ConfigError> {
        let bytes = match source {
            ConfigSource::Unavailable => return Err(error(0, "configuration unavailable or invalid")),
            ConfigSource::Missing => return Self::checkout_only(checkout, check),
            ConfigSource::Bytes(bytes) => bytes,
        };
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(error(0, "configuration too large"));
        }
        let text = std::str::from_utf8(bytes).map_err(|invalid| {
            let line = bytes[..invalid.valid_up_to()].iter().filter(|&&byte| byte == b'\n').count() + 1;
            error(line, "invalid UTF-8")
        })?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n");
        let mut config = Self { full: Vec::new(), read_only: Vec::new(), skipped: Vec::new(), default_checkout: false };
        let (mut configured_full, mut configured_read) = (Vec::new(), Vec::new());

        // Match Python splitlines, including a CRLF being one separator.
        for (index, value) in text.split(|c| matches!(c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' |
            '\u{85}' | '\u{2028}' | '\u{2029}'
        )).enumerate() {
            let line = index + 1;
            let value = value.trim();
            if value.is_empty() || value.starts_with('#') { continue; }
            let read_only = value.strip_prefix("read:");
            let path = parse_path(read_only.map_or(value, str::trim_start), line)?;
            let checked = check(&path).map_err(|reason| error(line, reason))?;
            let folded = path.folded();
            let current_count = config.full.len() + config.read_only.len();
            let (same, other, destination) = if read_only.is_some() {
                (&mut configured_read, &configured_full, &mut config.read_only)
            } else {
                (&mut configured_full, &configured_read, &mut config.full)
            };
            if other.iter().any(|(path, volume): &(DosPath, String)|
                overlaps(&folded, &checked.volume, path, volume))
            {
                return Err(error(line, "full and read-only folders overlap"));
            }
            same.push((folded, checked.volume));
            if checked.missing {
                config.skipped.push(line);
                continue;
            }
            if current_count == MAX_ROOTS {
                return Err(error(line, "more than 16 folders"));
            }
            destination.push(local_path(&path));
        }
        if config.full.is_empty() && config.read_only.is_empty() {
            return Err(error(0, "no folders configured"));
        }
        Ok(config)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum OwnerSetting {
    AllowedRoots,
    Language,
    Tasks,
    TunnelId,
    TunnelKey,
    TunnelRoots,
    TunnelCommandRoots,
    TunnelScreenApp,
    TunnelScreenApps,
    TunnelClient,
}

impl OwnerSetting {
    pub(crate) const ALL: [Self; 3] = [Self::AllowedRoots, Self::Language, Self::Tasks];

    pub(crate) fn spec(self) -> (&'static str, usize) {
        match self {
            Self::AllowedRoots => ("allowed-roots.txt", MAX_CONFIG_BYTES),
            Self::Language => ("language.txt", 256),
            Self::Tasks => ("tasks.json", crate::task_presets::MAX_BYTES),
            Self::TunnelId => ("tunnel-rust-id.txt", 256),
            Self::TunnelKey => ("tunnel-rust.key", 8192),
            Self::TunnelRoots => ("tunnel-rust-roots.txt", 16384),
            Self::TunnelCommandRoots => ("tunnel-rust-command-roots.txt", 16384),
            Self::TunnelScreenApp => ("tunnel-rust-screen-app.txt", 1024),
            Self::TunnelScreenApps => ("tunnel-rust-screen-apps.txt", 1024),
            Self::TunnelClient => ("tunnel-rust-client.txt", 1024),
        }
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct OwnerFileRecord {
    pub(super) bytes: Vec<u8>,
    file_id: Identity,
    size: u64,
    modified: SystemTime,
}

pub(crate) fn read_owner_setting(profile: &str, setting: OwnerSetting) -> Result<Option<Vec<u8>>, ConfigError> {
    Ok(read_owner_record(profile, setting)?.map(|record| record.bytes))
}

pub(crate) fn read_owner_record(profile: &str, setting: OwnerSetting) -> Result<Option<OwnerFileRecord>, ConfigError> {
    let (filename, cap) = setting.spec();
    let unavailable = || error(0, CONFIG_UNAVAILABLE);
    let Some(walk) = owner_folder(profile)? else { return Ok(None) };
    read_config_record(&walk, filename, cap).map_err(|reason| {
        if reason == "configuration changed while reading" { error(0, reason) } else { unavailable() }
    })
}

fn owner_folder(profile: &str) -> Result<Option<Walk>, ConfigError> {
    let unavailable = || error(0, CONFIG_UNAVAILABLE);
    let path = DosPath::parse(profile).map_err(|_| unavailable())?;
    if path.parts.is_empty() {
        return Err(unavailable());
    }
    let mut walk = Walk::new(&path).map_err(|_| unavailable())?;
    for component in path.parts.iter().map(String::as_str).chain([".config", "sora-commander"]) {
        match walk.descend(component) {
            Ok(()) => {}
            Err(COMPONENT_NOT_FOUND) => return Ok(None),
            Err(_) => return Err(unavailable()),
        }
    }

    Ok(Some(walk))
}

pub(crate) fn open_tunnel_key(profile: &str) -> Result<Option<(Walk, std::fs::File, Vec<u8>)>, ConfigError> {
    let Some(walk) = owner_folder(profile)? else { return Ok(None) };
    let (filename, cap) = OwnerSetting::TunnelKey.spec();
    let file = match walk.open_child(filename, EntryKind::File, 0) {
        Ok(file) => file,
        Err(COMPONENT_NOT_FOUND) => return Ok(None),
        Err(_) => return Err(error(0, CONFIG_UNAVAILABLE)),
    };
    let record = read_open_config(&file, cap).map_err(|reason| error(0, reason))?;
    Ok(Some((walk, file, record.bytes)))
}

pub(super) fn read_config_record(
    folder: &Walk, filename: &str, cap: usize,
) -> Result<Option<OwnerFileRecord>, &'static str> {
    let file = match folder.open_child(filename, EntryKind::File, 0) {
        Ok(file) => file,
        Err(COMPONENT_NOT_FOUND) => return Ok(None),
        Err(reason) => return Err(reason),
    };
    read_open_config(&file, cap).map(Some)
}

fn read_open_config(file: &std::fs::File, cap: usize) -> Result<OwnerFileRecord, &'static str> {
    let file_id = identity(file)?;
    let before = file.metadata().map_err(|_| CONFIG_UNAVAILABLE)?;
    let modified = before.modified().map_err(|_| CONFIG_UNAVAILABLE)?;
    let mut bytes = Vec::new();
    file.take((cap + 1) as u64).read_to_end(&mut bytes)
        .map_err(|_| CONFIG_UNAVAILABLE)?;
    let after = file.metadata().map_err(|_| CONFIG_UNAVAILABLE)?;
    if before.len() != after.len() || after.modified().map_err(|_| CONFIG_UNAVAILABLE)? != modified {
        return Err("configuration changed while reading");
    }
    Ok(OwnerFileRecord { bytes, file_id, size: before.len(), modified })
}

fn error(line: usize, reason: &'static str) -> ConfigError {
    ConfigError { line, reason }
}

fn local_path(path: &DosPath) -> String {
    format!("{}{}", path.drive_root(), path.parts.join("\\"))
}

fn parse_path(value: &str, line: usize) -> Result<DosPath, ConfigError> {
    let (prefix, rest) = value.split_at_checked(3).ok_or(error(line, "absolute local path required"))?;
    let rest = rest.split(['\\', '/']).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\\");
    let path = DosPath::parse(&format!("{prefix}{rest}")).map_err(|_| error(line, "absolute local path required"))?;
    if path.parts.is_empty() { return Err(error(line, "drive root refused")); }
    if path.parts.iter().any(|name| denied_name(name)) {
        return Err(error(line, "protected path name"));
    }
    Ok(path)
}

fn inspect(path: &DosPath) -> Result<CheckedPath, &'static str> {
    check_root(path).map_err(|_| "protected system or user folder")?;
    let mut walk = Walk::new(path).map_err(|_| INACCESSIBLE)?;
    for part in &path.parts {
        match walk.descend(part) {
            Ok(()) => {}
            Err(COMPONENT_NOT_FOUND) => return Ok(CheckedPath { volume: walk.volume, missing: true }),
            Err(_) => return Err(INACCESSIBLE),
        }
    }
    Ok(CheckedPath { volume: walk.volume, missing: false })
}

fn overlaps(left: &DosPath, volume: &str, right: &DosPath, other_volume: &str) -> bool {
    if left.drive != right.drive && !volume.eq_ignore_ascii_case(other_volume) {
        return false;
    }
    left.parts.starts_with(&right.parts) || right.parts.starts_with(&left.parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_checks::LaunchCheck;
    use std::path::Path;

    const CHECKOUT: &str = r"D:\Synthetic\checkout";

    #[test]
    fn tunnel_roots_is_not_a_regular_owner_setting() {
        assert_eq!(OwnerSetting::TunnelRoots.spec(), ("tunnel-rust-roots.txt", 16384));
        assert!(!OwnerSetting::ALL.iter().any(|setting| matches!(setting, OwnerSetting::TunnelRoots)));
        assert_eq!(OwnerSetting::TunnelCommandRoots.spec(), ("tunnel-rust-command-roots.txt", 16384));
        assert!(!OwnerSetting::ALL.iter().any(|setting| matches!(setting, OwnerSetting::TunnelCommandRoots)));
        assert_eq!(OwnerSetting::TunnelScreenApp.spec(), ("tunnel-rust-screen-app.txt", 1024));
        assert!(!OwnerSetting::ALL.iter().any(|setting| matches!(setting, OwnerSetting::TunnelScreenApp)));
        assert_eq!(OwnerSetting::TunnelClient.spec(), ("tunnel-rust-client.txt", 1024));
        assert!(!OwnerSetting::ALL.iter().any(|setting| matches!(setting, OwnerSetting::TunnelClient)));
    }

    fn fake(path: &DosPath) -> Result<CheckedPath, &'static str> {
        if path.parts.iter().any(|part| part == "denied") { return Err(INACCESSIBLE); }
        Ok(CheckedPath { volume:"mock-volume".into(), missing:path.parts.iter().any(|part| part == "missing") })
    }

    fn parse(data: &[u8]) -> Result<AllowedRootsConfig, ConfigError> {
        AllowedRootsConfig::load_with(CHECKOUT, ConfigSource::Bytes(data), fake)
    }

    #[test]
    fn startup_report_preserves_full_read_only_and_skipped_number_without_showing_paths() {
        let input = b"\xef\xbb\xbf# comment\r\nD:\\full\r\nread:   D:\\read\r\nD:\\missing\r\n";
        let config = parse(input).unwrap();
        assert_eq!(config.full(), [r"D:\full"]);
        assert_eq!(parse(b"D:\\full\\").unwrap().full(), [r"D:\full"]);
        assert_eq!(config.read_only(), [r"D:\read"]);
        assert_eq!(config.skipped(), [4]);

        for (result, code, lines) in [
            (parse(b"D:\\full\n"), 0, vec![]),
            (parse(input), 8, vec!["4: folder does not exist"]),
            (parse(b"D:\\full\nD:\\denied\n"), 9, vec!["2: folder inaccessible, linked or not a directory"]),
        ] {
            let report = LaunchCheck::parse(["--allowed-roots"]).unwrap().evaluate(
                Path::new(CHECKOUT), |_| unreachable!(), || AllowedRootsConfig::launch_report(result));
            assert_eq!(report.exit_code, code);
            assert_eq!(report.lines, lines);
        }
    }

    #[test]
    fn refusal_never_falls_back_and_skipped_roots_still_reserve_their_mode() {
        let fallback = AllowedRootsConfig::load_with(CHECKOUT, ConfigSource::Missing, fake).unwrap();
        assert_eq!(fallback.full(), [CHECKOUT]);
        assert_eq!(AllowedRootsConfig::load_with(CHECKOUT, ConfigSource::Unavailable, |_| unreachable!()),
            Err(error(0, "configuration unavailable or invalid")));
        let denied = b"D:\\full\nD:\\missing\nREAD: D:\\wrong\n";
        assert_eq!(parse(denied), Err(error(3, "absolute local path required")));
        assert_eq!(parse(b"D:\\full\nread: X:\\FULL\\sub\n"),
            Err(error(2, "full and read-only folders overlap")));
        assert_eq!(parse(b"D:\\full\nD:\\missing\nread: X:\\missing\\child\n"),
            Err(error(3, "full and read-only folders overlap")));
        assert_eq!(parse(b"read: D:\\missing\n"), Err(error(0, "no folders configured")));
        assert_eq!(parse(b"# general\n\xff"), Err(error(2, "invalid UTF-8")));
        assert_eq!(parse(&vec![b' '; MAX_CONFIG_BYTES + 1]), Err(error(0, "configuration too large")));
        let mut list = (0..16).map(|id| format!("D:\\project-{id}\n")).collect::<String>();
        list.push_str("D:\\missing\n");
        assert_eq!(parse(list.as_bytes()).unwrap().skipped(), [17]);
        list.push_str("read: D:\\another\n");
        assert_eq!(parse(list.as_bytes()), Err(error(18, "more than 16 folders")));
    }
}
