//! Compare a bounded loose SHA-1 HEAD tree with a version 2 index.

use crate::git_index::{IndexError, MAX_ENTRIES, MAX_PATH_BYTES, decode_v2_sha1, valid_component};
use crate::sha1_matches;
use std::collections::{BTreeMap, BTreeSet};

pub type ObjectId = [u8; 20];

const MAX_OBJECT_BYTES: usize = 512 * 1024;
const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_JOINED_BYTES: usize = 4 * 1024 * 1024;
const MAX_DEPTH: usize = 32;
const INVALID: StagedError = StagedError::InvalidObject;

#[derive(Debug, PartialEq, Eq)]
pub enum StagedError {
    Index(IndexError),
    MissingObject,
    InvalidObject,
    UnsupportedMode,
    PathCollision,
    LimitExceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobEntry {
    pub oid: ObjectId,
    pub executable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StagedChange {
    pub path: Vec<u8>,
    pub before: Option<BlobEntry>,
    pub after: Option<BlobEntry>,
}

fn tree_id(commit: &[u8]) -> Result<ObjectId, StagedError> {
    let end = commit.iter().position(|&byte| byte == b'\n').ok_or(INVALID)?;
    let line = &commit[..end];
    let hex = line.strip_prefix(b"tree ").filter(|hex| hex.len() == 40).ok_or(INVALID)?;
    let mut id = [0; 20];
    for (byte, pair) in id.iter_mut().zip(hex.chunks_exact(2)) {
        let digit = |value| match value {
            b'0'..=b'9' => Ok(value - b'0'),
            b'a'..=b'f' => Ok(value - b'a' + 10),
            _ => Err(INVALID),
        };
        *byte = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    if id == [0; 20] {
        return Err(INVALID);
    }
    Ok(id)
}

fn payload<'a>(raw: &'a [u8], kind: &[u8]) -> Result<&'a [u8], StagedError> {
    let nul = raw.iter().position(|&byte| byte == 0).ok_or(INVALID)?;
    let data = &raw[nul + 1..];
    let size = raw[..nul].strip_prefix(kind).ok_or(INVALID)?;
    if size != data.len().to_string().as_bytes() {
        return Err(INVALID);
    }
    Ok(data)
}

struct TreeReader<F> {
    load: F,
    bytes_left: usize,
    paths_left: usize,
    entries_left: usize,
    files: BTreeMap<Vec<u8>, BlobEntry>,
}

impl<F: FnMut(&ObjectId, usize) -> Result<Vec<u8>, StagedError>> TreeReader<F> {
    fn object(&mut self, id: &ObjectId) -> Result<Vec<u8>, StagedError> {
        let limit = self.bytes_left.min(MAX_OBJECT_BYTES);
        let raw = (self.load)(id, limit)?;
        self.bytes_left = self.bytes_left.checked_sub(raw.len()).ok_or(StagedError::LimitExceeded)?;
        if raw.len() > limit {
            return Err(StagedError::LimitExceeded);
        }
        if !sha1_matches(&raw, id) {
            return Err(INVALID);
        }
        Ok(raw)
    }

    fn walk(&mut self, id: &ObjectId, prefix: &mut Vec<u8>, depth: usize) -> Result<(), StagedError> {
        if depth > MAX_DEPTH {
            return Err(StagedError::LimitExceeded);
        }
        let raw = self.object(id)?;
        let mut data = payload(&raw, b"tree ")?;
        let mut names = BTreeSet::new();
        let mut previous: Option<(&[u8], u8)> = None;
        while !data.is_empty() {
            self.entries_left = self.entries_left.checked_sub(1).ok_or(StagedError::LimitExceeded)?;
            let space = data.iter().take(7).position(|&byte| byte == b' ').ok_or(INVALID)?;
            let (directory, executable) = match &data[..space] {
                b"40000" => (true, false),
                b"100644" => (false, false),
                b"100755" => (false, true),
                _ => return Err(StagedError::UnsupportedMode),
            };
            data = &data[space + 1..];
            let nul = data.iter().take(MAX_PATH_BYTES + 1).position(|&byte| byte == 0).ok_or(INVALID)?;
            let name = &data[..nul];
            if !valid_component(name) || name.contains(&b'/') {
                return Err(INVALID);
            }
            if !names.insert(name) {
                return Err(StagedError::PathCollision);
            }
            let suffix = if directory { b'/' } else { 0 };
            if previous.is_some_and(|(last, last_suffix)| {
                last.iter().copied().chain([last_suffix]).ge(name.iter().copied().chain([suffix]))
            }) {
                return Err(INVALID);
            }
            previous = Some((name, suffix));
            let (oid, next) = data[nul + 1..].split_at_checked(20).ok_or(INVALID)?;
            let oid: ObjectId = oid.try_into().expect("fixed-width object ID");
            if oid == [0; 20] {
                return Err(INVALID);
            }
            data = next;

            let base_len = prefix.len();
            let path_len = base_len + usize::from(base_len != 0) + name.len();
            if path_len > MAX_PATH_BYTES {
                return Err(StagedError::LimitExceeded);
            }
            self.paths_left = self.paths_left.checked_sub(path_len).ok_or(StagedError::LimitExceeded)?;
            if base_len != 0 {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(name);
            if directory {
                self.walk(&oid, prefix, depth + 1)?;
            } else {
                self.files.insert(prefix.clone(), BlobEntry { oid, executable });
            }
            prefix.truncate(base_len);
        }
        Ok(())
    }
}

pub(crate) fn validate_index_hierarchy(index: &[crate::git_index::IndexEntry<'_>]) -> Result<(), StagedError> {
    let names: BTreeSet<_> = index.iter().map(|entry| entry.path).collect();
    for entry in index {
        let separators = entry.path.iter().enumerate().filter(|(_, byte)| **byte == b'/');
        for (depth, (offset, _)) in separators.enumerate() {
            if depth >= MAX_DEPTH {
                return Err(StagedError::LimitExceeded);
            }
            if names.contains(&entry.path[..offset]) {
                return Err(StagedError::PathCollision);
            }
        }
    }
    Ok(())
}

/// Compare staged entries, in Git path-byte order, against the HEAD commit.
/// The loader returns Git's decompressed object envelope and must enforce the
/// supplied byte limit during I/O and decompression. No blob content is needed.
/// Returned names are Git path bytes and require authorization before file I/O.
pub fn compare_head_and_index(
    head: ObjectId,
    index_bytes: &[u8],
    load: impl FnMut(&ObjectId, usize) -> Result<Vec<u8>, StagedError>,
) -> Result<Vec<StagedChange>, StagedError> {
    let index = decode_v2_sha1(index_bytes).map_err(StagedError::Index)?;
    validate_index_hierarchy(&index)?;
    compare_head_entries(head, &index, load)
}

pub(crate) fn compare_head_entries(
    head: ObjectId, index: &[crate::git_index::IndexEntry<'_>],
    load: impl FnMut(&ObjectId, usize) -> Result<Vec<u8>, StagedError>,
) -> Result<Vec<StagedChange>, StagedError> {
    let mut tree = TreeReader {
        load, bytes_left: MAX_TOTAL_BYTES, paths_left: MAX_JOINED_BYTES,
        entries_left: MAX_ENTRIES, files: BTreeMap::new(),
    };
    let commit = tree.object(&head)?;
    let id = tree_id(payload(&commit, b"commit ")?)?;
    tree.walk(&id, &mut Vec::new(), 0)?;

    let mut changes = Vec::new();
    for entry in index {
        let before = tree.files.remove(entry.path);
        let after = Some(BlobEntry { oid: entry.oid, executable: entry.executable });
        if before != after {
            changes.push(StagedChange { path: entry.path.to_vec(), before, after });
        }
    }
    changes.extend(tree.files.into_iter().map(|(path, before)| StagedChange {
        path, before: Some(before), after: None,
    }));
    changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1_checked::Sha1;

    fn digest(bytes: &[u8]) -> ObjectId {
        Sha1::try_digest(bytes).hash().as_slice().try_into().unwrap()
    }

    #[derive(Default)]
    struct Objects(BTreeMap<ObjectId, Vec<u8>>);

    impl Objects {
        fn object(&mut self, kind: &str, data: &[u8]) -> ObjectId {
            let raw = [format!("{kind} {}\0", data.len()).as_bytes(), data].concat();
            let id = digest(&raw);
            self.0.insert(id, raw);
            id
        }

        fn tree(&mut self, entries: &[(&[u8], &[u8], ObjectId)]) -> ObjectId {
            let mut data = Vec::new();
            for (mode, name, oid) in entries {
                data.extend([*mode, b" ", *name, b"\0", oid].concat());
            }
            self.object("tree", &data)
        }

        fn head(&mut self, root: ObjectId) -> ObjectId {
            let id: String = root.iter().map(|byte| format!("{byte:02x}")).collect();
            self.object("commit", format!("tree {id}\nauthor Fixture <a@example.invalid> 1700000000 +0000\ncommitter Fixture <a@example.invalid> 1700000000 +0000\n\nfixture\n").as_bytes())
        }

        fn compare(&self, head: ObjectId, index: &[u8]) -> Result<Vec<StagedChange>, StagedError> {
            compare_head_and_index(head, index, |id, cap| {
                let raw = self.0.get(id).ok_or(StagedError::MissingObject)?;
                if raw.len() > cap {
                    return Err(StagedError::LimitExceeded);
                }
                Ok(raw.clone())
            })
        }
    }

    fn index(entries: &[(&[u8], bool, ObjectId)]) -> Vec<u8> {
        let mut data = b"DIRC\0\0\0\x02".to_vec();
        data.extend((entries.len() as u32).to_be_bytes());
        for (path, executable, oid) in entries {
            let start = data.len();
            data.resize(start + 40, 0);
            let mode = if *executable { 0o100755u32 } else { 0o100644u32 };
            data[start + 24..start + 28].copy_from_slice(&mode.to_be_bytes());
            data.extend(oid);
            data.extend((path.len() as u16).to_be_bytes());
            data.extend_from_slice(path);
            data.resize(start + (data.len() - start + 1).next_multiple_of(8), 0);
        }
        data.extend(digest(&data));
        data
    }

    fn status(changes: &[StagedChange]) -> Vec<(u8, &[u8])> {
        changes.iter().map(|change| {
            let mode = match (change.before, change.after) {
                (None, Some(_)) => b'A',
                (Some(_), None) => b'D',
                (Some(_), Some(_)) => b'M',
                _ => unreachable!(),
            };
            (mode, change.path.as_slice())
        }).collect()
    }

    #[test]
    fn detects_nested_content_and_mode_changes() {
        let mut objects = Objects::default();
        let before = objects.object("blob", b"old\n");
        let after = objects.object("blob", b"new\n");
        let folder = objects.tree(&[
            (b"100644", b"content.txt", before),
            (b"100644", b"keep.txt", before),
            (b"100644", b"old.txt", before),
        ]);
        let root = objects.tree(&[
            (b"100644", b"dir.txt", before),
            (b"40000", b"dir", folder),
            (b"100644", b"mode.sh", before),
        ]);
        let head = objects.head(root);
        let data = index(&[
            (b"dir.txt", false, before),
            (b"dir/content.txt", false, after),
            (b"dir/keep.txt", false, before),
            (b"dir/new.txt", false, after),
            (b"mode.sh", true, before),
        ]);
        let changes = objects.compare(head, &data).unwrap();
        assert_eq!(status(&changes), [
            (b'M', b"dir/content.txt".as_slice()), (b'A', b"dir/new.txt"),
            (b'D', b"dir/old.txt"), (b'M', b"mode.sh"),
        ]);
        let mode_only = &changes[3];
        assert_eq!(mode_only.before.unwrap().oid, mode_only.after.unwrap().oid);
        assert!(!mode_only.before.unwrap().executable);
        assert!(mode_only.after.unwrap().executable);
    }

    #[test]
    fn permits_file_to_directory_across_snapshots() {
        let mut objects = Objects::default();
        let blob = [1; 20];
        let root = objects.tree(&[(b"100644", b"a", blob)]);
        let head = objects.head(root);
        let changes = objects.compare(head, &index(&[(b"a/b", false, blob)])).unwrap();
        assert_eq!(status(&changes), [(b'D', b"a".as_slice()), (b'A', b"a/b")]);
        assert_eq!(objects.compare(head, &index(&[(b"a", false, blob), (b"a-", false, blob), (b"a/b", false, blob)])), Err(StagedError::PathCollision));
    }

    #[test]
    fn rejects_duplicate_invalid_and_out_of_order_tree_entries() {
        let mut objects = Objects::default();
        let blob = [1; 20];
        let empty = objects.tree(&[]);
        let cases: &[(&[(&[u8], &[u8], ObjectId)], StagedError)] = &[
            (&[(b"100644", b"a", blob), (b"100644", b"a.b", blob), (b"40000", b"a", empty)], StagedError::PathCollision),
            (&[(b"100644", b"../a", blob)], INVALID),
            (&[(b"40000", b"a", empty), (b"100644", b"a.b", blob)], INVALID),
            (&[(b"120000", b"a", blob)], StagedError::UnsupportedMode),
        ];
        for (entries, error) in cases {
            let root = objects.tree(entries);
            let head = objects.head(root);
            assert_eq!(&objects.compare(head, &index(&[])).unwrap_err(), error);
        }
    }

    #[test]
    fn rejects_missing_wrong_hash_and_truncated_objects() {
        let mut objects = Objects::default();
        let child = objects.tree(&[]);
        let root = objects.tree(&[(b"40000", b"child", child)]);
        let head = objects.head(root);
        objects.0.remove(&child);
        assert_eq!(objects.compare(head, &index(&[])), Err(StagedError::MissingObject));
        objects.0.insert(child, b"tree 1\0x".to_vec());
        assert_eq!(objects.compare(head, &index(&[])), Err(INVALID));
        let broken = objects.object("tree", b"100644 a\0short");
        let head = objects.head(broken);
        assert_eq!(objects.compare(head, &index(&[])), Err(INVALID));
    }

    #[test]
    fn permits_shared_tree_objects_but_limits_depth() {
        let mut objects = Objects::default();
        let shared = objects.tree(&[(b"100644", b"x", [1; 20])]);
        let root = objects.tree(&[(b"40000", b"a", shared), (b"40000", b"b", shared)]);
        let head = objects.head(root);
        assert_eq!(status(&objects.compare(head, &index(&[])).unwrap()), [
            (b'D', b"a/x".as_slice()), (b'D', b"b/x"),
        ]);
        let mut nested = shared;
        for _ in 0..MAX_DEPTH {
            nested = objects.tree(&[(b"40000", b"a", nested)]);
        }
        let at_limit = objects.head(nested);
        let tracked_path = [b"a/".repeat(MAX_DEPTH), b"x".to_vec()].concat();
        assert_eq!(objects.compare(at_limit, &index(&[(&tracked_path, false, [1; 20])])), Ok(Vec::new()));

        let too_deep_index = [b"a/".repeat(MAX_DEPTH + 1), b"x".to_vec()].concat();
        assert_eq!(objects.compare(at_limit, &index(&[(&too_deep_index, false, [1; 20])])), Err(StagedError::LimitExceeded));
        let deeper = objects.tree(&[(b"40000", b"a", nested)]);
        let head = objects.head(deeper);
        assert_eq!(objects.compare(head, &index(&[])), Err(StagedError::LimitExceeded));
    }
}
