//! Read-only Git cleanliness observation for supported DEV checkouts.
use super::{NOT_REPO, read, with_checked_index};
use super::git_log::{history_objects, loose_commit};
use super::git_snapshot::{CONFIG_MAX, control, reject_attributes, sha1_id, verify_config};
use super::git_untracked::observe_dev_untracked;
use super::git_worktree::{TrackedState, observe_dev_tracked};
use super::super::{BoundaryResult, EntryKind, RACE, ReadRoots, hex_digest, identity};
use crate::git_staged::{StagedError, compare_head_entries};
use crate::release_checks::with_rust_gates;
use serde_json::{Value, json};
use std::fs::File;

const UNSUPPORTED: &str = "UNSUPPORTED_DEV_CHECKOUT";

fn reject_index_lock(git: &File) -> BoundaryResult<()> {
    if control(git, "index.lock", EntryKind::Either)?.is_some() {
        return Err(RACE);
    }
    Ok(())
}

impl ReadRoots {
    pub fn git_dev_checkout(&self, path: &str) -> BoundaryResult<Value> {
        self.git_dev_checkout_with_sources(path, &[])
    }

    pub(in crate::read_files) fn git_dev_checkout_with_sources(
        &self, path: &str, required_sources: &[&str],
    ) -> BoundaryResult<Value> {
        let (walk, root) = self.open_target(path, EntryKind::Directory)?;
        let git = control(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let config = control(&git, "config", EntryKind::File)?.ok_or(UNSUPPORTED)?;
        let config_bytes = read(&config, CONFIG_MAX)?;
        verify_config(&config_bytes)?;
        reject_attributes(&root, &git)?;
        reject_index_lock(&git)?;
        let objects = history_objects(&git)?;
        let head = self.git_head(path)?;
        let head_text = head["head"].as_str().ok_or(UNSUPPORTED)?;
        let head_id = sha1_id(head_text)?;

        let (staged, modified_or_missing, untracked, sources_tracked) = with_checked_index(&git, |entries| {
            let sources_tracked = required_sources.iter().all(|name| {
                entries.iter().any(|entry| entry.path == name.as_bytes())
            });
            let mut compressed = 8 * 1024 * 1024;
            let staged = compare_head_entries(head_id, entries, |id, cap| {
                let mut expanded = cap;
                loose_commit(&objects, &hex_digest(id), &mut compressed, &mut expanded)
                    .map_err(|_| StagedError::InvalidObject)
            }).map_err(|_| UNSUPPORTED)?.len();

            let observe = || {
                let tracked = observe_dev_tracked(&walk, &root, entries)?;
                let untracked = observe_dev_untracked(&root, &walk.name, &git, entries)?;
                if untracked.policy_omissions {
                    return Err(UNSUPPORTED);
                }
                Ok((tracked, untracked))
            };
            let first = observe()?;
            let modified_or_missing = first.0.iter().filter(|entry| entry.state != TrackedState::Unchanged).count();
            let untracked = first.1.paths.len();
            if staged == 0 && modified_or_missing == 0 && untracked == 0 && observe()? != first {
                return Err(RACE);
            }
            Ok((staged, modified_or_missing, untracked, sources_tracked))
        })?;

        let current_config = control(&git, "config", EntryKind::File)?.ok_or(RACE)?;
        if identity(&current_config)? != identity(&config)? || read(&current_config, CONFIG_MAX)? != config_bytes
            || self.git_head(path)? != head || identity(&history_objects(&git)?)? != identity(&objects)?
        {
            return Err(RACE);
        }
        reject_attributes(&root, &git)?;
        reject_index_lock(&git)?;

        let clean = staged == 0 && modified_or_missing == 0 && untracked == 0;
        let mut report = with_rust_gates(json!({
            "status": if clean { "DEV_CHECKOUT_CLEAN" } else { "DEV_CHECKOUT_DIRTY" },
            "clean": clean,
            "head": head_text,
            "staged": staged,
            "modified_or_missing": modified_or_missing,
            "untracked": untracked,
            "release_authorized": false,
            "product_ready": false,
            "remote_ready": false,
        }));
        if !required_sources.is_empty() {
            report["required_sources_tracked"] = json!(sources_tracked);
        }
        Ok(report)
    }
}
