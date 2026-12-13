//! Scope-limited previews. Every file handle is opened for read access only.
use super::{
    BoundaryResult, COMPONENT_NOT_FOUND, DosPath, EntryKind, FullAccessRoots, ReadRoots, Walk, denied_name,
    final_name, hex_digest, open_component_with_attributes, text_diff::unified,
};
use crate::broker_wire::write_string;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;

const TEXT_MAX: usize = 65_536;
const PREVIEW_CHARS: usize = 32_768;
const PATCH_DIFF_BYTES: usize = 16_384;
const PATCH_PART_BYTES: usize = 4_096;
const REJECTED: &str = "PREVIEW_REJECTED";
const STALE: &str = "STALE_SHA256";
const EDIT_HEADER: &str = "--- current\n+++ proposed\n";
const CREATE_HEADER: &str = "--- absent\n+++ proposed\n";

pub(crate) fn canonical(path: &DosPath) -> String {
    format!("{}{}", path.drive_root(), path.parts.join("\\"))
}

pub(crate) fn source_path(path: &str) -> BoundaryResult<DosPath> {
    let path = DosPath::parse(path).map_err(|_| REJECTED)?;
    if path.parts.iter().any(|part| denied_name(part)) {
        return Err(REJECTED);
    }
    let (leaf, parents) = path.parts.split_last().ok_or(REJECTED)?;
    if parents.iter().any(|part| {
        matches!(part.to_ascii_lowercase().as_str(), "dist" | "build" | "target")
    }) {
        return Err(REJECTED);
    }
    let extension = leaf.rsplit_once('.').map(|(_, suffix)| suffix.to_ascii_lowercase());
    if !extension.as_deref().is_some_and(|value| matches!(value,
        "py" | "pyi" | "md" | "txt" | "json" | "toml" | "yaml" | "yml"
        | "js" | "jsx" | "ts" | "tsx" | "rs" | "go" | "c" | "h" | "cpp" | "hpp"
        | "cs" | "sql" | "css" | "html" | "xml" | "ps1" | "sh" | "ini" | "cfg"
    )) {
        return Err(REJECTED);
    }
    Ok(path)
}

fn sha(text: &str) -> String {
    hex_digest(&Sha256::digest(text.as_bytes()))
}

fn escaped_review(fields: &[(&str, &str)]) -> BoundaryResult<String> {
    let mut result = String::from("{\n");
    for (index, (key, value)) in fields.iter().enumerate() {
        if index != 0 {
            result.push_str(",\n");
        }
        result.push_str("  ");
        write_string(&mut result, key);
        result.push_str(": ");
        write_string(&mut result, value);
        if result.len() + 2 > PREVIEW_CHARS {
            return Err(REJECTED);
        }
    }
    result.push_str("\n}");
    Ok(result)
}

pub(crate) fn edit_value(path: &str, before: &str, content: &str, expected: &str) -> BoundaryResult<Value> {
    let display = unified(before, content, 3, EDIT_HEADER, PREVIEW_CHARS).map_err(|_| REJECTED)?;
    Ok(json!({
        "path": path, "old_sha256": expected, "new_sha256": sha(content),
        "changed": before != content, "diff": display.body, "diff_truncated": display.truncated,
    }))
}

fn create_value(path: &str, content: &str) -> BoundaryResult<Value> {
    if content.len() > PREVIEW_CHARS {
        return Err(REJECTED);
    }
    let digest = sha(content);
    let review = escaped_review(&[
        ("operation", "propose creating exactly ONE absent source file"),
        ("path", path), ("new_sha256", &digest), ("content", content),
    ])?;
    let diff = unified("", content, 3, CREATE_HEADER, PREVIEW_CHARS).map_err(|_| REJECTED)?;
    if diff.truncated {
        return Err(REJECTED);
    }
    Ok(json!({
        "status": "PREVIEW_ONLY", "operation": "create", "path": path, "bytes": content.len(),
        "new_sha256": digest, "diff": diff.body, "full_escaped_review": review,
        "creation_authorized": false,
    }))
}

pub(crate) fn patch_parts_valid(old: &str, new: &str, expected: &str) -> bool {
    !old.is_empty() && old.len() <= PATCH_PART_BYTES && new.len() <= PATCH_PART_BYTES
        && expected.len() == 64 && expected.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn patch_value(path: &str, before: &str, old: &str, new: &str, expected: &str) -> BoundaryResult<Value> {
    patch_details(path, before, old, new, expected).map(|(preview, _)| preview)
}

pub(crate) fn patch_details(
    path: &str, before: &str, old: &str, new: &str, expected: &str,
) -> BoundaryResult<(Value, String)> {
    let position = before.find(old).ok_or(REJECTED)?;
    let step = before[position..].chars().next().ok_or(REJECTED)?.len_utf8();
    if before[position + step..].contains(old) {
        return Err(REJECTED);
    }
    let content = before.replacen(old, new, 1);
    if content.len() > TEXT_MAX {
        return Err(REJECTED);
    }
    let diff = unified(before, &content, 3, EDIT_HEADER, PREVIEW_CHARS).map_err(|_| REJECTED)?;
    if diff.truncated || diff.body.len() > PATCH_DIFF_BYTES {
        return Err(REJECTED);
    }
    let digest = sha(&content);
    let review = escaped_review(&[
        ("operation", "preview one existing source change; NOT authorized"),
        ("path", path), ("old_sha256", expected), ("new_sha256", &digest),
        ("anchor_before", old), ("anchor_after", new), ("diff", &diff.body),
    ])?;
    Ok((json!({
        "status": "PREVIEW_ONLY", "operation": "replace_literal_once", "path": path,
        "old_sha256": expected, "new_sha256": digest, "changed": before != content,
        "diff": diff.body, "complete_escaped_review": review,
        "creation_authorized": false, "write_authorized": false,
    }), content))
}

fn require_absent(parent: &File, leaf: &str) -> BoundaryResult<()> {
    match open_component_with_attributes(parent, leaf, false, OBJ_CASE_INSENSITIVE) {
        Err(COMPONENT_NOT_FOUND) => Ok(()),
        _ => Err(REJECTED),
    }
}

impl FullAccessRoots {
    fn open_absent_destination(&self, path: &str) -> BoundaryResult<(Walk, File)> {
        let mut destination = DosPath::parse(path).map_err(|_| "InvalidDestination")?;
        let leaf = destination.parts.pop().ok_or("InvalidDestination")?;
        if denied_name(&leaf) {
            return Err("InvalidDestination");
        }
        let opened = self.0.open_target(&canonical(&destination), EntryKind::Directory)
            .map_err(|_| "FullScopeRequired")?;
        require_absent(&opened.1, &leaf).map_err(|_| "DestinationUnavailable")?;
        Ok(opened)
    }

    pub(crate) fn source_patch_proof(
        &self, path: &str, old: &str, new: &str, expected: &str,
    ) -> BoundaryResult<(bool, usize, String)> {
        let (preview, bytes) = self.0.preview_source_patch_details(path, old, new, expected)?;
        let changed = preview["changed"].as_bool().ok_or(REJECTED)?;
        let digest = preview["new_sha256"].as_str().ok_or(REJECTED)?.to_owned();
        Ok((changed, bytes, digest))
    }

    pub(crate) fn check_create_target(&self, path: &str) -> BoundaryResult<()> {
        self.open_absent_destination(path).map(|_| ())
    }

    pub(crate) fn check_move_file(&self, source: &str, destination: &str) -> BoundaryResult<()> {
        // The shared walk admits only an ordinary single-link file. Keep it
        // and both parent chains open while checking the destination.
        let (source_walk, _source_file) = self.0.open_target(source, EntryKind::File)
            .map_err(|_| "MoveSourceUnavailable")?;
        let (destination_walk, _destination_parent) = self.open_absent_destination(destination)?;
        if !source_walk.volume.eq_ignore_ascii_case(&destination_walk.volume) {
            return Err("MoveVolumeMismatch");
        }
        Ok(())
    }


    pub(crate) fn preview_disposable_text_edit(
        &self, path: &str, disposable_root: &str, content: &str, expected: &str,
    ) -> BoundaryResult<Value> {
        let mut target = DosPath::parse(path).map_err(|_| "InvalidDisposableEditTarget")?;
        let leaf = target.parts.pop().ok_or("InvalidDisposableEditTarget")?;
        let root = DosPath::parse(disposable_root).map_err(|_| "InvalidDisposableEditTarget")?;
        let text = target == root && leaf.starts_with("owner-edit-pilot-") && leaf.ends_with(".txt");
        let fixture = leaf == "counter.py" && target.within(&root)
            && target.parts.get(root.parts.len()..).is_some_and(|parts| parts == ["edit-e2e"]);
        if !(text || fixture) {
            return Err("InvalidDisposableEditTarget");
        }
        self.check_cwd(&canonical(&target))?;
        self.0.preview_text_edit(path, content, expected)
    }

    pub(crate) fn check_disposable_text_create(&self, path: &str, disposable_root: &str) -> BoundaryResult<()> {
        let mut target = DosPath::parse(path).map_err(|_| "InvalidDisposableCreateTarget")?;
        let leaf = target.parts.pop().ok_or("InvalidDisposableCreateTarget")?;
        let expected = DosPath::parse(disposable_root).map_err(|_| "InvalidDisposableCreateTarget")?;
        let label = leaf.strip_prefix("owner-edit-pilot-").and_then(|s| s.strip_suffix(".txt"))
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')));
        if target != expected || label.is_none() || denied_name(&leaf) {
            return Err("InvalidDisposableCreateTarget");
        }
        let (_walk, parent) = self.0.open_target(&canonical(&target), EntryKind::Directory)
            .map_err(|_| "FullScopeRequired")?;
        require_absent(&parent, &leaf).map_err(|_| "CreateTargetUnavailable")
    }
}

impl ReadRoots {
    fn preview_snapshot(&self, path: &str, expected: &str) -> BoundaryResult<String> {
        let before = self.read_text(path, TEXT_MAX).map_err(|_| REJECTED)?;
        if before["sha256"].as_str() != Some(expected) {
            return Err(STALE);
        }
        Ok(before["content"].as_str().ok_or(REJECTED)?.to_owned())
    }

    pub fn preview_text_edit(&self, path: &str, content: &str, expected: &str) -> BoundaryResult<Value> {
        if content.len() > TEXT_MAX {
            return Err(REJECTED);
        }
        let before = self.preview_snapshot(path, expected)?;
        let normalized = canonical(&DosPath::parse(path).map_err(|_| REJECTED)?);
        edit_value(&normalized, &before, content, expected)
    }

    pub fn preview_source_create(&self, path: &str, content: &str) -> BoundaryResult<Value> {
        let mut target = source_path(path)?;
        let normalized = canonical(&target);
        let leaf = target.parts.pop().ok_or(REJECTED)?;
        let (_walk, parent) = self.open_target(&canonical(&target), EntryKind::Directory)
            .map_err(|_| REJECTED)?;
        let parent_name = final_name(&parent).map_err(|_| REJECTED)?;
        require_absent(&parent, &leaf)?;
        let preview = create_value(&normalized, content)?;
        require_absent(&parent, &leaf)?;
        if final_name(&parent).map_err(|_| REJECTED)? != parent_name {
            return Err(REJECTED);
        }
        Ok(preview)
    }

    pub fn preview_source_patch(
        &self, path: &str, old: &str, new: &str, expected: &str,
    ) -> BoundaryResult<Value> {
        self.preview_source_patch_details(path, old, new, expected).map(|(preview, _)| preview)
    }

    fn preview_source_patch_details(
        &self, path: &str, old: &str, new: &str, expected: &str,
    ) -> BoundaryResult<(Value, usize)> {
        let target = source_path(path)?;
        if !patch_parts_valid(old, new, expected) {
            return Err(REJECTED);
        }
        let before = self.preview_snapshot(path, expected)?;
        let value = patch_value(&canonical(&target), &before, old, new, expected)?;
        if self.preview_snapshot(path, expected)? != before {
            return Err(STALE);
        }
        let bytes = before.len() - old.len() + new.len();
        Ok((value, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_patch_rejects_an_overlong_review_even_for_a_single_anchor() {
        let before = format!("{}\nANCHOR\n", "x".repeat(PATCH_DIFF_BYTES + 1));
        assert_eq!(
            patch_value(r"D:\Synthetic\sample.rs", &before, "ANCHOR", "replacement", &sha(&before)),
            Err(REJECTED),
        );
    }

    #[test]
    fn matches_python_source_preview_recipes() {
        let vectors: Vec<Value> = serde_json::from_str(
            include_str!("../tests/edit_preview_vectors.json"),
        ).unwrap();
        for vector in vectors {
            let text = |key: &str| vector[key].as_str().unwrap();
            let path = text("path");
            assert!(source_path(path).is_ok());
            let preview = match text("kind") {
                "create" => create_value(path, text("content")),
                "patch" => patch_value(path, text("before"), text("old"), text("new"), text("sha")),
                _ => unreachable!("unknown vector"),
            };
            assert_eq!(preview.unwrap(), vector["expected"], "{}", text("kind"));
        }
    }

    #[test]
    fn anchored_absence_distinguishes_missing_existing_and_case_alias() {
        use std::{fs, os::windows::fs::MetadataExt, path::Path, time::SystemTime};
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let metadata = fs::symlink_metadata(&base).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.file_attributes() & super::super::FILE_ATTRIBUTE_REPARSE_POINT, 0);
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let fixture = base.join(format!("scn-preview-{}-{nanos}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        let existing = fixture.join("Present.txt");
        fs::write(&existing, b"fixture").unwrap();
        let root = fixture.to_str().unwrap();
        let scopes = ReadRoots::from_args(["--read-root".into(), root.into()]).unwrap();
        let (walk, parent) = scopes.open_target(root, EntryKind::Directory).unwrap();
        let missing = require_absent(&parent, "Absent.txt");
        let present = require_absent(&parent, "Present.txt");
        let alias = require_absent(&parent, "present.txt");
        drop(parent);
        drop(walk);
        let before_cleanup = fs::read(&existing).unwrap();
        let still_absent = !fixture.join("Absent.txt").exists();
        fs::remove_file(existing).unwrap();
        fs::remove_dir(fixture).unwrap();
        assert_eq!(missing, Ok(()));
        assert_eq!(present, Err(REJECTED));
        assert_eq!(alias, Err(REJECTED));
        assert_eq!(before_cleanup, b"fixture");
        assert!(still_absent);
    }

    #[test]
    fn rejects_hidden_and_build_targets_and_overlapping_anchors() {
        for target in [r"D:\x\target\a.rs", r"D:\x\BUILD\a.txt", r"D:\x\.git\file.py",
                       r"D:\x\prod.env", r"D:\x\CON.txt", r"D:\x\abcd.rs:stream"] {
            assert!(source_path(target).is_err());
        }
        let path = r"D:\x\a.txt";
        assert_eq!(patch_value(path, "aaaa", "aaa", "b", &sha("aaaa")), Err(REJECTED));
        assert_eq!(patch_value(path, "xx yy xx", "xx", "a", &sha("xx yy xx")), Err(REJECTED));
        assert!(!patch_parts_valid("", "x", &sha("")));
        assert!(create_value(path, &"\u{7d42}".repeat(11_000)).is_err());
    }
}
