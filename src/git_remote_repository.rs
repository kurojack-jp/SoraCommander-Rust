//! Resolve a local remote-check request through the shared Windows read boundary.
use super::{BAD_REF, NOT_REPO, branch_name, child, loose, packed, read};
use super::super::{BoundaryResult, EntryKind, RACE, ReadRoots, UNSAFE, identity};
use crate::git_remote_check::GitRemoteCheck;
use serde_json::Value;
use std::{collections::BTreeSet, fs::File};

const CONFIG_LIMIT: usize = 16 * 1024;
const CONFIG_INVALID: &str = "REMOTE_CONFIG_INVALID";

#[derive(Clone, Copy)]
enum Section<'a> {
    Core,
    Branch(&'a str),
    Remote(&'a str),
}

fn section(line: &str) -> BoundaryResult<Section<'_>> {
    let name = line.strip_prefix('[').and_then(|line| line.strip_suffix(']'))
        .ok_or(CONFIG_INVALID)?;
    if name.eq_ignore_ascii_case("core") {
        return Ok(Section::Core);
    }
    let (kind, name) = name.split_once(" \"").ok_or(CONFIG_INVALID)?;
    let name = name.strip_suffix('"').ok_or(CONFIG_INVALID)?;
    if name.is_empty() || name.len() > 512 || !name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || b"._/-".contains(&byte)
    }) {
        return Err(CONFIG_INVALID);
    }
    match kind.to_ascii_lowercase().as_str() {
        "branch" => Ok(Section::Branch(name)),
        "remote" => Ok(Section::Remote(name)),
        _ => Err(CONFIG_INVALID),
    }
}

fn core_option(key: &str, value: &str) -> bool {
    match (key, value.to_ascii_lowercase().as_str()) {
        ("repositoryformatversion", "0") | ("bare", "false") => true,
        ("filemode" | "ignorecase" | "symlinks" | "logallrefupdates", "true" | "false") => true,
        ("autocrlf", "true" | "false" | "input") => true,
        _ => false,
    }
}

fn config_rows(data: &[u8]) -> BoundaryResult<Vec<u8>> {
    let text = std::str::from_utf8(data).map_err(|_| CONFIG_INVALID)?;
    let mut rows = Vec::new();
    let mut keys = BTreeSet::new();
    let mut current = None;
    for line in text.lines().map(str::trim_ascii) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            current = Some(section(line)?);
            continue;
        }
        let (key, value) = line.split_once('=').ok_or(CONFIG_INVALID)?;
        let key = key.trim_ascii().to_ascii_lowercase();
        let value = value.trim_ascii();
        if value.is_empty() || value.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '"' | '\\' | '#' | ';')
        }) {
            return Err(CONFIG_INVALID);
        }
        let (name, include) = match current.ok_or(CONFIG_INVALID)? {
            Section::Core if core_option(&key, value) => (format!("core.{key}"), false),
            Section::Branch(name) if matches!(key.as_str(), "remote" | "merge") =>
                (format!("branch.{name}.{key}"), key == "remote"),
            Section::Remote(name) if matches!(key.as_str(), "url" | "fetch") =>
                (format!("remote.{name}.{key}"), key == "url"),
            _ => return Err(CONFIG_INVALID),
        };
        if !keys.insert(name.clone()) {
            return Err(CONFIG_INVALID);
        }
        if include {
            rows.extend_from_slice(name.as_bytes());
            rows.push(b'\n');
            rows.extend_from_slice(value.as_bytes());
            rows.push(0);
        }
    }
    if !keys.contains("core.repositoryformatversion") {
        return Err(CONFIG_INVALID);
    }
    Ok(rows)
}

fn local_ref(git: &File, reference: &str) -> BoundaryResult<Option<String>> {
    if child(git, "packed-refs.lock", EntryKind::Either)?.is_some() {
        return Err(RACE);
    }
    let relative = reference.strip_prefix("refs/").ok_or(BAD_REF)?;
    let (namespace, name) = relative.split_once('/').ok_or(BAD_REF)?;
    if !matches!(namespace, "heads" | "tags" | "remotes") {
        return Err(BAD_REF);
    }
    // Reuse the exact ref-component checks for all three supported stores.
    branch_name(&format!("refs/heads/{relative}"))?;
    let refs = child(git, "refs", EntryKind::Directory)?.ok_or(NOT_REPO)?;
    if let Some(folder) = child(&refs, namespace, EntryKind::Directory)? {
        if let Some(value) = loose(&folder, name)? {
            return Ok(Some(value));
        }
    }
    packed(git, reference)
}

impl ReadRoots {
    /// The live route projects the shared read boundary's prose errors as
    /// fixed codes. The preflight route keeps its existing error projection.
    pub fn git_remote_check_live_with(
        &self, path: &str, reference: &str,
        remote: impl FnOnce(&str, &str) -> BoundaryResult<Vec<u8>>,
    ) -> BoundaryResult<Value> {
        self.git_remote_check_with(path, reference, remote).map_err(|error| match error {
            RACE => "RACE",
            UNSAFE => NOT_REPO,
            code => code,
        })
    }

    /// Check one configured repository and correlate exactly one supplied reply.
    /// The transport is independent of the repository parser and authorization.
    pub fn git_remote_check_with(
        &self, path: &str, reference: &str,
        remote: impl FnOnce(&str, &str) -> BoundaryResult<Vec<u8>>,
    ) -> BoundaryResult<Value> {
        let (_walk, root) = self.open_target(path, EntryKind::Directory)
            .map_err(|_| "PATH_NOT_ALLOWED")?;
        let git = child(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        let config = child(&git, "config", EntryKind::File)?.ok_or(CONFIG_INVALID)?;
        let original = read(&config, CONFIG_LIMIT)?;
        let head = self.git_head(path)?;
        let branch = head["branch"].as_str().ok_or("NO_UPSTREAM")?;
        let rows = config_rows(&original)?;
        let plan = GitRemoteCheck::prepare(branch, reference, &rows)?;
        let local = local_ref(&git, plan.reference())?.ok_or("LOCAL_REF_INVALID")?;
        let reply = remote(plan.upstream(), plan.reference())?;
        let current = child(&git, "config", EntryKind::File)?.ok_or(RACE)?;
        if identity(&current)? != identity(&config)? || read(&current, CONFIG_LIMIT)? != original
            || self.git_head(path)? != head
            || local_ref(&git, plan.reference())?.as_deref() != Some(local.as_str())
        {
            return Err(RACE);
        }
        plan.compare(local.as_bytes(), &reply)
    }
}

#[cfg(test)]
mod tests {
    use super::{CONFIG_INVALID, GitRemoteCheck, config_rows};

    const CONFIG: &str = concat!(
        "[core]\nrepositoryformatversion = 0\nbare = false\nignorecase = true\n",
        "[remote \"test-origin\"]\nurl = https://example.invalid:8443/work.git\n",
        "fetch = +refs/heads/*:refs/remotes/test-origin/*\n",
        "[branch \"topic/x\"]\nremote = test-origin\nmerge = refs/heads/topic/x\n",
    );

    #[test]
    fn plain_config_resolves_the_current_branch_without_includes_or_duplicate_urls() {
        let rows = config_rows(CONFIG.as_bytes()).unwrap();
        let plan = GitRemoteCheck::prepare("topic/x", "refs/tags/v1.2.3", &rows).unwrap();
        assert_eq!(plan.upstream(), "https://example.invalid:8443/work.git");
        assert_eq!(plan.reference(), "refs/tags/v1.2.3");
        for suffix in [
            "\n[include]\npath = external\n",
            "\n[url \"https://example.invalid/\"]\ninsteadOf = https://example.invalid:8443/\n",
            "\n[remote \"test-origin\"]\nurl = https://example.invalid/alternate.git\n",
        ] {
            assert_eq!(config_rows(format!("{CONFIG}{suffix}").as_bytes()), Err(CONFIG_INVALID));
        }
        assert_eq!(
            config_rows(CONFIG.replace("bare = false", "bare = true").as_bytes()),
            Err(CONFIG_INVALID),
        );
    }

    #[test]
    #[ignore = "requires native Windows access to the synthetic target fixture"]
    fn guarded_checkout_correlates_one_reply_and_detects_changed_ref() {
        use crate::read_files::{RACE, ReadRoots};
        use std::{fs, path::Path, time::{SystemTime, UNIX_EPOCH}};

        let id = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let fixture = scratch.join(format!("git-remote-test-{}-{id}", std::process::id()));
        fs::create_dir(&fixture).unwrap();
        let git = fixture.join(".git");
        let branch = git.join("refs/heads/topic");
        fs::create_dir_all(&branch).unwrap();
        fs::create_dir(git.join("objects")).unwrap();

        let main_sha = "a".repeat(40);
        let tag_sha = "b".repeat(40);
        let requested = "refs/tags/v1.2.3";
        let pack = git.join("packed-refs");
        fs::write(git.join("HEAD"), b"ref: refs/heads/topic/x\n").unwrap();
        fs::write(git.join("config"), CONFIG).unwrap();
        fs::write(branch.join("x"), format!("{main_sha}\n")).unwrap();
        fs::write(&pack, format!("{tag_sha} {requested}\n")).unwrap();
        let path = fixture.to_str().unwrap();
        let roots = ReadRoots::from_args(["--read-root".to_owned(), path.to_owned()]).unwrap();
        let reply = roots.git_remote_check_with(path, requested, |upstream, reference| {
            assert_eq!(upstream, "https://example.invalid:8443/work.git");
            assert_eq!(reference, requested);
            Ok(format!("{tag_sha}\t{reference}\n").into_bytes())
        }).unwrap();
        assert_eq!(reply, serde_json::json!({"local_sha":tag_sha,"remote_sha":tag_sha,"matches":true}));
        let result = roots.git_remote_check_with(path, requested, |_, reference| {
            fs::write(&pack, format!("{main_sha} {requested}\n")).unwrap();
            Ok(format!("{tag_sha}\t{reference}\n").into_bytes())
        });
        assert_eq!(result, Err(RACE));
        assert_eq!(
            roots.git_remote_check_with(path, "missing", |_, _| panic!("missing ref reached transport")),
            Err("LOCAL_REF_INVALID"),
        );

        for file in [&pack, &git.join("HEAD"), &git.join("config"), &branch.join("x")] {
            fs::remove_file(file).unwrap();
        }
        for dir in [&branch, &git.join("refs/heads"), &git.join("refs"), &git.join("objects"), &git, &fixture] {
            fs::remove_dir(dir).unwrap();
        }
    }
}
