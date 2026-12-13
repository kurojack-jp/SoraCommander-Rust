//! Bounded Git content reads and ordinary single-hunk diffs.
use super::{NOT_REPO, read, with_checked_index};
use super::git_log::{history_objects, loose_commit};
use super::git_snapshot::{
    control, display_path, loose_prefix_counts, reject_attributes, sha1_id, verify_config,
};
use super::git_worktree::{TrackedState, hash_blob, observe_tracked, open_member};
use super::super::{
    BoundaryResult, COMPONENT_NOT_FOUND, EntryKind, RACE, ReadRoots, Walk,
    hex_digest, identity, read_all,
};
use crate::git_staged::{ObjectId, StagedError, compare_head_entries};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs::File, fmt::Write};

const SHOW: &str = "UNSUPPORTED_GIT_SHOW";
const DIFF: &str = "UNSUPPORTED_GIT_DIFF";
const CAP: usize = 65_536;
const MAX_OFFSET: usize = 268_435_456;
const LOOSE_BUDGET: usize = 8 * 1024 * 1024;
const OBJECT_CAP: usize = 512 * 1024;
const DIFF_CAP: usize = 4096;
const CONFIG_CAP: usize = 16 * 1024;

struct Repo {
    walk: Walk,
    root: File,
    git: File,
    objects: File,
    head: Value,
    oid: ObjectId,
}

impl Repo {
    fn open(roots: &ReadRoots, path: &str) -> BoundaryResult<Self> {
        let (walk, root) = roots.open_target(path, EntryKind::Directory)?;
        let git = control(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let objects = history_objects(&git)?;
        let head = roots.git_head(path)?;
        let oid = sha1_id(head["head"].as_str().ok_or(NOT_REPO)?)?;
        Ok(Self { walk, root, git, objects, head, oid })
    }

    fn recheck(&self, roots: &ReadRoots, path: &str) -> BoundaryResult<()> {
        if self.head != roots.git_head(path)? {
            return Err(RACE);
        }
        Ok(())
    }

    fn loader(&self) -> impl FnMut(&ObjectId, usize) -> Result<Vec<u8>, StagedError> + '_ {
        let mut compressed = LOOSE_BUDGET;
        move |id, cap| {
            let mut expanded = cap;
            loose_commit(&self.objects, &hex_digest(id), &mut compressed, &mut expanded)
                .map_err(|_| StagedError::InvalidObject)
        }
    }
}

fn blob_text(raw: &[u8]) -> BoundaryResult<&str> {
    let nul = raw.iter().position(|&b| b == 0).ok_or(SHOW)?;
    let data = &raw[nul + 1..];
    if raw[..nul].strip_prefix(b"blob ") != Some(data.len().to_string().as_bytes()) {
        return Err(SHOW);
    }
    let text = std::str::from_utf8(data).map_err(|_| SHOW)?;
    if text.contains('\0') {
        return Err(SHOW);
    }
    Ok(text)
}

fn page(text: &str, offset: usize) -> BoundaryResult<Value> {
    if offset > MAX_OFFSET {
        return Err("INVALID_GIT_OFFSET");
    }
    if offset >= text.len() {
        return Ok(json!({"content": "", "offset": offset, "next_offset": null}));
    }
    if !text.is_char_boundary(offset) {
        return Err("INVALID_GIT_OFFSET");
    }
    let mut end = (offset + CAP).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok(json!({
        "content": &text[offset..end], "offset": offset,
        "next_offset": (end < text.len()).then_some(end),
    }))
}

fn diff_lines(text: &str) -> BoundaryResult<Vec<&str>> {
    if text.len() > DIFF_CAP || !text.ends_with('\n')
        || !text.bytes().all(|b| matches!(b, b'\n' | b' '..=b'~'))
    {
        return Err(DIFF);
    }
    let lines: Vec<_> = text.lines().collect();
    if !(1..=4).contains(&lines.len()) {
        return Err(DIFF);
    }
    Ok(lines)
}

fn one_hunk(
    name: &str, old: &[&str], new: &[&str], old_oid: &str, new_oid: &str,
    executable: bool, stat_only: bool,
) -> BoundaryResult<String> {
    let old_set: BTreeSet<_> = old.iter().copied().collect();
    if new.iter().any(|line| old_set.contains(line)) {
        return Err(DIFF);
    }
    if stat_only {
        let plus = "+".repeat(new.len());
        let minus = "-".repeat(old.len());
        let plural = |count| if count == 1 { "" } else { "s" };
        return Ok(format!(
            " {name} | {} {plus}{minus}\n 1 file changed, {} insertion{}(+), {} deletion{}(-)\n",
            old.len() + new.len(), new.len(), plural(new.len()), old.len(), plural(old.len()),
        ));
    }

    let mode = if executable { "100755" } else { "100644" };
    let range = |count| if count == 1 { "1".to_owned() } else { format!("1,{count}") };
    let mut output = format!(
        "diff --git a/{name} b/{name}\nindex {old_oid}..{new_oid} {mode}\n--- a/{name}\n+++ b/{name}\n@@ -{} +{} @@\n",
        range(old.len()), range(new.len()),
    );
    for line in old {
        writeln!(output, "-{line}").expect("string write");
    }
    for line in new {
        writeln!(output, "+{line}").expect("string write");
    }
    Ok(output)
}

impl ReadRoots {
    pub fn git_show(&self, path: &str, rev: &str, file: Option<&str>, offset: usize) -> BoundaryResult<Value> {
        let name = display_path(file.ok_or(SHOW)?.as_bytes())?;
        let repo = Repo::open(self, path)?;
        if rev != "HEAD" && repo.head["head"].as_str() != Some(rev) {
            return Err(SHOW);
        }
        // Historical files may be absent. Any other error on a live parent or
        // leaf is an error here too, including aliases, links and held writers.
        let _live = match open_member(&repo.walk, &repo.root, name) {
            Ok(handles) => Some(handles),
            Err(COMPONENT_NOT_FOUND) => None,
            Err(error) => return Err(error),
        };
        let files = compare_head_entries(repo.oid, &[], repo.loader()).map_err(|_| SHOW)?;
        let position = files.binary_search_by(|entry| entry.path.as_slice().cmp(name.as_bytes()))
            .map_err(|_| "GIT_FILE_NOT_FOUND")?;
        let object = files[position].before.ok_or(SHOW)?;
        let raw = repo.loader()(&object.oid, OBJECT_CAP).map_err(|_| SHOW)?;
        let output = page(blob_text(&raw)?, offset)?;
        repo.recheck(self, path)?;
        Ok(output)
    }

    pub fn git_diff(
        &self, path: &str, base: Option<&str>, paths: Option<&[String]>, stat_only: bool, offset: usize,
    ) -> BoundaryResult<Value> {
        if base.is_some() || paths.is_some_and(|items| !items.is_empty()) {
            return Err(DIFF);
        }
        let repo = Repo::open(self, path)?;
        let config = control(&repo.git, "config", EntryKind::File)?.ok_or(DIFF)?;
        let config_bytes = read(&config, CONFIG_CAP)?;
        verify_config(&config_bytes)?;
        reject_attributes(&repo.root, &repo.git)?;
        let output = with_checked_index(&repo.git, |entries| {
            for entry in entries {
                if display_path(entry.path)?.contains('/') {
                    return Err(DIFF);
                }
            }
            if !compare_head_entries(repo.oid, entries, repo.loader()).map_err(|_| DIFF)?.is_empty() {
                return Err(DIFF);
            }
            let tracked = observe_tracked(&repo.walk, &repo.root, entries)?;
            let mut changed = entries.iter().zip(&tracked)
                .filter(|(_, row)| row.state != TrackedState::Unchanged);
            let Some((entry, row)) = changed.next() else { return page("", offset) };
            let TrackedState::Modified { oid } = row.state else { return Err(DIFF) };
            let name = row.path.as_str();
            if changed.next().is_some() || name.len() > 40
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err(DIFF);
            }
            let old = repo.loader()(&entry.oid, DIFF_CAP).map_err(|_| DIFF)?;
            let (walk, file) = open_member(&repo.walk, &repo.root, name)?;
            let (new, _, _) = Self::read_opened(walk, file, DIFF_CAP, DIFF, read_all)?;
            if hash_blob(&mut new.as_slice(), new.len())?.0 != oid {
                return Err(RACE);
            }
            let before = hex_digest(&entry.oid);
            let after = hex_digest(&oid);
            let old_id = &before[..7];
            let new_id = &after[..7];
            let prefixes = loose_prefix_counts(&repo.objects)?;
            if prefixes.get(old_id) != Some(&1) || prefixes.contains_key(new_id) {
                return Err(DIFF);
            }
            let patch = one_hunk(
                name, &diff_lines(blob_text(&old)?)?,
                &diff_lines(std::str::from_utf8(&new).map_err(|_| DIFF)?)?,
                old_id, new_id, entry.executable, stat_only,
            )?;
            if loose_prefix_counts(&repo.objects)? != prefixes {
                return Err(RACE);
            }
            page(&patch, offset)
        })?;
        let current = control(&repo.git, "config", EntryKind::File)?.ok_or(RACE)?;
        if identity(&current)? != identity(&config)? || read(&current, CONFIG_CAP)? != config_bytes {
            return Err(RACE);
        }
        repo.recheck(self, path)?;
        reject_attributes(&repo.root, &repo.git)?;
        Ok(output)
    }
}
