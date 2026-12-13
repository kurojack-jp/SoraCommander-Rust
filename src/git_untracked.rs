//! Bounded untracked discovery with repository-local Git ignore rules.
use super::{NOT_REPO, child_with_attributes, read, with_checked_index};
use super::super::{
    BoundaryResult, EntryKind, RACE, ReadRoots, UNSAFE_ATTRIBUTES,
    denied_name, final_name, identity, info_stamp, metadata, plain_component,
};
use super::super::directory_entries::{NativeEntry, verify_child, visit_native};
use std::{collections::BTreeSet, fs::File};
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
};

const LIMIT: &str = "GIT_UNTRACKED_LIMIT";
const RULE_ERROR: &str = "UNSUPPORTED_GIT_IGNORE_RULE";
pub(super) const RULE_FILE_BYTES: usize = 32 * 1024;
const MAX_IGNORES_BYTES: usize = 128 * 1024;
const MAX_ENTRIES: usize = 8_000;
const MAX_DEPTH: usize = 32;
const MAX_RULES: usize = 1_024;
const MAX_MATCH_WORK: usize = 1_000_000;
const MAX_RESULT_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct UntrackedObservation {
    pub paths: Vec<String>,
    pub policy_omissions: bool,
}

struct Rule {
    base: usize,
    parts: Vec<String>,
    anchored: bool,
    directory_only: bool,
    include: bool,
}

fn parse_rules(data: &[u8], base: usize) -> BoundaryResult<Vec<Rule>> {
    let source = std::str::from_utf8(data).map_err(|_| RULE_ERROR)?;
    if source.starts_with('\u{feff}') {
        return Err(RULE_ERROR);
    }
    let mut rules = Vec::new();
    for line in source.lines() {
        let line = line.trim_end_matches(' ');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let include = line.starts_with('!');
        let pattern = line.strip_prefix('!').unwrap_or(line);
        let directory_only = pattern.ends_with('/');
        let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        let anchored = pattern.contains('/');
        let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
        let parts: Vec<_> = pattern.split('/').collect();
        if parts.len() > MAX_DEPTH + 1 || pattern.len() > 1024
            || pattern.chars().any(|c| c.is_control() || matches!(c, '\\' | '?' | '[' | ']'))
            || parts.iter().any(|part| {
                part.is_empty() || matches!(*part, "." | "..")
                    || part.bytes().filter(|&byte| byte == b'*').count() > 1
            })
        {
            return Err(RULE_ERROR);
        }
        rules.push(Rule {
            base, parts: parts.into_iter().map(str::to_owned).collect(), anchored, directory_only, include,
        });
    }
    Ok(rules)
}

fn component_matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((before, after)) => name.len() >= before.len() + after.len()
            && name.starts_with(before) && name.ends_with(after),
    }
}

impl Rule {
    fn matches(&self, path: &[String], directory: bool, work: &mut usize) -> BoundaryResult<bool> {
        let relative = &path[self.base..];
        let comparisons = if self.anchored { self.parts.len() } else { 1 };
        *work = work.checked_sub(comparisons).ok_or(LIMIT)?;
        if self.directory_only && !directory {
            return Ok(false);
        }
        if self.anchored {
            Ok(relative.len() == self.parts.len() && relative.iter().zip(&self.parts)
                .all(|(name, pattern)| component_matches(pattern, name)))
        } else {
            Ok(component_matches(&self.parts[0], &relative[relative.len() - 1]))
        }
    }
}

fn control_child(parent: &File, name: &str, kind: EntryKind) -> BoundaryResult<Option<File>> {
    child_with_attributes(parent, name, kind, OBJ_CASE_INSENSITIVE)
}

fn recheck_control_child(
    parent: &File, name: &str, kind: EntryKind, before: Option<&File>,
) -> BoundaryResult<()> {
    let current = control_child(parent, name, kind)?;
    let expected = before.map(identity).transpose()?;
    if current.as_ref().map(identity).transpose()? != expected {
        return Err(RACE);
    }
    Ok(())
}

struct Scan<'a> {
    tracked: BTreeSet<&'a str>,
    folded: BTreeSet<String>,
    expected_git: Option<[u8; 16]>,
    seen_git: bool,
    rules: Vec<Rule>,
    path: Vec<String>,
    entries_left: usize,
    ignore_bytes_left: usize,
    rules_left: usize,
    work_left: usize,
    result_bytes_left: usize,
    result: UntrackedObservation,
}

impl Scan<'_> {
    fn load_rules(&mut self, folder: &File, name: &str) -> BoundaryResult<Option<File>> {
        let Some(file) = control_child(folder, name, EntryKind::File)? else { return Ok(None) };
        let data = read(&file, RULE_FILE_BYTES.min(self.ignore_bytes_left))?;
        self.ignore_bytes_left -= data.len();
        let rules = parse_rules(&data, self.path.len())?;
        self.rules_left = self.rules_left.checked_sub(rules.len()).ok_or(LIMIT)?;
        self.rules.extend(rules);
        Ok(Some(file))
    }

    fn ignored(&mut self, directory: bool) -> BoundaryResult<bool> {
        for rule in self.rules.iter().rev() {
            if rule.matches(&self.path, directory, &mut self.work_left)? {
                return Ok(!rule.include);
            }
        }
        Ok(false)
    }

    fn visit(&mut self, folder: &File, base: &str, record: NativeEntry) -> BoundaryResult<()> {
        self.entries_left = self.entries_left.checked_sub(1).ok_or(LIMIT)?;
        let Some(name) = record.name else {
            self.result.policy_omissions = true;
            return Ok(());
        };
        if name.eq_ignore_ascii_case(".git") && self.path.is_empty() {
            if let Some(expected) = self.expected_git {
                if self.seen_git || name != ".git" || record.id != expected
                    || record.attributes & FILE_ATTRIBUTE_DIRECTORY == 0
                    || record.attributes & (UNSAFE_ATTRIBUTES | FILE_ATTRIBUTE_SYSTEM) != 0
                {
                    return Err(NOT_REPO);
                }
                self.seen_git = true;
            }
            return Ok(());
        }
        if name.eq_ignore_ascii_case(".gitignore") && name != ".gitignore" {
            return Err(RULE_ERROR);
        }
        self.path.push(name);
        let result = self.visit_current(folder, base, record.attributes, record.id);
        self.path.pop();
        result
    }

    fn visit_current(
        &mut self, folder: &File, base: &str, attributes: u32, id: [u8; 16],
    ) -> BoundaryResult<()> {
        let relative = self.path.join("/");
        if relative.len() > 4096 {
            return Err(LIMIT);
        }
        let name = self.path.last().expect("entry path");
        let directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let tracked = self.tracked.contains(relative.as_str());
        if !tracked && self.folded.contains(&crate::python_casefold::fold(&relative)) {
            return Err("UNSUPPORTED_GIT_WORKTREE_PATH");
        }
        if !plain_component(name) || denied_name(name)
            || attributes & (UNSAFE_ATTRIBUTES | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
        {
            if !tracked || directory {
                self.result.policy_omissions = true;
            }
            return Ok(());
        }
        if !directory && tracked {
            return Ok(());
        }
        if directory && tracked {
            return Err("UNSUPPORTED_GIT_WORKTREE_PATH");
        }
        if self.ignored(directory)? {
            return Ok(());
        }
        let name = self.path.last().expect("entry path");
        let (child_dir, _) = verify_child(folder, base, name, directory, id)?;
        if directory {
            self.walk(&child_dir, &format!("{base}\\{name}"))
        } else {
            self.result_bytes_left = self.result_bytes_left.checked_sub(relative.len()).ok_or(LIMIT)?;
            self.result.paths.push(relative);
            Ok(())
        }
    }

    fn walk(&mut self, folder: &File, base: &str) -> BoundaryResult<()> {
        if self.path.len() > MAX_DEPTH {
            return Err(LIMIT);
        }
        let stamp = info_stamp(&metadata(folder, EntryKind::Directory, false)?);
        let nested = !self.path.is_empty();
        if nested && control_child(folder, ".git", EntryKind::Either)?.is_some() {
            self.result.policy_omissions = true;
            return Ok(());
        }
        let restore = self.rules.len();
        let rules_handle = self.load_rules(folder, ".gitignore")?;
        visit_native(folder, |record| self.visit(folder, base, record))?;
        self.rules.truncate(restore);
        recheck_control_child(folder, ".gitignore", EntryKind::File, rules_handle.as_ref())?;
        if nested {
            recheck_control_child(folder, ".git", EntryKind::Either, None)?;
        }
        if info_stamp(&metadata(folder, EntryKind::Directory, false)?) != stamp
            || final_name(folder)? != base
        {
            return Err(RACE);
        }
        Ok(())
    }
}

pub(super) fn observe_untracked(
    root: &File, base: &str, git: &File, entries: &[crate::git_index::IndexEntry<'_>],
) -> BoundaryResult<UntrackedObservation> {
    observe(root, base, git, entries, None)
}

pub(super) fn observe_dev_untracked(
    root: &File, base: &str, git: &File, entries: &[crate::git_index::IndexEntry<'_>],
) -> BoundaryResult<UntrackedObservation> {
    let id = identity(git)?;
    if id.0 != identity(root)?.0 {
        return Err(NOT_REPO);
    }
    observe(root, base, git, entries, Some(id.1))
}

fn observe(
    root: &File, base: &str, git: &File, entries: &[crate::git_index::IndexEntry<'_>],
    expected_git: Option<[u8; 16]>,
) -> BoundaryResult<UntrackedObservation> {
    let tracked: BTreeSet<_> = entries.iter().map(|entry| {
        std::str::from_utf8(entry.path).map_err(|_| "UNSUPPORTED_GIT_WORKTREE_PATH")
    }).collect::<Result<_, _>>()?;
    let folded: BTreeSet<_> = tracked.iter().map(|path| crate::python_casefold::fold(path)).collect();
    if folded.len() != tracked.len() {
        return Err("UNSUPPORTED_GIT_WORKTREE_PATH");
    }
    let mut scan = Scan {
        tracked, folded, expected_git, seen_git: false, rules: Vec::new(), path: Vec::new(),
        entries_left: MAX_ENTRIES, ignore_bytes_left: MAX_IGNORES_BYTES, rules_left: MAX_RULES,
        work_left: MAX_MATCH_WORK, result_bytes_left: MAX_RESULT_BYTES,
        result: UntrackedObservation { paths: Vec::new(), policy_omissions: false },
    };
    let info = control_child(git, "info", EntryKind::Directory)?;
    let exclude = match &info {
        Some(folder) => scan.load_rules(folder, "exclude")?,
        None => None,
    };
    scan.walk(root, base)?;
    if expected_git.is_some() && !scan.seen_git {
        return Err(RACE);
    }
    recheck_control_child(git, "info", EntryKind::Directory, info.as_ref())?;
    if let Some(folder) = &info {
        recheck_control_child(folder, "exclude", EntryKind::File, exclude.as_ref())?;
    }
    scan.result.paths.sort_unstable();
    Ok(scan.result)
}

impl ReadRoots {
    /// Discover allowed ordinary untracked files with case-sensitive local rules.
    /// Omitted paths are not disclosed. This is a bounded observation, and does
    /// not consult global Git configuration or claim full git status parity.
    pub fn git_untracked(&self, path: &str) -> BoundaryResult<UntrackedObservation> {
        let (walk, root) = self.open_target(path, EntryKind::Directory)?;
        let git = control_child(&root, ".git", EntryKind::Directory)?.ok_or(NOT_REPO)?;
        with_checked_index(&git, |entries| observe_untracked(&root, &walk.name, &git, entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_index::tests::git_index;
    use std::{env, fs, os::windows::fs::MetadataExt, path::Path, process::Command, time::SystemTime};

    fn names(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn parses_and_matches_supported_rule_forms() {
        let rules = parse_rules(b"# test\r\n*.log  \r\n!keep.log\n/parent/item.txt\ncache/\n", 1).unwrap();
        let mut work = MAX_MATCH_WORK;
        assert!(rules[0].matches(&names(&["root", "nested", "a.log"]), false, &mut work).unwrap());
        assert!(rules[1].include);
        assert!(rules[1].matches(&names(&["root", "keep.log"]), false, &mut work).unwrap());
        assert!(rules[2].matches(&names(&["root", "parent", "item.txt"]), false, &mut work).unwrap());
        assert!(!rules[2].matches(&names(&["root", "nested", "parent", "item.txt"]), false, &mut work).unwrap());
        assert!(!rules[3].matches(&names(&["root", "cache"]), false, &mut work).unwrap());
        assert!(rules[3].matches(&names(&["root", "cache"]), true, &mut work).unwrap());
        assert!(!component_matches("a*a", "a"));
    }

    #[test]
    fn refuses_unsupported_rule_syntax_and_exhausted_match_budget() {
        for rule in [b"**/name".as_slice(), b"file?.txt", b"[ab].txt", b"\\#name",
                     b"one**", b"a//b", b"!/", b"\xef\xbb\xbf*.log", b"\xff"] {
            assert!(matches!(parse_rules(rule, 0), Err(RULE_ERROR)));
        }
        let mut work = 0;
        let rules = parse_rules(b"x", 0).unwrap();
        assert_eq!(rules[0].matches(&names(&["x"]), false, &mut work), Err(LIMIT));
    }

    fn git_names(root: &Path) -> std::process::Output {
        let mut git = Command::new("git");
        git.current_dir(root);
        for (key, _) in env::vars_os() {
            if key.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
                git.env_remove(key);
            }
        }
        git.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args(["-c", "core.excludesFile=NUL", "-c", "core.ignoreCase=false",
                   "ls-files", "--others", "--exclude-standard", "-z"]);
        // std spawns inherit every inheritable handle; keep out of the runner's window.
        let _inheritance = crate::broker_runner::spawn_inheritance_guard_for_test();
        git.output().unwrap()
    }

    #[test]
    fn anchored_untracked_scan_matches_git_and_withholds_protected_names() {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let info = fs::symlink_metadata(&target).unwrap();
        assert!(info.is_dir());
        assert_eq!(info.file_attributes() & super::super::super::FILE_ATTRIBUTE_REPARSE_POINT, 0);
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let root = target.join(format!("scn-untracked-{}-{nanos}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dirs = [".git", ".git/info", ".git/objects", ".git/refs", "d", "pruned"];
        for dir in dirs {
            fs::create_dir(root.join(dir)).unwrap();
        }

        let index = git_index();
        let ignore = b".gitignore\r\n*.log\r\n!keep.log\r\n!restored.txt\r\n/pruned/\r\n!pruned/revive.log\r\n/root-only.tmp\r\nunused.txt  \r\n";
        let inputs: &[(&str, &[u8])] = &[
            (".git/HEAD", b"ref: refs/heads/main\n"),
            (".git/config", b"[core]\nrepositoryformatversion=0\nbare=false\n"),
            (".git/index", &index),
            (".git/info/exclude", b"local-excluded.txt\nrestored.txt\n"),
            (".gitignore", ignore),
            ("d/.gitignore", b"!retained.log\n/local.tmp\n"),
            ("A", b""), ("ab", b""), ("d/z", b""), ("keep.log", b""),
            ("restored.txt", b""), ("ignored.log", b""), ("root-only.tmp", b""),
            ("local-excluded.txt", b""), ("unused.txt", b""), ("d/local.tmp", b""),
            ("d/retained.log", b""), ("d/other.log", b""), ("d/root-only.tmp", b""),
            ("d/added space.txt", b""), ("pruned/revive.log", b""),
            ("pruned/.gitignore", b"**/unsupported.txt\n"),
        ];
        for (path, bytes) in inputs {
            fs::write(root.join(path), bytes).unwrap();
        }
        let absolute = root.to_str().unwrap();
        let roots = ReadRoots::from_args(["--read-root".to_owned(), absolute.to_owned()]).unwrap();
        let observed = roots.git_untracked(absolute);
        let expected_from_git = git_names(&root);

        let protected = root.join("prod.env");
        fs::write(&protected, b"synthetic").unwrap();
        let with_protected = roots.git_untracked(absolute);
        let protected_from_git = git_names(&root);
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::create_dir(nested.join(".git")).unwrap();
        fs::write(nested.join("private.txt"), b"synthetic").unwrap();
        let with_nested = roots.git_untracked(absolute);
        fs::remove_file(nested.join("private.txt")).unwrap();
        fs::remove_dir(nested.join(".git")).unwrap();
        fs::remove_dir(&nested).unwrap();
        fs::write(root.join(".gitignore"), b"**/unsupported.txt\n").unwrap();
        let unsupported = roots.git_untracked(absolute);

        fs::remove_file(protected).unwrap();
        for (path, _) in inputs {
            fs::remove_file(root.join(path)).unwrap();
        }
        for dir in dirs.into_iter().rev() {
            fs::remove_dir(root.join(dir)).unwrap();
        }
        fs::remove_dir(root).unwrap();

        let expected = names(&["d/added space.txt", "d/retained.log", "d/root-only.tmp",
                               "keep.log", "restored.txt"]);
        let observed = observed.unwrap();
        assert_eq!(observed.paths, expected);
        assert!(expected_from_git.status.success());
        let raw_names = |data: &[u8]| data.split(|&b| b == 0).filter(|name| !name.is_empty())
            .map(|name| std::str::from_utf8(name).unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(raw_names(&expected_from_git.stdout), expected);

        let with_protected = with_protected.unwrap();
        assert_eq!(with_protected.paths, expected);
        assert!(with_protected.policy_omissions);
        assert_eq!(with_nested.unwrap(), with_protected);
        assert!(protected_from_git.status.success());
        assert!(raw_names(&protected_from_git.stdout).contains(&"prod.env".to_owned()));
        assert_eq!(unsupported, Err(RULE_ERROR));
    }
}
