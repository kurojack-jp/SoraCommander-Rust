//! Bounded local update preview for supported loose SHA-1 objects.
use super::git_log::{history_objects, linear_parent, loose_commit};
use super::{BAD_REF, HEAD_CAP, NOT_REPO, PACKED_REFS_CAP, child, oid, read, value};
use super::super::{BoundaryResult, EntryKind, RACE, ReadRoots, identity};
use super::super::directory_entries::visit_native;
use crate::update_release::{release_tags, version_parts};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, HashSet}, fs::File};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

const MAX_TAG_REFS: usize = 512;
const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_TAG_LIST_BYTES: usize = 65_536;
const MAX_HISTORY: usize = 1024;
const BYTE_BUDGET: usize = 8 * 1024 * 1024;
const LIMIT: &str = "Local release history exceeds the supported limit.";
const UNSUPPORTED: &str = "Local release history has an unsupported object.";

fn sha1_ref(text: &str) -> BoundaryResult<String> {
    if text.len() != 40 || oid(text).as_deref() != Some(text) {
        return Err(BAD_REF);
    }
    Ok(text.to_owned())
}

fn tag_refs(git: &File) -> BoundaryResult<BTreeMap<String, String>> {
    if child(git, "packed-refs.lock", EntryKind::Either)?.is_some() {
        return Err(RACE);
    }
    let mut tags = BTreeMap::new();
    if let Some(packed) = child(git, "packed-refs", EntryKind::File)? {
        let data = read(&packed, PACKED_REFS_CAP)?;
        for line in std::str::from_utf8(&data).map_err(|_| BAD_REF)?.lines() {
            if line.is_empty() || line.starts_with(['#', '^']) {
                continue;
            }
            let (id, name) = line.split_once(' ').ok_or(BAD_REF)?;
            let Some(tag) = name.strip_prefix("refs/tags/") else { continue };
            if version_parts(tag).is_some() {
                if tags.insert(tag.to_owned(), sha1_ref(id)?).is_some() {
                    return Err(BAD_REF);
                }
                if tags.len() > MAX_TAG_REFS {
                    return Err(LIMIT);
                }
            }
        }
    }
    let refs = child(git, "refs", EntryKind::Directory)?.ok_or(NOT_REPO)?;
    if let Some(folder) = child(&refs, "tags", EntryKind::Directory)? {
        let mut entries = 0;
        visit_native(&folder, |entry| {
            entries += 1;
            if entries > MAX_DIRECTORY_ENTRIES {
                return Err(LIMIT);
            }
            let name = entry.name.ok_or(BAD_REF)?;
            if name.strip_suffix(".lock").is_some_and(|tag| version_parts(tag).is_some()) {
                return Err(RACE);
            }
            if version_parts(&name).is_none() {
                return Ok(());
            }
            if entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(BAD_REF);
            }
            if entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                return Ok(());
            }
            let file = child(&folder, &name, EntryKind::File)?.ok_or(RACE)?;
            if identity(&file)?.1 != entry.id {
                return Err(RACE);
            }
            let id = sha1_ref(value(&read(&file, HEAD_CAP)?)?)?;
            // A loose ref overrides its older packed entry.
            tags.insert(name, id);
            if tags.len() > MAX_TAG_REFS {
                return Err(LIMIT);
            }
            Ok(())
        })?;
    }
    Ok(tags)
}

fn tag_target(raw: &[u8]) -> BoundaryResult<Option<String>> {
    let separator = raw.iter().position(|&byte| byte == 0).ok_or(UNSUPPORTED)?;
    let header = std::str::from_utf8(&raw[..separator]).map_err(|_| UNSUPPORTED)?;
    let (kind, length) = header.split_once(' ').ok_or(UNSUPPORTED)?;
    let body = &raw[separator + 1..];
    if length != body.len().to_string() {
        return Err(UNSUPPORTED);
    }
    match kind {
        "commit" | "tree" | "blob" => return Ok(None), // A lightweight ref.
        "tag" => {}
        _ => return Err(UNSUPPORTED),
    }
    if body.contains(&0) {
        return Err(UNSUPPORTED);
    }
    let mut lines = std::str::from_utf8(body).map_err(|_| UNSUPPORTED)?.split_terminator('\n');
    let target = lines.next().and_then(|line| line.strip_prefix("object ")).ok_or(UNSUPPORTED)?;
    if lines.next() != Some("type commit")
        || lines.next().and_then(|line| line.strip_prefix("tag ")).is_none_or(str::is_empty)
    {
        return Err(UNSUPPORTED);
    }
    Ok(Some(sha1_ref(target)?))
}

struct History<'a> {
    objects: &'a File,
    raw_left: usize,
    expanded_left: usize,
    parents: BTreeMap<String, Option<String>>,
}

impl History<'_> {
    fn object(&mut self, id: &str) -> BoundaryResult<Vec<u8>> {
        loose_commit(self.objects, id, &mut self.raw_left, &mut self.expanded_left)
    }

    fn ancestors(&mut self, head: &str) -> BoundaryResult<HashSet<String>> {
        let mut seen = HashSet::new();
        let mut current = Some(head.to_owned());
        while let Some(id) = current {
            if !seen.insert(id.clone()) {
                return Err(UNSUPPORTED);
            }
            current = if let Some(parent) = self.parents.get(&id) {
                parent.clone()
            } else {
                if self.parents.len() == MAX_HISTORY {
                    return Err(LIMIT);
                }
                let parent = linear_parent(&self.object(&id)?, id.len())?;
                self.parents.insert(id, parent.clone());
                parent
            };
        }
        Ok(seen)
    }
}

impl ReadRoots {
    pub(crate) fn update_local_preview(&self, path: &str) -> BoundaryResult<Value> {
        let checkout = self.update_checkout_refs(path)?;
        let (head, origin_main) = &checkout;
        let (_walk, root) = self.open_target(path, EntryKind::Directory)?;
        let git = child(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let objects = history_objects(&git)?;
        let refs = tag_refs(&git)?;
        let mut history = History {
            objects: &objects, raw_left: BYTE_BUDGET, expanded_left: BYTE_BUDGET,
            parents: BTreeMap::new(),
        };
        let mut annotated = BTreeMap::new();
        let mut listing = String::new();
        for (tag, id) in &refs {
            if let Some(target) = tag_target(&history.object(id)?)? {
                if listing.len() + tag.len() + 5 > MAX_TAG_LIST_BYTES {
                    return Err(LIMIT);
                }
                listing.push_str("tag ");
                listing.push_str(tag);
                listing.push('\n');
                annotated.insert(tag.as_str(), target);
            }
        }
        let tags = release_tags(&listing)?;
        let latest = *tags.last().ok_or(UNSUPPORTED)?;
        let target = annotated.get(latest).ok_or(UNSUPPORTED)?;
        if !history.ancestors(origin_main)?.contains(target) {
            return Err("Release target is not reachable from the local origin/main ref.");
        }
        let local = history.ancestors(head)?;
        let mut incoming = Vec::new();
        let disposition = if local.contains(target) {
            "already_current"
        } else {
            let proposed = history.ancestors(target)?;
            if !proposed.contains(head) {
                return Err("Local main cannot fast-forward to the selected release.");
            }
            incoming.extend(tags.iter().copied().filter(|tag| {
                annotated.get(tag).is_some_and(|id| proposed.contains(id) && !local.contains(id))
            }));
            "fast_forward"
        };
        if self.update_checkout_refs(path)? != checkout || tag_refs(&git)? != refs {
            return Err(RACE);
        }
        Ok(json!({
            "disposition": disposition,
            "head": head,
            "target_commit": target,
            "latest": latest,
            "incoming_tags": incoming,
            "checkout_verified": true,
            "local_origin_main_reachable": true,
            "origin_verified": false,
            "idle_verified": false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{UNSUPPORTED, tag_target};

    #[test]
    fn distinguishes_annotated_releases_and_rejects_unsupported_targets() {
        let id = "a".repeat(40);
        let make = |kind: &str, body: &str| format!("{kind} {}\0{body}", body.len());
        let annotated = make("tag", &format!("object {id}\ntype commit\ntag v1.2.3\n\nmessage\n"));
        assert_eq!(tag_target(annotated.as_bytes()).unwrap(), Some(id.clone()));
        let nested = make("tag", &format!("object {id}\ntype tag\ntag v1.2.3\n\nmessage\n"));
        assert_eq!(tag_target(nested.as_bytes()), Err(UNSUPPORTED));
        assert_eq!(tag_target(make("blob", "lightweight").as_bytes()).unwrap(), None);
        assert_eq!(tag_target(b"tag 999\0wrong length"), Err(UNSUPPORTED));
    }
}
