//! Local Rust installation and Owner configuration diagnostics.
use crate::read_files::allowed_roots_config::{AllowedRootsConfig, OwnerSetting, read_owner_record, read_owner_setting};
use crate::task_presets;
use std::path::Path;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language { En, Ja }

impl Language {
    pub fn parse(value: &str) -> Option<Self> {
        match value { "en" => Some(Self::En), "ja" => Some(Self::Ja), _ => None }
    }

    fn label(self) -> &'static str {
        match self { Self::En => "en", Self::Ja => "ja" }
    }

    fn ui_default() -> Self {
        // SAFETY: no arguments or pointers; the API returns the user's LANGID.
        if unsafe { GetUserDefaultUILanguage() } & 0x3ff == 0x11 { Self::Ja } else { Self::En }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level { Pass, Warn, Hold }

struct Report {
    language: Language,
    lines: Vec<String>,
    hold: bool,
}

impl Report {
    fn push(&mut self, level: Level, english: &str, japanese: &str, detail: &str) {
        let status = match level { Level::Pass => "PASS", Level::Warn => "WARN", Level::Hold => "HOLD" };
        let name = if self.language == Language::Ja { japanese } else { english };
        self.lines.push(format!("[{status}] {name}: {detail}"));
        self.hold |= level == Level::Hold;
    }
}

/// Run independent diagnostics. The only file inputs are fixed Owner settings.
pub fn inspect(checkout: &str, profile: Option<&str>, output_language: Option<Language>) -> (u8, Vec<String>) {
    let selected = configured_language(profile);
    let mut report = Report {
        language: output_language.unwrap_or_else(|| selected.map_or(Language::En, |(language, _)| language)),
        lines: Vec::new(), hold: false,
    };
    if std::env::current_exe().is_ok_and(|path| path.is_file()) {
        report.push(Level::Pass, "Runtime", "\u{5b9f}\u{884c}\u{74b0}\u{5883}", "Rust / Windows");
    } else {
        report.push(Level::Hold, "Runtime", "\u{5b9f}\u{884c}\u{74b0}\u{5883}", "executable unavailable");
    }

    let suspect = Path::new(checkout).components().skip(1).any(|part| {
        let value = part.as_os_str().to_string_lossy();
        value.starts_with('.') || value.eq_ignore_ascii_case("temp") || value.eq_ignore_ascii_case("tmp")
    });
    let (level, detail) = if suspect { (Level::Warn, "temporary or hidden path") } else { (Level::Pass, "ok") };
    report.push(level, "Location", "\u{914d}\u{7f6e}\u{5834}\u{6240}", detail);

    let roots = profile.ok_or_else(|| "line 0: configuration unavailable or invalid".to_owned())
        .and_then(|profile| AllowedRootsConfig::read_startup(checkout, profile)
            .map_err(|error| format!("line {}: {}", error.line, error.reason)));
    let (level, detail) = match roots {
        Ok(roots) if roots.defaults_to_checkout() => (Level::Warn, "checkout default".to_owned()),
        Ok(roots) if !roots.skipped().is_empty() => (Level::Warn, "missing folders skipped".to_owned()),
        Ok(_) => (Level::Pass, "ok".to_owned()),
        Err(reason) => (Level::Hold, reason),
    };
    report.push(level, "Allowed folders", "\u{8a31}\u{53ef}\u{30d5}\u{30a9}\u{30eb}\u{30c0}", &detail);

    match selected {
        Ok((language, source)) => report.push(
            Level::Pass, "Language", "\u{8a00}\u{8a9e}", &format!("{} ({source})", language.label()),
        ),
        Err(reason) => report.push(Level::Hold, "Language", "\u{8a00}\u{8a9e}", reason),
    }

    let tasks = profile.map_or(Ok(Vec::new()), task_presets::load_owner_presets)
        .map(|tasks| if tasks.is_empty() { "off" } else { "ok" });
    let (level, detail) = match tasks { Ok(detail) => (Level::Pass, detail), Err(reason) => (Level::Hold, reason) };
    report.push(level, "Task presets", "\u{30bf}\u{30b9}\u{30af}\u{30d7}\u{30ea}\u{30bb}\u{30c3}\u{30c8}", detail);

    (u8::from(report.hold), report.lines)
}

pub(crate) fn configured_language(profile: Option<&str>) -> Result<(Language, &'static str), &'static str> {
    match profile {
        None => Ok((Language::ui_default(), "windows")),
        Some(profile) => match read_owner_setting(profile, OwnerSetting::Language) {
            Ok(None) => Ok((Language::ui_default(), "windows")),
            Ok(Some(bytes)) => parse_language(&bytes).map(|lang| (lang, "file")),
            Err(_) => Err("language.txt could not be read"),
        },
    }
}

pub(crate) fn parse_language(bytes: &[u8]) -> Result<Language, &'static str> {
    if bytes.len() > 256 { return Err("language.txt is too large"); }
    let text = std::str::from_utf8(bytes).map_err(|_| "language.txt is not UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut options = text.split(|c| matches!(c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )).map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'));
    match (options.next().and_then(Language::parse), options.next()) {
        (Some(language), None) => Ok(language),
        _ => Err("language.txt must hold exactly one line: en or ja"),
    }
}


/// Check the same fixed files as startup and report only counts and reasons.
pub fn check_config(checkout: &str, profile: Option<&str>) -> (u8, Vec<String>) {
    let names = ["allowed-roots.txt", "language.txt", "tasks.json"];
    let Some(profile) = profile else {
        return (1, names.map(|name| format!("[HOLD] {name}: Configuration unavailable.")).into());
    };
    let mut lines = Vec::new();
    let mut held = false;
    let mut report = |name, result: Result<(Vec<String>, bool), String>| {
        match result {
            Ok((details, missing)) => {
                let status = if missing && name == names[0] { "WARN" } else { "PASS" };
                let mut details = details.into_iter();
                if let Some(detail) = details.next() {
                    lines.push(format!("[{status}] {name}: {detail}"));
                }
                lines.extend(details.map(|detail| format!("[WARN] {name}: {detail}")));
            }
            Err(reason) => {
                held = true;
                lines.push(format!("[HOLD] {name}: {reason}"));
            }
        }
    };
    report(names[0], checked_setting(profile, OwnerSetting::AllowedRoots, || {
        let roots = AllowedRootsConfig::read_startup(checkout, profile)
            .map_err(|error| format!("line {}: {}", error.line, error.reason))?;
        let mut details = vec![format!("{} full, {} read-only", roots.full().len(), roots.read_only().len())];
        details.extend(roots.skipped().iter().map(|line| format!("allowed-roots line {line}: folder does not exist")));
        Ok(details)
    }));
    report(names[1], checked_setting(profile, OwnerSetting::Language, || {
        configured_language(Some(profile)).map(|(language, source)| vec![format!("{} ({source})", language.label())])
            .map_err(str::to_owned)
    }));
    report(names[2], checked_setting(profile, OwnerSetting::Tasks, || {
        task_presets::load_owner_presets(profile).map(|tasks| vec![format!("{} tasks", tasks.len())])
            .map_err(str::to_owned)
    }));
    (u8::from(held), lines)
}

fn checked_setting(
    profile: &str, setting: OwnerSetting, validate: impl FnOnce() -> Result<Vec<String>, String>,
) -> Result<(Vec<String>, bool), String> {
    let read = || read_owner_record(profile, setting).map_err(|error| error.reason.to_owned());
    let before = read()?;
    let details = validate()?;
    if before != read()? {
        return Err("Configuration changed while checking.".into());
    }
    Ok((details, before.is_none()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_options_are_utf8_bounded_and_exact() {
        assert_eq!(parse_language(b"\xef\xbb\xbf# locale\r\nja\r\n"), Ok(Language::Ja));
        assert_eq!(parse_language(b"en\n"), Ok(Language::En));
        for bytes in [b"JA".as_slice(), b"en\nja", b"# comment", b"\xff"] {
            assert!(parse_language(bytes).is_err());
        }
        let mut exact = b"ja\n#".to_vec();
        exact.resize(256, b'x');
        assert_eq!(parse_language(&exact), Ok(Language::Ja));
        exact.push(b'x');
        assert_eq!(parse_language(&exact), Err("language.txt is too large"));
    }
}
