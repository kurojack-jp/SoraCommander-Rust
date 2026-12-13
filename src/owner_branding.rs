//! Read-only inspection of the fixed Owner branding files in a release candidate.
use super::{BoundaryResult, COMPONENT_NOT_FOUND, EntryKind, ReadRoots, Walk, hash_stream};
use crate::release_checks::with_rust_gates;
use serde_json::{Value, json};
use std::fs::File;
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;

const REQUIRED: [&str; 3] = [
    "plugin-icon.png",
    "SoraCommander.ico",
    "owner-review-portrait-256.png",
];
const MAX_ASSET_BYTES: usize = 2 * 1024 * 1024;
const INVALID_SIZE: &str = "Invalid branding asset size.";

pub struct BrandingEvidence {
    missing: Vec<&'static str>,
    files: Vec<(&'static str, u64, String)>,
}

impl BrandingEvidence {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }

    pub fn report(&self) -> Value {
        with_rust_gates(json!({
            "status": if self.ready() { "BRANDING_PREFLIGHT_PASS" } else { "BRANDING_PREFLIGHT_INCOMPLETE" },
            "ready": self.ready(),
            "missing": self.missing,
            "files": self.files,
            "release_authorized": false,
            "product_ready": false,
            "remote_ready": false,
        }))
    }
}

fn if_present<T>(result: BoundaryResult<T>) -> BoundaryResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(COMPONENT_NOT_FOUND) => Ok(None),
        Err(error) => Err(error),
    }
}

fn directory(path: &str) -> BoundaryResult<Walk> {
    let roots = ReadRoots::from_args(["--read-root".to_owned(), path.to_owned()])?;
    let (mut walk, root) = roots.open_target(path, EntryKind::Directory)?;
    walk.parents.push(root);
    Ok(walk)
}

fn read_asset(parent: &Walk, name: &str) -> BoundaryResult<Option<(File, u64, String)>> {
    let Some(file) = if_present(parent.open_child(name, EntryKind::File, OBJ_CASE_INSENSITIVE))? else {
        return Ok(None);
    };
    let (digest, bytes, _) = ReadRoots::read_pinned_file(
        &parent.child_name(name), &file, MAX_ASSET_BYTES, INVALID_SIZE, hash_stream,
    )?;
    Ok(Some((file, bytes, digest)))
}

pub fn inspect(
    candidate_root: &str, source_branding: Option<&str>,
) -> BoundaryResult<BrandingEvidence> {
    let candidate = if_present(directory(candidate_root).and_then(|mut walk| {
        let branding = walk.open_with_attributes("branding", EntryKind::Directory, OBJ_CASE_INSENSITIVE)?;
        walk.parents.push(branding);
        Ok(walk)
    }))?;
    let source = match source_branding {
        Some(path) => if_present(directory(path))?,
        None => None,
    };
    let mut evidence = BrandingEvidence { missing: Vec::new(), files: Vec::new() };
    let Some(candidate) = candidate else {
        evidence.missing.extend(REQUIRED);
        return Ok(evidence);
    };

    // Keep every observed asset open for read sharing only until all comparisons finish.
    let mut pinned_assets = Vec::new();
    for name in REQUIRED {
        let Some((file, bytes, digest)) = read_asset(&candidate, name)? else {
            evidence.missing.push(name);
            continue;
        };
        if bytes == 0 {
            return Err(INVALID_SIZE);
        }
        if source_branding.is_some() {
            let source_asset = "Missing source branding asset.";
            let source = source.as_ref().ok_or(source_asset)?;
            let (expected_file, _, expected_digest) = read_asset(source, name)?.ok_or(source_asset)?;
            if expected_digest != digest {
                return Err("Branding bytes differ from source.");
            }
            pinned_assets.push(expected_file);
        }
        pinned_assets.push(file);
        evidence.files.push((name, bytes, digest));
    }
    Ok(evidence)
}
