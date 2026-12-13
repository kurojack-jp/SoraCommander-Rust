//! Bytewise comparison of tracked files, with pinned Windows handles.
use super::{NOT_REPO, child, with_checked_index};
use super::git_snapshot::control;
use super::git_untracked::RULE_FILE_BYTES;
use super::super::{
    BoundaryResult, COMPONENT_NOT_FOUND, DENIED, EntryKind, RACE, ReadRoots, Walk,
    denied_name, plain_component,
};
use crate::git_staged::ObjectId;
use sha1_checked::{CollisionResult, Digest, Sha1};
use std::{fs::File, io::Read};
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;

const FILE_LIMIT: usize = 4 * 1024 * 1024;
const TOTAL_LIMIT: usize = 32 * 1024 * 1024;
const BYTE_LIMIT: &str = "GIT_WORKTREE_BYTE_LIMIT";
const BAD_PATH: &str = "UNSUPPORTED_GIT_WORKTREE_PATH";

#[derive(Debug, PartialEq, Eq)]
pub enum TrackedState {
    Unchanged,
    Modified { oid: ObjectId },
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrackedObservation {
    pub path: String,
    pub state: TrackedState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackedScope {
    Standard,
    DevCheckout,
}

fn checked_path(bytes: &[u8], scope: TrackedScope) -> BoundaryResult<&str> {
    let path = std::str::from_utf8(bytes).map_err(|_| BAD_PATH)?;
    let mut parts = path.split('/').peekable();
    while let Some(name) = parts.next() {
        if !plain_component(name) {
            return Err(BAD_PATH);
        }
        let tracked_ignore = scope == TrackedScope::DevCheckout
            && name == ".gitignore" && parts.peek().is_none();
        if denied_name(name) && !tracked_ignore {
            return Err(DENIED);
        }
    }
    Ok(path)
}

pub(super) fn open_member(repo: &Walk, root: &File, path: &str) -> BoundaryResult<(Walk, File)> {
    open_member_with(repo, root, path, |_| Ok(()))
}

fn open_member_with(
    repo: &Walk, root: &File, path: &str, check_directory: impl Fn(&File) -> BoundaryResult<()>,
) -> BoundaryResult<(Walk, File)> {
    let mut parts = path.split('/').peekable();
    let mut walk = Walk {
        parents: vec![root.try_clone().map_err(|_| RACE)?],
        name: repo.name.clone(),
        volume: repo.volume.clone(),
    };
    while let Some(part) = parts.next() {
        let kind = if parts.peek().is_some() { EntryKind::Directory } else { EntryKind::File };
        // Look up using normal Windows case semantics, and then require the
        // exact long name. A case or 8.3 alias cannot masquerade as a deletion.
        let file = walk.open_with_attributes(part, kind, OBJ_CASE_INSENSITIVE)?;
        if kind == EntryKind::File {
            return Ok((walk, file));
        }
        check_directory(&file)?;
        walk.parents.push(file);
    }
    Err(BAD_PATH)
}

pub(super) fn hash_blob(reader: &mut dyn Read, size: usize) -> BoundaryResult<(ObjectId, usize)> {
    let mut hash = Sha1::new();
    hash.update(format!("blob {size}\0").as_bytes());
    let mut buffer = [0; 16 * 1024];
    let mut count = 0;
    loop {
        let len = reader.read(&mut buffer).map_err(|_| RACE)?;
        if len == 0 {
            break;
        }
        count += len;
        hash.update(&buffer[..len]);
    }
    match hash.try_finalize() {
        CollisionResult::Ok(digest) => Ok((digest.into(), count)),
        _ => Err("INVALID_GIT_BLOB_HASH"),
    }
}

pub(super) fn observe_tracked(
    repo: &Walk, root: &File, entries: &[crate::git_index::IndexEntry<'_>],
) -> BoundaryResult<Vec<TrackedObservation>> {
    observe(repo, root, entries, TrackedScope::Standard)
}

pub(super) fn observe_dev_tracked(
    repo: &Walk, root: &File, entries: &[crate::git_index::IndexEntry<'_>],
) -> BoundaryResult<Vec<TrackedObservation>> {
    observe(repo, root, entries, TrackedScope::DevCheckout)
}

fn reject_nested_controls(directory: &File) -> BoundaryResult<()> {
    for name in [".gitattributes", ".git"] {
        if control(directory, name, EntryKind::Either)?.is_some() {
            return Err("UNSUPPORTED_DEV_CHECKOUT_CONTROL");
        }
    }
    Ok(())
}

fn observe(
    repo: &Walk, root: &File, entries: &[crate::git_index::IndexEntry<'_>], scope: TrackedScope,
) -> BoundaryResult<Vec<TrackedObservation>> {
    let paths: Vec<_> = entries.iter().map(|entry| checked_path(entry.path, scope)).collect::<Result<_, _>>()?;

    let mut bytes_left = TOTAL_LIMIT;
    let mut observations = Vec::with_capacity(entries.len());
    let check_directory: fn(&File) -> BoundaryResult<()> = match scope {
        TrackedScope::Standard => |_| Ok(()),
        TrackedScope::DevCheckout => reject_nested_controls,
    };
    for (entry, path) in entries.iter().zip(paths) {
        // Check ancestors before opening the leaf, including folders the
        // untracked scan prunes and folders whose tracked leaf is missing.
        let state = match open_member_with(repo, root, path, check_directory) {
            Ok((walk, file)) => {
                let mut limit = bytes_left.min(FILE_LIMIT);
                if scope == TrackedScope::DevCheckout && path.rsplit('/').next() == Some(".gitignore") {
                    limit = limit.min(RULE_FILE_BYTES);
                }
                let (oid, size, _) = ReadRoots::read_pinned_file(&walk.name, &file, limit, BYTE_LIMIT, hash_blob)?;
                if scope == TrackedScope::DevCheckout {
                    for directory in walk.parents.iter().skip(1) {
                        reject_nested_controls(directory)?;
                    }
                }
                bytes_left -= size as usize;
                if oid == entry.oid {
                    TrackedState::Unchanged
                } else {
                    TrackedState::Modified { oid }
                }
            }
            Err(COMPONENT_NOT_FOUND) => TrackedState::Missing,
            Err(error) => return Err(error),
        };
        observations.push(TrackedObservation { path: path.to_owned(), state });
    }
    Ok(observations)
}

impl ReadRoots {
    /// Inspect stage-zero v2 SHA-1 entries against raw Windows file bytes.
    /// Results are per-file observations without Git attributes or filters.
    pub fn git_tracked_worktree(&self, path: &str) -> BoundaryResult<Vec<TrackedObservation>> {
        let (repo, root) = self.open_target(path, EntryKind::Directory)?;
        let git = child(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        with_checked_index(&git, |entries| observe_tracked(&repo, &root, entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_index::tests::git_index;
    use std::{fs, io::Cursor, os::windows::fs::MetadataExt, path::Path, time::SystemTime};

    #[test]
    fn rejects_noncanonical_and_protected_paths_before_opening() {
        for path in [b"missing/../x".as_slice(), b"dir/file:stream", b"dir/CON.txt",
                     b"dir/file.", b"dir/file ", b"dir\\file", b"dir/\xff"] {
            assert_eq!(checked_path(path, TrackedScope::Standard), Err(BAD_PATH));
        }
        for path in [b"missing/prod.env".as_slice(), b"hidden/.git/HEAD", b"secrets/a"] {
            assert_eq!(checked_path(path, TrackedScope::Standard), Err(DENIED));
        }
    }

    #[test]
    fn dev_checkout_only_admits_an_exact_gitignore_leaf() {
        use TrackedScope::{DevCheckout, Standard};
        assert_eq!(checked_path(b".gitignore", Standard), Err(DENIED));
        assert_eq!(checked_path(b".gitignore", DevCheckout), Ok(".gitignore"));
        assert_eq!(checked_path(b"src/.gitignore", DevCheckout), Ok("src/.gitignore"));
        for path in [b".gitignore/a".as_slice(), b"src/.GitIgnore", b"src/.gitattributes",
                     b"src/.git/config", b"secrets/.gitignore"] {
            assert_eq!(checked_path(path, DevCheckout), Err(DENIED));
        }
    }

    #[test]
    fn hashes_git_blob_headers_and_raw_bytes() {
        let (empty, count) = hash_blob(&mut Cursor::new(b""), 0).unwrap();
        assert_eq!(super::super::super::hex_digest(&empty), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(count, 0);
        let (lf, _) = hash_blob(&mut Cursor::new(b"a\n"), 2).unwrap();
        let (crlf, _) = hash_blob(&mut Cursor::new(b"a\r\n"), 3).unwrap();
        assert_ne!(lf, crlf);
    }

    #[test]
    fn windows_handles_distinguish_changes_absence_and_sharing_errors() {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let info = fs::symlink_metadata(&target).unwrap();
        assert!(info.is_dir());
        assert_eq!(info.file_attributes() & super::super::super::FILE_ATTRIBUTE_REPARSE_POINT, 0);
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let repo = target.join(format!("scn-worktree-{}-{nanos}", std::process::id()));
        fs::create_dir(&repo).unwrap();
        let (git, a, ab, d) = (repo.join(".git"), repo.join("A"), repo.join("ab"), repo.join("d"));
        fs::create_dir(&git).unwrap();
        let index = git.join("index");
        fs::write(&index, git_index()).unwrap();
        fs::write(&a, b"").unwrap();
        fs::write(&ab, b"new\r\n").unwrap();

        let label = repo.to_str().unwrap().to_owned();
        let roots = ReadRoots::from_args(["--read-root".to_owned(), label.clone()]).unwrap();
        let observations = roots.git_tracked_worktree(&label).unwrap();
        let (oid, _) = hash_blob(&mut Cursor::new(b"new\r\n"), 5).unwrap();
        assert_eq!(observations, [
            TrackedObservation { path: "A".into(), state: TrackedState::Unchanged },
            TrackedObservation { path: "ab".into(), state: TrackedState::Modified { oid } },
            TrackedObservation { path: "d/z".into(), state: TrackedState::Missing },
        ]);

        fs::create_dir(&d).unwrap();
        assert_eq!(roots.git_tracked_worktree(&label).unwrap(), observations);
        fs::remove_dir(&d).unwrap();

        // A file in the place of a parent directory is an error, not absence.
        fs::write(&d, b"not a directory").unwrap();
        assert!(roots.git_tracked_worktree(&label).is_err());
        fs::remove_file(&d).unwrap();

        let writer = fs::OpenOptions::new().write(true).open(&ab).unwrap();
        let error = roots.git_tracked_worktree(&label).unwrap_err();
        assert_eq!(error, "Windows reported a component sharing violation.");
        drop(writer);

        fs::rename(&a, repo.join("wrongcase")).unwrap();
        let alias = repo.join("a");
        fs::rename(repo.join("wrongcase"), &alias).unwrap();
        assert!(roots.git_tracked_worktree(&label).is_err());

        for path in [alias, ab, index] {
            fs::remove_file(path).unwrap();
        }
        fs::remove_dir(git).unwrap();
        fs::remove_dir(repo).unwrap();
    }
}
