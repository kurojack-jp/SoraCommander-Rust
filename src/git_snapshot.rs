//! Restricted porcelain v2 snapshot using one checked index.
use super::{NOT_REPO, child_with_attributes, read, with_checked_index};
use super::git_log::{history_objects, history_rows, loose_commit};
use super::git_untracked::observe_untracked;
use super::git_worktree::{TrackedObservation, TrackedState, observe_tracked};
use super::super::{
    BoundaryResult, EntryKind, RACE, ReadRoots, denied_name, final_name, hex_digest, identity,
    plain_component,
};
use super::super::directory_entries::{verify_child, visit_native};
use crate::git_index::IndexEntry;
use crate::git_staged::{BlobEntry, ObjectId, StagedChange, StagedError, compare_head_entries};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, BTreeSet}, fs::File};
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

const UNSUPPORTED: &str = "UNSUPPORTED_GIT_SNAPSHOT";
const LIMIT: &str = "GIT_SNAPSHOT_BYTE_LIMIT";
pub(super) const CONFIG_MAX: usize = 16 * 1024;
const DISPLAY_MAX: usize = 65_536;
const ZERO: ObjectId = [0; 20];

pub(super) fn control(parent: &File, name: &str, kind: EntryKind) -> BoundaryResult<Option<File>> {
    child_with_attributes(parent, name, kind, OBJ_CASE_INSENSITIVE)
}

pub(super) fn verify_config(data: &[u8]) -> BoundaryResult<()> {
    let source = std::str::from_utf8(data).map_err(|_| UNSUPPORTED)?;
    let mut section = false;
    let mut keys = BTreeSet::new();
    for line in source.lines().map(str::trim_ascii) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.eq_ignore_ascii_case("[core]") && !section {
            section = true;
            continue;
        }
        let (name, value) = line.split_once('=').ok_or(UNSUPPORTED)?;
        let name = name.trim_ascii().to_ascii_lowercase();
        let value = value.trim_ascii().to_ascii_lowercase();
        if !section || !keys.insert(name.clone()) {
            return Err(UNSUPPORTED);
        }
        match (name.as_str(), value.as_str()) {
            ("repositoryformatversion", "0")
            | ("bare" | "filemode" | "autocrlf" | "ignorecase" | "symlinks", "false")
            | ("logallrefupdates", "true" | "false") => {}
            _ => return Err(UNSUPPORTED),
        }
    }
    if !keys.contains("repositoryformatversion") || !keys.contains("filemode") {
        return Err(UNSUPPORTED);
    }
    Ok(())
}

fn verify_update_config(data: &[u8]) -> BoundaryResult<()> {
    use crate::update_release::{official_origin, standard_fetch_refspec};
    let source = std::str::from_utf8(data).map_err(|_| UNSUPPORTED)?;
    let mut core = String::new();
    let mut section = "";
    let mut sections = BTreeSet::new();
    let mut settings = BTreeMap::new();
    for line in source.lines().map(str::trim_ascii) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            section = if line.eq_ignore_ascii_case("[core]") { "[core]" } else { line };
            if !matches!(section, "[core]" | "[remote \"origin\"]" | "[branch \"main\"]")
                || !sections.insert(section)
            {
                return Err(UNSUPPORTED);
            }
            continue;
        }
        if section == "[core]" {
            if core.is_empty() {
                core.push_str("[core]\n");
            }
            core.push_str(line);
            core.push('\n');
            continue;
        }
        let (key, value) = line.split_once('=').ok_or(UNSUPPORTED)?;
        let key = key.trim_ascii().to_ascii_lowercase();
        if !matches!((section, key.as_str()),
            ("[remote \"origin\"]", "url" | "fetch") | ("[branch \"main\"]", "remote" | "merge"))
            || settings.insert((section, key), value.trim_ascii()).is_some()
        {
            return Err(UNSUPPORTED);
        }
    }
    verify_config(core.as_bytes())?;
    let setting = |section, key: &str| settings.get(&(section, key.to_owned())).copied();
    if !setting("[remote \"origin\"]", "url").is_some_and(official_origin)
        || !setting("[remote \"origin\"]", "fetch").is_some_and(standard_fetch_refspec)
        || setting("[branch \"main\"]", "remote") != Some("origin")
        || setting("[branch \"main\"]", "merge") != Some("refs/heads/main")
    {
        return Err("main must track origin/main on the official HTTPS repository.");
    }
    Ok(())
}

fn update_origin_head(git: &File) -> BoundaryResult<Option<String>> {
    let reference = "refs/remotes/origin/main";
    let refs = control(git, "refs", EntryKind::Directory)?.ok_or(NOT_REPO)?;
    let loose = match control(&refs, "remotes", EntryKind::Directory)? {
        Some(remotes) => super::loose(&remotes, "origin/main")?,
        None => None,
    };
    let resolved = match loose {
        Some(id) => Some(id),
        None => super::packed(git, reference)?,
    };
    if resolved.is_none() {
        return Err("The origin/main tracking ref is unavailable.");
    }
    Ok(resolved)
}

pub(super) fn reject_attributes(root: &File, git: &File) -> BoundaryResult<()> {
    if control(root, ".gitattributes", EntryKind::Either)?.is_some() {
        return Err(UNSUPPORTED);
    }
    if let Some(info) = control(git, "info", EntryKind::Directory)? {
        if control(&info, "attributes", EntryKind::Either)?.is_some() {
            return Err(UNSUPPORTED);
        }
    }
    Ok(())
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn sha1_id(value: &str) -> BoundaryResult<ObjectId> {
    if !lower_hex(value, 40) {
        return Err(UNSUPPORTED);
    }
    let mut out = ZERO;
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).map_err(|_| UNSUPPORTED)?;
    }
    Ok(out)
}

pub(super) fn loose_prefix_counts(objects: &File) -> BoundaryResult<BTreeMap<String, usize>> {
    if let Some(pack) = control(objects, "pack", EntryKind::Directory)? {
        visit_native(&pack, |_| Err(UNSUPPORTED))?;
    }
    let directory = final_name(objects)?;
    let mut total = 0;
    let mut prefixes = BTreeMap::new();
    visit_native(objects, |record| {
        let name = record.name.ok_or(UNSUPPORTED)?;
        if matches!(name.as_str(), "info" | "pack") {
            return Ok(());
        }
        if !lower_hex(&name, 2) || record.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(UNSUPPORTED);
        }
        let (fanout, _) = verify_child(objects, &directory, &name, true, record.id)?;
        visit_native(&fanout, |record| {
            let tail = record.name.ok_or(UNSUPPORTED)?;
            if !lower_hex(&tail, 38) || record.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                return Err(UNSUPPORTED);
            }
            total += 1;
            if total > 8_000 {
                return Err(LIMIT);
            }
            *prefixes.entry(format!("{name}{}", &tail[..5])).or_insert(0) += 1;
            Ok(())
        })
    })?;
    Ok(prefixes)
}

pub(super) fn display_path(path: &[u8]) -> BoundaryResult<&str> {
    let path = std::str::from_utf8(path).map_err(|_| UNSUPPORTED)?;
    if path.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
        || path.split('/').any(|part| !plain_component(part) || denied_name(part))
    {
        return Err(UNSUPPORTED);
    }
    Ok(path)
}

fn mode(entry: Option<BlobEntry>) -> &'static str {
    match entry {
        Some(entry) if entry.executable => "100755",
        Some(_) => "100644",
        None => "000000",
    }
}

fn status_row(
    name: &str, before: Option<BlobEntry>, index: Option<BlobEntry>, worktree: Option<&TrackedState>,
) -> Option<String> {
    let x = match (before, index) {
        (Some(_), None) => 'D',
        (None, Some(_)) => 'A',
        (old, new) if old != new => 'M',
        _ => '.',
    };
    let (y, working_mode) = match worktree {
        Some(TrackedState::Modified { .. }) => ('M', mode(index)),
        Some(TrackedState::Missing) => ('D', "000000"),
        _ => ('.', mode(index)),
    };
    if (x, y) == ('.', '.') {
        return None;
    }
    let old = hex_digest(&before.map_or(ZERO, |entry| entry.oid));
    let new = hex_digest(&index.map_or(ZERO, |entry| entry.oid));
    Some(format!("1 {x}{y} N... {} {} {working_mode} {old} {new} {name}", mode(before), mode(index)))
}

fn porcelain(
    head: &str, branch: &str, index: &[IndexEntry<'_>], tracked: &[TrackedObservation],
    staged: &[StagedChange],
) -> BoundaryResult<String> {
    // A simultaneous addition and deletion may be a rename under Git status.
    if staged.iter().any(|row| row.before.is_none()) && staged.iter().any(|row| row.after.is_none()) {
        return Err(UNSUPPORTED);
    }
    let mut known = BTreeMap::new();
    for change in staged {
        let name = display_path(&change.path)?;
        if name.contains('/') {
            return Err(UNSUPPORTED);
        }
        known.insert(name, change);
    }
    let mut rows = BTreeMap::new();
    for (entry, observation) in index.iter().zip(tracked) {
        let name = observation.path.as_str();
        let new = Some(BlobEntry { oid: entry.oid, executable: entry.executable });
        let old = known.remove(name).map_or(new, |change| change.before);
        if let Some(row) = status_row(name, old, new, Some(&observation.state)) {
            rows.insert(name, row);
        }
    }
    for (name, change) in known {
        if change.after.is_some() {
            return Err(RACE);
        }
        if let Some(row) = status_row(name, change.before, None, None) {
            rows.insert(name, row);
        }
    }

    let mut result = format!("# branch.oid {head}\n# branch.head {branch}");
    for row in rows.into_values() {
        if result.len() + row.len() + 1 > DISPLAY_MAX {
            return Err(LIMIT);
        }
        result.push('\n');
        result.push_str(&row);
    }
    Ok(result)
}

impl ReadRoots {
    pub fn git_snapshot(&self, path: &str, include_untracked: bool) -> BoundaryResult<Value> {
        self.git_snapshot_with_config(path, include_untracked, verify_config, |_| Ok(None))
            .map(|(report, _)| report)
    }

    pub(crate) fn update_checkout_snapshot(&self, path: &str) -> BoundaryResult<Value> {
        let (head, _) = self.update_checkout_refs(path)?;
        Ok(json!({
            "head": head,
            "checkout_verified": true,
            "origin_verified": false,
            "idle_verified": false,
        }))
    }

    pub(super) fn update_checkout_refs(&self, path: &str) -> BoundaryResult<(String, String)> {
        let (snapshot, origin_head) =
            self.git_snapshot_with_config(path, false, verify_update_config, update_origin_head)?;
        let mut status = snapshot["status"].as_str().ok_or(UNSUPPORTED)?.lines();
        let head = status.next().and_then(|line| line.strip_prefix("# branch.oid ")).ok_or(UNSUPPORTED)?;
        if status.next() != Some("# branch.head main") {
            return Err("The checked out branch must be main.");
        }
        if status.next().is_some() || snapshot["untracked_count"].as_u64() != Some(0) {
            return Err("The work tree has local changes.");
        }
        Ok((head.to_owned(), origin_head.ok_or(UNSUPPORTED)?))
    }

    fn git_snapshot_with_config(
        &self, path: &str, include_untracked: bool,
        check_config: impl Fn(&[u8]) -> BoundaryResult<()>,
        observe_origin: impl Fn(&File) -> BoundaryResult<Option<String>>,
    ) -> BoundaryResult<(Value, Option<String>)> {
        let (walk, root) = self.open_target(path, EntryKind::Directory)?;
        let git = control(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let config = control(&git, "config", EntryKind::File)?.ok_or(UNSUPPORTED)?;
        let config_bytes = read(&config, CONFIG_MAX)?;
        check_config(&config_bytes)?;
        let origin_head = observe_origin(&git)?;
        reject_attributes(&root, &git)?;
        let objects = history_objects(&git)?;
        let head = self.git_head(path)?;
        let head_text = head["head"].as_str().ok_or(UNSUPPORTED)?;
        let head_id = sha1_id(head_text)?;
        let branch = head["branch"].as_str().unwrap_or("(detached)");

        let result = with_checked_index(&git, |entries| {
            for entry in entries {
                if display_path(entry.path)?.contains('/') {
                    return Err(UNSUPPORTED);
                }
            }
            let mut compressed = 8 * 1024 * 1024;
            let staged = compare_head_entries(head_id, entries, |id, cap| {
                let mut expanded = cap;
                loose_commit(&objects, &hex_digest(id), &mut compressed, &mut expanded)
                    .map_err(|_| StagedError::InvalidObject)
            }).map_err(|_| UNSUPPORTED)?;
            let tracked = observe_tracked(&walk, &root, entries)?;
            let status = porcelain(head_text, branch, entries, &tracked, &staged)?;
            let observed = observe_untracked(&root, &walk.name, &git, entries)?;
            if observed.policy_omissions {
                return Err(UNSUPPORTED);
            }
            for name in &observed.paths {
                display_path(name.as_bytes())?;
            }
            let prefixes = loose_prefix_counts(&objects)?;
            let log = history_rows(&objects, head_text, 10, |current, record| {
                let short = current.get(..7).ok_or(UNSUPPORTED)?;
                if prefixes.get(short) != Some(&1) || record.subject.is_empty() {
                    return Err(UNSUPPORTED);
                }
                Ok(format!("{short} {}\n", record.subject))
            })?;
            if loose_prefix_counts(&objects)? != prefixes {
                return Err(RACE);
            }
            Ok(json!({
                "status": status, "log": log, "untracked_count": observed.paths.len(),
                "untracked": if include_untracked { observed.paths } else { Vec::new() },
            }))
        })?;
        let current_config = control(&git, "config", EntryKind::File)?.ok_or(RACE)?;
        if identity(&config)? != identity(&current_config)?
            || read(&current_config, CONFIG_MAX)? != config_bytes
            || self.git_head(path)? != head
            || observe_origin(&git)? != origin_head
        {
            return Err(RACE);
        }
        reject_attributes(&root, &git)?;
        Ok((result, origin_head))
    }
}

#[cfg(test)]
mod update_config_tests {
    use super::{verify_config, verify_update_config};

    #[test]
    fn update_config_admits_only_plain_official_tracking_settings() {
        let valid = concat!(
            "[core]\nrepositoryformatversion = 0\nfilemode = false\nbare = false\n",
            "[remote \"origin\"]\nurl = https://github.com/kurojack-jp/SoraCommander.git\n",
            "fetch = +refs/heads/*:refs/remotes/origin/*\n",
            "[branch \"main\"]\nremote = origin\nmerge = refs/heads/main\n",
        );
        assert!(verify_update_config(valid.as_bytes()).is_ok());
        assert!(verify_config(valid.as_bytes()).is_err());
        for extra in [
            "\n[include]\npath = external\n",
            "\n[filter \"x\"]\nclean = external\n",
            "\n[remote \"origin\"]\nurl = https://example.invalid/project\n",
        ] {
            assert!(verify_update_config(format!("{valid}{extra}").as_bytes()).is_err());
        }
        assert!(verify_update_config(valid.replace("refs/heads/main", "refs/heads/dev").as_bytes()).is_err());
    }
}
