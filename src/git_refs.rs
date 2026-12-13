//! Local Git reference inspection without invoking Git or opening config/objects.
use super::{
    BoundaryResult, COMPONENT_NOT_FOUND, EntryKind, RACE, ReadRoots, final_name,
    identity, info_stamp, metadata, open_component_with_attributes, plain_component,
};
use crate::git_index::{IndexEntry, MAX_INDEX_BYTES, decode_v2_sha1};
use crate::git_staged::validate_index_hierarchy;
use serde_json::{Value, json};
use std::{fs::File, io::{Read, Seek, SeekFrom}};

const NOT_REPO: &str = "NOT_SUPPORTED_REPOSITORY";
const BAD_REF: &str = "INVALID_GIT_REFERENCE";
const HEAD_CAP: usize = 1024;
const PACKED_REFS_CAP: usize = 1024 * 1024;

fn git_metadata(file: &File, kind: EntryKind) -> BoundaryResult<super::BY_HANDLE_FILE_INFORMATION> {
    let info = metadata(file, kind, false).map_err(|_| NOT_REPO)?;
    if info.dwFileAttributes & super::FILE_ATTRIBUTE_SYSTEM != 0 {
        return Err(NOT_REPO);
    }
    Ok(info)
}

fn child(parent: &File, name: &str, kind: EntryKind) -> BoundaryResult<Option<File>> {
    child_with_attributes(parent, name, kind, 0)
}

fn child_with_attributes(
    parent: &File, name: &str, kind: EntryKind, attributes: u32,
) -> BoundaryResult<Option<File>> {
    if !plain_component(name) {
        return Err(BAD_REF);
    }
    let file = match open_component_with_attributes(parent, name, kind == EntryKind::Directory, attributes) {
        Ok(file) => file,
        Err(COMPONENT_NOT_FOUND) => return Ok(None),
        Err(_) => return Err(NOT_REPO),
    };
    // Git marks .git hidden on Windows. This exemption applies only to the
    // fixed internal traversal, never to a user-supplied filesystem read.
    git_metadata(&file, kind)?;
    let expected = format!("{}\\{}", final_name(parent)?, name);
    if final_name(&file)? != expected {
        return Err(NOT_REPO);
    }
    Ok(Some(file))
}

fn read(file: &File, limit: usize) -> BoundaryResult<Vec<u8>> {
    let before = info_stamp(&git_metadata(file, EntryKind::File)?);
    let id = identity(file)?;
    let name = final_name(file)?;
    if before.0 > limit as u64 {
        return Err("GIT_METADATA_TOO_LARGE");
    }
    let mut cursor = file;
    cursor.seek(SeekFrom::Start(0)).map_err(|_| RACE)?;
    let mut result = Vec::with_capacity(before.0 as usize);
    cursor.take((limit + 1) as u64).read_to_end(&mut result).map_err(|_| RACE)?;
    if result.len() > limit || result.len() as u64 != before.0
        || info_stamp(&git_metadata(file, EntryKind::File)?) != before
        || identity(file)? != id || final_name(file)? != name
    {
        return Err(RACE);
    }
    Ok(result)
}

fn with_checked_index<T>(
    git: &File, inspect: impl FnOnce(&[IndexEntry<'_>]) -> BoundaryResult<T>,
) -> BoundaryResult<T> {
    if child(git, "index.lock", EntryKind::Either)?.is_some() {
        return Err(RACE);
    }
    let index = child(git, "index", EntryKind::File)?.ok_or("GIT_INDEX_UNAVAILABLE")?;
    let bytes = read(&index, MAX_INDEX_BYTES)?;
    let entries = decode_v2_sha1(&bytes).map_err(|_| "UNSUPPORTED_GIT_INDEX")?;
    validate_index_hierarchy(&entries).map_err(|_| "UNSUPPORTED_GIT_WORKTREE_PATH")?;
    let result = inspect(&entries)?;
    let current = child(git, "index", EntryKind::File)?.ok_or(RACE)?;
    if identity(&current)? != identity(&index)? || bytes != read(&current, MAX_INDEX_BYTES)?
        || child(git, "index.lock", EntryKind::Either)?.is_some()
    {
        return Err(RACE);
    }
    Ok(result)
}

fn oid(value: &str) -> Option<String> {
    if matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && value.bytes().any(|byte| byte != b'0')
    {
        Some(value.to_ascii_lowercase())
    } else {
        None
    }
}

fn value(raw: &[u8]) -> BoundaryResult<&str> {
    let text = std::str::from_utf8(raw).map_err(|_| BAD_REF)?;
    let single = text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(text);
    if single.is_empty() || single.contains(['\r', '\n', '\0']) {
        return Err(BAD_REF);
    }
    Ok(single)
}

fn branch_name(reference: &str) -> BoundaryResult<&str> {
    let branch = reference.strip_prefix("refs/heads/").ok_or(BAD_REF)?;
    if branch.len() > 512 || branch.split('/').count() > 16
        || branch.contains("..") || branch.contains("@{")
        || branch.chars().any(|ch| ch.is_control() || matches!(ch, ' ' | '~' | '^' | '['))
        || branch.split('/').any(|part| !plain_component(part) || part.starts_with('.')
            || part.to_ascii_lowercase().ends_with(".lock"))
    {
        return Err(BAD_REF);
    }
    Ok(branch)
}

fn loose(heads: &File, branch: &str) -> BoundaryResult<Option<String>> {
    let parts: Vec<_> = branch.split('/').collect();
    let (last, parents) = parts.split_last().ok_or(BAD_REF)?;
    let mut directories: Vec<File> = Vec::new();
    for name in parents {
        let Some(dir) = child(directories.last().unwrap_or(heads), name, EntryKind::Directory)? else {
            return Ok(None);
        };
        directories.push(dir);
    }
    match child(directories.last().unwrap_or(heads), last, EntryKind::File)? {
        Some(file) => Ok(Some(oid(value(&read(&file, HEAD_CAP)?)?).ok_or(BAD_REF)?)),
        None => Ok(None),
    }
}

fn packed(git: &File, target: &str) -> BoundaryResult<Option<String>> {
    let Some(file) = child(git, "packed-refs", EntryKind::File)? else {
        return Ok(None);
    };
    let data = read(&file, PACKED_REFS_CAP)?;
    let text = std::str::from_utf8(&data).map_err(|_| BAD_REF)?;
    let mut result = None;
    for line in text.lines() {
        if line.starts_with('#') || line.starts_with('^') || line.is_empty() {
            continue;
        }
        let (hash, reference) = line.split_once(' ').ok_or(BAD_REF)?;
        if reference == target {
            if result.is_some() {
                return Err(BAD_REF);
            }
            result = Some(oid(hash).ok_or(BAD_REF)?);
        }
    }
    Ok(result)
}

impl ReadRoots {
    pub fn git_head(&self, path: &str) -> BoundaryResult<Value> {
        let (walk, worktree) = self.open_target(path, EntryKind::Directory)
            .map_err(|_| "PATH_NOT_ALLOWED")?;
        let git = child(&worktree, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        // Do not follow redirected Git directories or support a second ref
        // store. The children below are always relative to the pinned handle.
        for marker in ["commondir", "gitdir", "reftable"] {
            if child(&git, marker, EntryKind::Either)?.is_some() {
                return Err(NOT_REPO);
            }
        }
        let _objects = child(&git, "objects", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let refs = child(&git, "refs", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let file = child(&git, "HEAD", EntryKind::File)?.ok_or(NOT_REPO)?;
        let initial = read(&file, HEAD_CAP)?;
        let head = value(&initial)?;
        let (state, branch, reference, id) = if let Some(reference) = head.strip_prefix("ref: ") {
            let branch = branch_name(reference)?;
            let observe_loose = || -> BoundaryResult<Option<String>> {
                match child(&refs, "heads", EntryKind::Directory)? {
                    Some(heads) => loose(&heads, branch),
                    None => Ok(None),
                }
            };
            let loose_id = observe_loose()?;
            let id = match &loose_id {
                Some(id) => Some(id.clone()),
                None => packed(&git, reference)?,
            };
            // Ref updates are not atomic across files. Refuse an observed
            // change or a newly installed loose ref overriding the packed ID.
            if observe_loose()? != loose_id || (loose_id.is_none() && packed(&git, reference)? != id) {
                return Err(RACE);
            }
            (if id.is_some() { "ATTACHED" } else { "UNRESOLVED" }, Some(branch), Some(reference), id)
        } else {
            ("DETACHED", None, None, Some(oid(head).ok_or(BAD_REF)?))
        };
        if initial != read(&file, HEAD_CAP)? || final_name(&worktree)? != walk.name {
            return Err(RACE);
        }
        Ok(json!({"state": state, "branch": branch, "reference": reference,
            "head": id, "object_verified": false}))
    }
}

#[path = "git_log.rs"]
mod git_log;
#[path = "git_worktree.rs"]
mod git_worktree;
pub use git_worktree::{TrackedObservation, TrackedState};

#[path = "git_untracked.rs"]
mod git_untracked;
pub use git_untracked::UntrackedObservation;

#[path = "git_snapshot.rs"]
mod git_snapshot;
#[path = "git_dev_checkout.rs"]
mod git_dev_checkout;

#[path = "git_content.rs"]
mod git_content;
#[path = "git_update.rs"]
mod git_update;
#[path = "git_remote_repository.rs"]
mod git_remote_repository;
#[path = "git_local_read.rs"]
pub(crate) mod git_local_read;
