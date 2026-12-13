use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    owner_review::{FileProposal, OwnerReview},
    read_files::{
        BoundaryResult, FullAccessRoots, MAX_READ_BYTES, hex_digest,
        broker_file_boundary::{ReplaceFailure, TextReplacement, TextSnapshot, TextVersion, WritePath},
        edit_preview::{canonical, patch_details, patch_parts_valid, source_path},
    },
};

use super::{rejected, review_approval, review_unavailable, unknown};

const REJECTED: &str = "PREVIEW_REJECTED";

pub(super) trait TextFiles {
    type Version: Eq;

    fn snapshot_text(&self, path: &WritePath) -> BoundaryResult<TextSnapshot<Self::Version>>;
    fn replace_text(
        &self, path: &WritePath, reviewed: &Self::Version, replacement: &TextReplacement<'_>,
        still_current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure>;
}

impl TextFiles for FullAccessRoots {
    type Version = TextVersion;

    fn snapshot_text(&self, path: &WritePath) -> BoundaryResult<TextSnapshot<TextVersion>> {
        self.snapshot_text(path)
    }

    fn replace_text(
        &self, path: &WritePath, reviewed: &TextVersion, replacement: &TextReplacement<'_>,
        still_current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure> {
        self.replace_text(path, reviewed, replacement, still_current)
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Patch<T> {
    pub(super) before: TextSnapshot<T>,
    pub(super) content: String,
    pub(super) new_sha256: String,
    pub(super) diff: String,
}

pub(super) fn preview<F: TextFiles>(
    files: &F, target: &WritePath, canonical: &str, old: &str, new: &str, expected: &str,
) -> BoundaryResult<Patch<F::Version>> {
    let before = files.snapshot_text(target)?;
    if before.content.len() > MAX_READ_BYTES || hex_digest(&Sha256::digest(before.content.as_bytes())) != expected {
        return Err(REJECTED);
    }
    let (preview, content) = patch_details(canonical, &before.content, old, new, expected)?;
    if files.snapshot_text(target)? != before {
        return Err(REJECTED);
    }
    Ok(Patch {
        before, content,
        new_sha256: preview["new_sha256"].as_str().ok_or(REJECTED)?.into(),
        diff: preview["diff"].as_str().ok_or(REJECTED)?.into(),
    })
}

pub(super) fn run(
    files: &impl TextFiles, review: &OwnerReview, path: &str, old: &str, new: &str, expected: &str,
) -> Value {
    if review.dialog_open() {
        return review_unavailable();
    }
    let (Ok(target), Ok(normalized)) = (WritePath::parse(path), source_path(path)) else { return rejected() };
    if !patch_parts_valid(old, new, expected) {
        return rejected();
    }
    let normalized = canonical(&normalized);
    let Ok(reviewed) = preview(files, &target, &normalized, old, new, expected) else { return rejected() };
    let proposal = FileProposal::Edit {
        path: normalized.clone(), old_sha256: expected.into(),
        new_sha256: reviewed.new_sha256.clone(), diff: reviewed.diff.clone(),
    };
    let approval = match review_approval(review, proposal) {
        Ok(approval) => approval,
        Err(result) => return result,
    };
    let current = || review.file_approval_current(&approval);
    if !current() || !matches!(preview(files, &target, &normalized, old, new, expected), Ok(again) if again == reviewed)
        || !current()
    {
        return rejected();
    }
    if reviewed.content == reviewed.before.content {
        return json!({"status":"UNCHANGED_LOCAL_DEV","bytes":reviewed.content.len(),"sha256":expected});
    }
    let replacement = TextReplacement {
        content: reviewed.content.as_bytes(), old_sha256: expected, new_sha256: &reviewed.new_sha256,
    };
    match files.replace_text(&target, &reviewed.before.version, &replacement, current) {
        Ok(()) => json!({"status":"REPLACED_LOCAL_DEV","bytes":reviewed.content.len(),"sha256":reviewed.new_sha256}),
        Err(ReplaceFailure::NotStarted) => rejected(),
        Err(ReplaceFailure::OutcomeUnknown | ReplaceFailure::VerificationFailed) => unknown(),
    }
}
