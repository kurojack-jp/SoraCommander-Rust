//! Data-only preparation and comparison for an HTTPS Git upstream check.
use serde_json::{Value, json};

pub(crate) const MAX_OUTPUT: usize = 65_536;

pub struct GitRemoteCheck<'a> {
    upstream: &'a str,
    reference: String,
}

impl<'a> GitRemoteCheck<'a> {
    /// Use the branch and a bounded config snapshot from an independently
    /// checked local repository. Neither reads nor external calls occur here.
    pub fn prepare(branch: &str, reference: &str, config: &'a [u8]) -> Result<Self, &'static str> {
        if reference.is_empty() || reference.len() > 200 || reference.starts_with('-')
            || reference.contains("..")
            || !reference.bytes().all(|c| c.is_ascii_alphanumeric() || b"._/@^~-".contains(&c))
        {
            return Err("INVALID_REF");
        }
        let entries = utf8_output(config, "REMOTE_CONFIG_INVALID")?;
        let branch_key = format!("branch.{branch}.remote");
        let remote = config_value(entries, &branch_key)?.filter(|name| !name.is_empty()).ok_or("NO_UPSTREAM")?;
        let remote_key = format!("remote.{remote}.url");
        let upstream = config_value(entries, &remote_key)?.filter(|url| !url.is_empty()).ok_or("NO_UPSTREAM")?;
        if !valid_https(upstream) {
            return Err("HTTPS_UPSTREAM_REQUIRED");
        }
        let reference = if reference.starts_with("refs/") {
            reference.to_owned()
        } else {
            format!("refs/heads/{reference}")
        };
        Ok(Self { upstream, reference })
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// The upstream is needed by the checked transport. Do not display
    /// it to the requester or return it as part of a comparison.
    pub fn upstream(&self) -> &str {
        self.upstream
    }

    /// Compare bounded output from an exact local rev-parse and ls-remote.
    /// A malformed or unconfirmed result is never equivalent to a mismatch.
    pub fn compare(&self, local: &[u8], remote: &[u8]) -> Result<Value, &'static str> {
        let local = utf8_output(local, "LOCAL_REF_INVALID")?.trim_ascii();
        if !git_hash(local) {
            return Err("LOCAL_REF_INVALID");
        }
        let remote = utf8_output(remote, "REMOTE_READ_FAILED")?;
        let mut lines = remote.lines();
        let (hash, reference) = lines.next().and_then(|row| row.split_once('\t')).ok_or("REMOTE_REF_AMBIGUOUS")?;
        if lines.next().is_some() || reference != self.reference || !git_hash(hash) {
            return Err("REMOTE_REF_AMBIGUOUS");
        }
        Ok(json!({"local_sha":local,"remote_sha":hash,"matches":local == hash}))
    }
}

fn utf8_output<'a>(data: &'a [u8], invalid: &'static str) -> Result<&'a str, &'static str> {
    if data.len() > MAX_OUTPUT { return Err(invalid); }
    std::str::from_utf8(data).map_err(|_| invalid)
}

fn config_value<'a>(config: &'a str, wanted: &str) -> Result<Option<&'a str>, &'static str> {
    let mut found = None;
    for entry in config.split_terminator('\0') {
        let (key, value) = entry.split_once('\n').ok_or("REMOTE_CONFIG_INVALID")?;
        if key == wanted && found.replace(value).is_some() {
            return Err("REMOTE_CONFIG_INVALID");
        }
    }
    Ok(found)
}

pub(crate) fn git_hash(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn valid_https(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else { return false };
    if rest.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '\\' | '?' | '#')) {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|number| number > 0) && p.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &[u8] = b"branch.main.remote\norigin\0remote.origin.url\nhttps://example.invalid:8443/project.git\0";

    #[test]
    fn remote_comparison_selects_current_https_upstream_and_checks_ref_and_hashes() {
        let check = GitRemoteCheck::prepare("main", "release-1", CONFIG).unwrap();
        assert_eq!(check.reference(), "refs/heads/release-1");
        assert_eq!(check.upstream(), "https://example.invalid:8443/project.git");
        let local = "a".repeat(40);
        let other = "b".repeat(40);
        let returned = |hash, reference| format!("{hash}\t{reference}\n");
        let exact = returned(&local, check.reference());
        assert_eq!(check.compare(local.as_bytes(), exact.as_bytes()).unwrap()["matches"], true);
        let different = returned(&other, check.reference());
        let mismatch = check.compare(local.as_bytes(), different.as_bytes()).unwrap();
        assert_eq!(mismatch, json!({"local_sha":local,"remote_sha":other,"matches":false}));
        for remote in [
            String::new(), format!("{exact}{different}"), returned(&local, "refs/heads/other"),
            returned(&"x".repeat(40), check.reference()),
        ] {
            assert_eq!(check.compare(local.as_bytes(), remote.as_bytes()), Err("REMOTE_REF_AMBIGUOUS"));
        }
        assert_eq!(check.compare(b"unconfirmed", exact.as_bytes()), Err("LOCAL_REF_INVALID"));
        assert_eq!(GitRemoteCheck::prepare("main", "refs/tags/v1", CONFIG).unwrap().reference(), "refs/tags/v1");
        assert!(matches!(GitRemoteCheck::prepare("other", "main", CONFIG), Err("NO_UPSTREAM")));
        for bad in ["-main", "foo..bar", "main:other", "main\n"] {
            assert!(matches!(GitRemoteCheck::prepare("main", bad, CONFIG), Err("INVALID_REF")));
        }
    }

    #[test]
    fn credential_like_and_ambiguous_upstreams_fail_with_fixed_messages() {
        for url in ["https://fixture-user:fixture-secret@example.invalid/x",
                    "https://example.invalid/x?token=fixture", "ssh://example.invalid/x",
                    "https://example.invalid\\fixture"] {
            let config = format!("branch.main.remote\norigin\0remote.origin.url\n{url}\0");
            assert!(matches!(GitRemoteCheck::prepare("main", "main", config.as_bytes()), Err("HTTPS_UPSTREAM_REQUIRED")));
        }
        let mut duplicate = CONFIG.to_vec();
        duplicate.extend_from_slice(b"remote.origin.url\nhttps://example.invalid/other\0");
        assert!(matches!(GitRemoteCheck::prepare("main", "main", &duplicate), Err("REMOTE_CONFIG_INVALID")));
    }
}
