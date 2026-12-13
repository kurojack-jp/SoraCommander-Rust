//! Offline release tag selection for the update tool.
use crate::git_remote_check::git_hash;
use serde::{Deserialize, de::DeserializeOwned};
use std::io::Read;

const MAX_TAG_OUTPUT_BYTES: usize = 65_536;
const MAX_EVIDENCE_BYTES: usize = 262_144;
const NO_RELEASE_TAG: &str = "No annotated vX.Y.Z release tag was found.";
const OFFICIAL_ORIGIN: &str = "https://github.com/kurojack-jp/SoraCommander";
const OFFICIAL_CLONE_URL: &str = "https://github.com/kurojack-jp/SoraCommander.git";

pub(crate) fn official_origin(url: &str) -> bool {
    matches!(url, OFFICIAL_ORIGIN | OFFICIAL_CLONE_URL)
}

pub(crate) fn standard_fetch_refspec(fetch: &str) -> bool {
    matches!(
        fetch.strip_prefix('+').unwrap_or(fetch),
        "refs/heads/*:refs/remotes/origin/*" | "refs/heads/main:refs/remotes/origin/main",
    )
}

pub(crate) fn version_parts(tag: &str) -> Option<[&str; 3]> {
    let (major, rest) = tag.strip_prefix('v')?.split_once('.')?;
    let (minor, patch) = rest.split_once('.')?;
    let parts = [major, minor, patch];
    parts.iter().all(|part| {
        !part.is_empty() && (*part == "0" || !part.starts_with('0'))
            && part.bytes().all(|byte| byte.is_ascii_digit())
    }).then_some(parts)
}

pub(crate) fn release_tags(output: &str) -> Result<Vec<&str>, &'static str> {
    let mut tags: Vec<_> = output.lines().filter_map(|row| {
        let ("tag", tag) = row.split_once(' ')? else { return None };
        version_parts(tag).map(|version| (tag, version))
    }).collect();
    // Compare decimal digits directly so large components cannot overflow.
    tags.sort_unstable_by(|(_, left), (_, right)| {
        left.iter().zip(right).map(|(left, right)| {
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        }).find(|order| !order.is_eq()).unwrap_or(std::cmp::Ordering::Equal)
    });
    tags.dedup_by_key(|(tag, _)| *tag);
    if tags.is_empty() {
        return Err(NO_RELEASE_TAG);
    }
    Ok(tags.into_iter().map(|(tag, _)| tag).collect())
}

/// Inspect the output of a local Git tag listing supplied by the caller.
pub fn inspect(input: impl Read) -> Result<serde_json::Value, &'static str> {
    let mut bytes = Vec::new();
    input.take((MAX_TAG_OUTPUT_BYTES + 1) as u64).read_to_end(&mut bytes)
        .map_err(|_| "Release tag listing is unavailable.")?;
    if bytes.len() > MAX_TAG_OUTPUT_BYTES {
        return Err("Release tag listing exceeds 65536 bytes.");
    }
    let output = std::str::from_utf8(&bytes).map_err(|_| "Release tag listing must be UTF-8.")?;
    let tags = release_tags(output)?;
    Ok(serde_json::json!({
        "tags": tags,
        "latest": tags.last(),
        "origin_verified": false,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseEvidence {
    listing: String,
    local_tag_object: String,
    advertised_origin_tag: String,
    target_commit: String,
    origin_main_ancestor_exit: i32,
}

/// Compare caller-supplied observations. This does not establish their provenance.
pub fn verify_evidence(input: impl Read) -> Result<serde_json::Value, &'static str> {
    let evidence: ReleaseEvidence = read_evidence(input)?;
    let candidate = release_candidate(&evidence)?;
    Ok(serde_json::json!({
        "tags": candidate.tags,
        "latest": candidate.latest,
        "target_commit": candidate.target,
        "supplied_evidence_matches": true,
        "origin_verified": false,
    }))
}

struct ReleaseCandidate<'a> {
    tags: Vec<&'a str>,
    latest: &'a str,
    target: &'a str,
}

fn release_candidate(evidence: &ReleaseEvidence) -> Result<ReleaseCandidate<'_>, &'static str> {
    if evidence.listing.len() > MAX_TAG_OUTPUT_BYTES {
        return Err("Release tag listing exceeds 65536 bytes.");
    }
    let tags = release_tags(&evidence.listing)?;
    let latest = *tags.last().ok_or(NO_RELEASE_TAG)?;
    let local = evidence.local_tag_object.trim();
    if !git_hash(local) {
        return Err("Local annotated tag object ID is invalid.");
    }
    let advertised = format!("{local}\trefs/tags/{latest}");
    if evidence.advertised_origin_tag.trim() != advertised {
        return Err("Origin tag output differs from the selected local tag.");
    }
    let target = evidence.target_commit.trim();
    if !git_hash(target) || target.len() != local.len() {
        return Err("Peeled target commit ID is invalid.");
    }
    match evidence.origin_main_ancestor_exit {
        0 => {}
        1 => return Err("Release target is not reachable from origin/main."),
        _ => return Err("Origin ancestry check did not provide a usable result."),
    }
    Ok(ReleaseCandidate { tags, latest, target })
}

pub(crate) fn read_evidence<T: DeserializeOwned>(input: impl Read) -> Result<T, &'static str> {
    let mut bytes = Vec::new();
    input.take((MAX_EVIDENCE_BYTES + 1) as u64).read_to_end(&mut bytes)
        .map_err(|_| "Release evidence is unavailable.")?;
    if bytes.len() > MAX_EVIDENCE_BYTES {
        return Err("Release evidence exceeds 262144 bytes.");
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| "Release evidence is not valid JSON with the required fields.")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutEvidence {
    prefix: String,
    inside_work_tree: String,
    branch: String,
    upstream: String,
    origin_urls: String,
    fetch_refspecs: String,
    external_driver_exit: i32,
    external_drivers: String,
    index_entries: String,
    worktree_status: String,
}

/// Apply the updater's checkout rules to supplied Git observations.
pub fn verify_checkout(input: impl Read) -> Result<serde_json::Value, &'static str> {
    let evidence: CheckoutEvidence = read_evidence(input)?;
    check_checkout(&evidence)?;
    Ok(serde_json::json!({
        "supplied_checkout_matches": true,
        "checkout_verified": false,
        "origin_verified": false,
    }))
}

fn check_checkout(evidence: &CheckoutEvidence) -> Result<(), &'static str> {
    if !evidence.prefix.trim().is_empty() {
        return Err("Run the helper from the root of a Git checkout.");
    }
    if evidence.inside_work_tree.trim() != "true" {
        return Err("A Git work tree is required.");
    }
    if evidence.branch.trim() != "main" {
        return Err("The checked out branch must be main.");
    }
    if evidence.upstream.trim() != "refs/remotes/origin/main"
        || !official_origin(evidence.origin_urls.trim())
    {
        return Err("main must track origin/main on the official HTTPS repository.");
    }
    if !standard_fetch_refspec(evidence.fetch_refspecs.trim()) {
        return Err("origin must use a standard fetch refspec for origin/main.");
    }
    let drivers_present = !evidence.external_drivers.trim().is_empty();
    match (evidence.external_driver_exit, drivers_present) {
        (0, false) | (1, false) => {}
        (0, true) => return Err("External Git filter or merge drivers are configured."),
        _ => return Err("Git driver configuration evidence is unavailable."),
    }
    if evidence.index_entries.trim().lines().any(|line| {
        line.starts_with("S ") || line.chars().next().is_some_and(char::is_lowercase)
    }) {
        return Err("The Git index contains entries that can be skipped.");
    }
    if !evidence.worktree_status.trim().is_empty() {
        return Err("The work tree has local changes.");
    }
    Ok(())
}

/// Read an exact, supported local checkout without running Git or contacting origin.
fn checkout_read_roots(path: &str) -> Result<crate::read_files::ReadRoots, &'static str> {
    crate::release_checks::check_launcher_path(path)?;
    crate::read_files::ReadRoots::from_args(["--read-root".to_owned(), path.to_owned()])
}

pub fn read_checkout(path: &str) -> Result<serde_json::Value, &'static str> {
    checkout_read_roots(path)?.update_checkout_snapshot(path)
}

/// Preview update candidates from the local checkout and local tracking ref.
pub fn preview_local(path: &str) -> Result<serde_json::Value, &'static str> {
    checkout_read_roots(path)?.update_local_preview(path)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewEvidence {
    checkout: CheckoutEvidence,
    release: ReleaseEvidence,
    head: String,
    target_ancestor_of_head_exit: Option<i32>,
    head_ancestor_of_target_exit: Option<i32>,
    incoming_tags: Option<String>,
}

fn ancestor(exit: Option<i32>) -> Result<bool, &'static str> {
    match exit {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err("Local ancestry check did not provide a usable result."),
    }
}

/// Plan an update from supplied Git results, without accessing Git or the checkout.
pub fn preview_update(input: impl Read) -> Result<serde_json::Value, &'static str> {
    let evidence: PreviewEvidence = read_evidence(input)?;
    check_checkout(&evidence.checkout)?;
    let candidate = release_candidate(&evidence.release)?;
    let head = evidence.head.trim();
    if !git_hash(head) || head.len() != candidate.target.len() {
        return Err("Local HEAD commit ID is invalid.");
    }
    let mut incoming = Vec::new();
    let disposition = if head == candidate.target || ancestor(evidence.target_ancestor_of_head_exit)? {
        "already_current"
    } else {
        if !ancestor(evidence.head_ancestor_of_target_exit)? {
            return Err("Local main cannot fast-forward to the selected release.");
        }
        let observed = evidence.incoming_tags.as_deref().ok_or("Incoming tag evidence is unavailable.")?;
        if observed.len() > MAX_TAG_OUTPUT_BYTES {
            return Err("Incoming tag listing exceeds 65536 bytes.");
        }
        let merged: std::collections::HashSet<_> = observed.trim().lines().collect();
        incoming.extend(candidate.tags.into_iter().filter(|tag| merged.contains(tag)));
        "fast_forward"
    };
    Ok(serde_json::json!({
        "disposition": disposition,
        "head": head,
        "target_commit": candidate.target,
        "latest": candidate.latest,
        "incoming_tags": incoming,
        "checkout_verified": false,
        "origin_verified": false,
        "idle_verified": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::{MAX_TAG_OUTPUT_BYTES, NO_RELEASE_TAG, inspect, preview_update, verify_checkout, verify_evidence};

    #[test]
    fn sorts_only_annotated_canonical_release_tags_numerically() {
        let report = inspect(&b"tag v0.10.0\r\ntag v0.9.9\r\n\
            commit v9.0.0\r\ntag v01.2.3\r\ntag v0.9.9\r\ntag v0.0.1-rc1\r\n\
            tag v18446744073709551616.0.0\r\ntag v1.1.1.1\r\n"[..]).unwrap();
        assert_eq!(report["tags"], serde_json::json!(["v0.9.9", "v0.10.0", "v18446744073709551616.0.0"]));
        assert_eq!(report["latest"], "v18446744073709551616.0.0");
        assert_eq!(report["origin_verified"], false);
    }

    #[test]
    fn holds_on_empty_invalid_or_oversized_input() {
        assert_eq!(inspect(&b"commit v1.2.3\ntag v1.2.3 "[..]).unwrap_err(), NO_RELEASE_TAG);
        assert_eq!(inspect(&[0xff][..]).unwrap_err(), "Release tag listing must be UTF-8.");
        assert_eq!(
            inspect(&vec![b'x'; MAX_TAG_OUTPUT_BYTES + 1][..]).unwrap_err(),
            "Release tag listing exceeds 65536 bytes.",
        );
    }

    #[test]
    fn checks_advertisement_identity_and_ancestry_without_claiming_origin_verification() {
        let local = "a".repeat(40);
        let target = "b".repeat(40);
        let mut evidence = serde_json::json!({
            "listing": "tag v1.2.3\ntag v1.10.0\n",
            "local_tag_object": local,
            "advertised_origin_tag": format!("{local}\trefs/tags/v1.10.0\n"),
            "target_commit": target,
            "origin_main_ancestor_exit": 0,
        });
        let read = |input: &serde_json::Value| verify_evidence(input.to_string().as_bytes());
        let report = read(&evidence).unwrap();
        assert_eq!(report["latest"], "v1.10.0");
        assert_eq!(report["target_commit"], target);
        assert_eq!(report["supplied_evidence_matches"], true);
        assert_eq!(report["origin_verified"], false);

        evidence["origin_main_ancestor_exit"] = 128.into();
        assert_eq!(
            read(&evidence).unwrap_err(),
            "Origin ancestry check did not provide a usable result.",
        );
        evidence["origin_main_ancestor_exit"] = 1.into();
        assert_eq!(
            read(&evidence).unwrap_err(),
            "Release target is not reachable from origin/main.",
        );
        evidence["advertised_origin_tag"] = format!("{local}\trefs/tags/v1.2.3").into();
        assert_eq!(
            read(&evidence).unwrap_err(),
            "Origin tag output differs from the selected local tag.",
        );
    }

    #[test]
    fn checks_checkout_evidence_and_keeps_private_paths_out_of_errors() {
        let mut data = serde_json::json!({
            "prefix": "",
            "inside_work_tree": "true",
            "branch": "main",
            "upstream": "refs/remotes/origin/main",
            "origin_urls": super::OFFICIAL_CLONE_URL,
            "fetch_refspecs": "+refs/heads/*:refs/remotes/origin/*",
            "external_driver_exit": 1,
            "external_drivers": "",
            "index_entries": "H path",
            "worktree_status": "",
        });
        let verify = |value: &serde_json::Value| verify_checkout(value.to_string().as_bytes());
        let report = verify(&data).unwrap();
        assert_eq!(report["supplied_checkout_matches"], true);
        assert_eq!(report["checkout_verified"], false);
        assert_eq!(report["origin_verified"], false);

        data["worktree_status"] = "?? private-test-path".into();
        assert_eq!(verify(&data).unwrap_err(), "The work tree has local changes.");
        data["index_entries"] = "h private-test-path".into();
        assert_eq!(verify(&data).unwrap_err(), "The Git index contains entries that can be skipped.");
        data["external_driver_exit"] = 128.into();
        assert_eq!(verify(&data).unwrap_err(), "Git driver configuration evidence is unavailable.");
    }

    #[test]
    fn previews_fast_forward_only_after_checkout_release_and_ancestry_checks() {
        let tag = "a".repeat(40);
        let target = "b".repeat(40);
        let mut data = serde_json::json!({
            "checkout": {
                "prefix": "", "inside_work_tree": "true", "branch": "main",
                "upstream": "refs/remotes/origin/main", "origin_urls": super::OFFICIAL_CLONE_URL,
                "fetch_refspecs": "+refs/heads/*:refs/remotes/origin/*", "external_driver_exit": 1,
                "external_drivers": "", "index_entries": "", "worktree_status": "",
            },
            "release": {
                "listing": "tag v1.10.0\ntag v1.2.3", "local_tag_object": tag,
                "advertised_origin_tag": format!("{tag}\trefs/tags/v1.10.0"),
                "target_commit": target, "origin_main_ancestor_exit": 0,
            },
            "head": "c".repeat(40),
            "target_ancestor_of_head_exit": 1,
            "head_ancestor_of_target_exit": 0,
            "incoming_tags": "v1.10.0\r\nv5.0.0\r\nv1.2.3\r\n",
        });
        let run = |value: &serde_json::Value| preview_update(value.to_string().as_bytes());
        let preview = run(&data).unwrap();
        assert_eq!(preview["disposition"], "fast_forward");
        assert_eq!(preview["incoming_tags"], serde_json::json!(["v1.2.3", "v1.10.0"]));
        assert_eq!(preview["origin_verified"], false);
        assert_eq!(preview["idle_verified"], false);

        data["head_ancestor_of_target_exit"] = 1.into();
        assert_eq!(run(&data).unwrap_err(), "Local main cannot fast-forward to the selected release.");
        data["target_ancestor_of_head_exit"] = serde_json::Value::Null;
        assert_eq!(run(&data).unwrap_err(), "Local ancestry check did not provide a usable result.");
        data["head"] = target.into();
        assert_eq!(run(&data).unwrap()["disposition"], "already_current");
        data["checkout"]["branch"] = "dev".into();
        assert_eq!(run(&data).unwrap_err(), "The checked out branch must be main.");
    }
}
