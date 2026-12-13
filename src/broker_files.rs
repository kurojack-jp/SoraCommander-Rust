//! One synchronous, locally reviewed file operation per Broker call.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    owner_review::{FILE_BODY_MAX_UNITS, FileApproval, FileProposal, FileReview, OwnerReview},
    read_files::{
        FullAccessRoots, MAX_READ_BYTES, hex_digest,
        broker_file_boundary::{Fingerprint, HeldSource, HeldTarget, Rename, WritePath},
    },
};

mod patch;
pub(crate) mod pilot;
pub(crate) mod source_review;

pub(super) enum Operation<'a> {
    Directory(&'a str),
    Create { path: &'a str, content: &'a str },
    Move { source: &'a str, destination: &'a str },
}

pub(super) fn apply(roots: &FullAccessRoots, review: &OwnerReview, operation: Operation<'_>) -> Value {
    run(roots, review, operation)
}

pub(super) fn apply_patch(
    roots: &FullAccessRoots, review: &OwnerReview, path: &str, old: &str, new: &str, expected: &str,
) -> Value {
    patch::run(roots, review, path, old, new, expected)
}

fn run(files: &impl Files, review: &OwnerReview, operation: Operation<'_>) -> Value {
    if review.dialog_open() {
        return review_unavailable();
    }
    let target = match operation {
        Operation::Directory(path) | Operation::Create { path, .. } => path,
        Operation::Move { destination, .. } => destination,
    };
    let Ok(target) = WritePath::parse(target) else { return rejected() };
    let (proposal, change) = match operation {
        Operation::Directory(path) => (FileProposal::Directory { path: path.into() }, Change::Directory),
        Operation::Create { path, content } => {
            if content.len() > MAX_READ_BYTES {
                return if content.encode_utf16().take(FILE_BODY_MAX_UNITS + 1).count() > FILE_BODY_MAX_UNITS {
                    review_unavailable()
                } else {
                    rejected()
                };
            }
            let sha256 = hex_digest(&Sha256::digest(content.as_bytes()));
            let proposal = FileProposal::Create { path: path.into(), content: content.into(), sha256: sha256.clone() };
            (proposal, Change::Create { content: content.as_bytes(), sha256 })
        }
        Operation::Move { source, destination } => {
            let Ok(path) = WritePath::parse(source) else { return rejected() };
            if target.within(&path) { return rejected(); }
            let Ok(identity) = files.inspect_source(&path) else { return rejected() };
            let proposal = FileProposal::Move { source: source.into(), destination: destination.into() };
            (proposal, Change::Move { path, identity })
        }
    };
    // Do not pin the reviewed names while waiting for Owner input.
    let Ok((_, reviewed_parent)) = files.absent(&target) else { return rejected() };
    let approval = match review_approval(review, proposal) {
        Ok(approval) => approval,
        Err(result) => return result,
    };

    let Ok((parent, current_parent)) = files.absent(&target) else { return rejected() };
    if current_parent != reviewed_parent || !review.file_approval_current(&approval) {
        return rejected();
    }
    match change {
        Change::Directory => create_result(files.create_directory(&parent)),
        Change::Create { content, sha256 } => create_result(files.create_file(&parent, content, &sha256)),
        Change::Move { path, identity } => {
            let Ok((source, current_identity)) = files.hold_source(&path) else { return rejected() };
            // The exclusive open can take time. The approved binding and its
            // deadline must still hold after the source identity is established.
            if current_identity != identity || !review.file_approval_current(&approval) {
                return rejected();
            }
            match files.move_file(&parent, source, &identity) {
                Rename::Verified => json!({"status":"MOVED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"}),
                Rename::RefusedInPlace => rejected(),
                Rename::Uncertain => unknown(),
            }
        }
    }
}

fn review_approval(review: &OwnerReview, proposal: FileProposal) -> Result<FileApproval, Value> {
    match review.review_file(proposal) {
        Ok(FileReview::Approved(approval)) => Ok(approval),
        Ok(FileReview::Denied) => Err(json!({"status":"DENIED","outcome":"NOT_STARTED"})),
        Ok(FileReview::Expired) => Err(timed_out("EXPIRED")),
        Ok(FileReview::Closed) => Err(timed_out("CLOSED")),
        Err(_) => Err(review_unavailable()),
    }
}

enum Change<'a, I> {
    Directory,
    Create { content: &'a [u8], sha256: String },
    Move { path: WritePath, identity: I },
}

fn create_result(result: Result<(), &'static str>) -> Value {
    if result.is_ok() {
        json!({"status":"CREATED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"})
    } else {
        unknown()
    }
}

fn rejected() -> Value {
    json!({"status":"REJECTED","outcome":"NOT_STARTED","error":"DevOperationFailed","retry_allowed":false})
}

fn unknown() -> Value {
    json!({"status":"OUTCOME_UNKNOWN","outcome":"UNKNOWN","error":"DevOperationFailed","retry_allowed":false})
}

fn timed_out(reason: &'static str) -> Value {
    json!({"status":"TIMED_OUT","stage":"FILE_GUI","reason":reason,"approval_state":"EXPIRED",
        "write_outcome":"NOT_STARTED","auto_retry":false,"required_action":"REPORT_AND_WAIT"})
}

fn review_unavailable() -> Value {
    json!({"status":"ERROR","error":"ReviewUnavailable","write_outcome":"NOT_STARTED",
        "auto_retry":false,"required_action":"REPORT_AND_WAIT"})
}

trait Files {
    type Identity: Eq;
    type Target;
    type Source;

    fn absent(&self, path: &WritePath) -> Result<(Self::Target, Self::Identity), &'static str>;
    fn inspect_source(&self, path: &WritePath) -> Result<Self::Identity, &'static str>;
    fn hold_source(&self, path: &WritePath) -> Result<(Self::Source, Self::Identity), &'static str>;
    fn create_directory(&self, target: &Self::Target) -> Result<(), &'static str>;
    fn create_file(&self, target: &Self::Target, bytes: &[u8], sha256: &str) -> Result<(), &'static str>;
    fn move_file(&self, target: &Self::Target, source: Self::Source, identity: &Self::Identity) -> Rename;
}

impl Files for FullAccessRoots {
    type Identity = Fingerprint;
    type Target = HeldTarget;
    type Source = HeldSource;

    fn absent(&self, path: &WritePath) -> Result<(HeldTarget, Fingerprint), &'static str> { self.absent_file_target(path) }
    fn inspect_source(&self, path: &WritePath) -> Result<Fingerprint, &'static str> { self.inspect_move_source(path) }
    fn hold_source(&self, path: &WritePath) -> Result<(HeldSource, Fingerprint), &'static str> { self.hold_move_source(path) }
    fn create_directory(&self, target: &HeldTarget) -> Result<(), &'static str> { target.create_directory() }
    fn create_file(&self, target: &HeldTarget, bytes: &[u8], sha256: &str) -> Result<(), &'static str> {
        target.create_file(bytes, sha256)
    }
    fn move_file(&self, target: &HeldTarget, source: HeldSource, identity: &Fingerprint) -> Rename {
        target.move_file(source, identity)
    }
}

#[cfg(test)]
mod tests;
