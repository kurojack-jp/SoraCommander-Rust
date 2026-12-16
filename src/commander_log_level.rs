//! Severity of saved local Commander diagnostics, not an authorization setting.
use serde::{Deserialize,Serialize};
use std::ffi::OsStr;

pub(crate) const ENV: &str = "SORA_LOG_LEVEL";

#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Serialize,Deserialize,Default)]
#[serde(rename_all="UPPERCASE")]
pub(crate) enum Level { Debug, #[default] Info, Warn, Error }

impl Level {
    pub(crate) fn parse(value: Option<&OsStr>) -> Self {
        let Some(value) = value.and_then(OsStr::to_str) else { return Self::Info; };
        if value.eq_ignore_ascii_case("debug") { Self::Debug }
        else if value.eq_ignore_ascii_case("warn") || value.eq_ignore_ascii_case("warning") { Self::Warn }
        else if value.eq_ignore_ascii_case("error") { Self::Error }
        else { Self::Info }
    }

    pub(crate) fn allows(self, event:Self) -> bool { event>=self }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Debug=>"DEBUG", Self::Info=>"INFO", Self::Warn=>"WARN", Self::Error=>"ERROR",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn log_levels_filter_from_the_threshold_and_default_to_info() {
        assert_eq!(Level::parse(None),Level::Info);
        assert_eq!(Level::parse(Some(OsStr::new("off"))),Level::Info);
        assert_eq!(Level::parse(Some(OsStr::new("warning"))),Level::Warn);
        assert_eq!(Level::parse(Some(OsStr::new("dEbUg"))),Level::Debug);
        assert_eq!(Level::parse(Some(OsStr::new("ERROR"))),Level::Error);
        for (i, threshold) in [Level::Debug,Level::Info,Level::Warn,Level::Error].into_iter().enumerate() {
            for (j,event) in [Level::Debug,Level::Info,Level::Warn,Level::Error].into_iter().enumerate() {
                assert_eq!(threshold.allows(event),j>=i);
            }
        }
    }
}

