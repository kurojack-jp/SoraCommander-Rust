//! Opt-in read-only local Git. No subprocess is created until admission succeeds.
use super::{ReadRoots, EntryKind, child, read, identity, NOT_REPO, PACKED_REFS_CAP};
use super::super::{
    BoundaryResult, COMPONENT_NOT_FOUND, DosPath, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_SYSTEM,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_SHARE_DELETE, RACE,
    denied_name, final_name, metadata, open_component_shared, plain_component,
    directory_entries::{verify_git_child, visit_native},
};
#[cfg(test)]
use super::super::UNSAFE_ATTRIBUTES;
use crate::{GitLocalCommand, GitLocalOutput, GitLocalRunner, git_remote_transport as transport};
use serde_json::{Value, json};
use std::{collections::BTreeSet, ffi::OsString, fs::File, path::Path, time::Instant};

#[path = "git_local_worktree.rs"]
mod worktree;

const CAP: usize = 65_536;
const CONFIG_LIMIT: usize = 16 * 1024;
const ENTRY_LIMIT: usize = 50_000;
const MAX_OFFSET: usize = 268_435_456;
const CONFIG: &str = "GIT_CONFIG_UNSUPPORTED";
const CHANGED: &str = "RACE";
const LINK: &str = "GIT_REPOSITORY_LINK";
const DIR_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
const TIMED_OUT: &str = "GIT_TIMEOUT";
const OUTPUT: &str = "GIT_OUTPUT_FAILED";
const INVALID_REVISION: &str = "INVALID_REVISION";
const DIFF: &[&str] = &["--no-ext-diff", "--no-textconv", "--no-color", "--no-renames"];
const OMITTED: &[u8] = b"Protected file content omitted.\n";

fn config_allowed(raw: &[u8]) -> bool {
    let text = match std::str::from_utf8(raw) {
        Ok(text) if raw.len() <= CONFIG_LIMIT => text,
        _ => return false,
    };
    let mut section = "";
    let mut format = false;
    for line in text.lines() {
        let line = line.trim_start_matches([' ', '\t']);
        // A conservative, single-line subset of Git's config syntax.
        if line.chars().any(char::is_control) || line.contains('\\') {
            return false;
        }
        let line = line.trim_end_matches(' ');
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if name.eq_ignore_ascii_case("core") { section = "core"; }
            else if name.eq_ignore_ascii_case("user") { section = "user"; }
            else if let Some((kind, name)) = name.split_once(" \"") {
                let Some(name) = name.strip_suffix('"') else { return false };
                if name.is_empty() || name.contains('"') { return false; }
                section = if kind.eq_ignore_ascii_case("remote") { "remote" }
                    else if kind.eq_ignore_ascii_case("branch") { "branch" }
                    else { return false };
            } else { return false; }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { return false };
        let key = key.trim_matches(' ').to_ascii_lowercase();
        let value = value.trim_matches(' ');
        let value = if let Some(quoted) = value.strip_prefix('"') {
            let Some(inner) = quoted.strip_suffix('"') else { return false };
            if inner.contains('"') { return false; }
            inner
        } else {
            if value.contains(['"', ';', '#']) { return false; }
            value
        };
        let v = value.to_ascii_lowercase();
        let boolean = matches!(v.as_str(), "true" | "false" | "yes" | "no" | "on" | "off" | "0" | "1");
        let allowed = match (section, key.as_str()) {
            ("core", "repositoryformatversion") => { format = true; value == "0" }
            ("core", "bare") => v == "false",
            ("core", "filemode" | "ignorecase" | "symlinks" | "longpaths" | "precomposeunicode") => boolean,
            ("core", "logallrefupdates") => boolean || v == "always",
            ("core", "autocrlf") => boolean || v == "input",
            ("core", "eol") => matches!(v.as_str(), "lf" | "crlf" | "native"),
            ("core", "safecrlf") => boolean || v == "warn",
            ("remote", "url" | "pushurl" | "fetch" | "prune" | "tagopt") => true,
            ("branch", "remote" | "merge" | "rebase" | "description") => true,
            ("user", "name" | "email") => true,
            _ => false,
        };
        if !allowed { return false; }
    }
    format
}

fn map_repo(error: &'static str) -> &'static str {
    if error == RACE { CHANGED } else { NOT_REPO }
}

fn budget(deadline: Instant) -> BoundaryResult<()> {
    if Instant::now() >= deadline { Err(TIMED_OUT) } else { Ok(()) }
}

fn inspect_git_tree(git: &File, limit: usize, deadline: Instant) -> BoundaryResult<()> {
    let mut root_dirs = (false, false);
    walk_git(git, "", 0, &mut 0, limit, deadline, &mut root_dirs)?;
    if !root_dirs.0 || !root_dirs.1 { return Err(NOT_REPO); }
    budget(deadline)?;
    // This is the one file whose payload the history check needs. Do not
    // serialize Git's normal replacement of packed-refs with a read lock.
    let packed = match open_component_shared(git, "packed-refs", false, 0, DIR_SHARE | FILE_SHARE_DELETE) {
        Ok(file) => Some(file),
        Err(COMPONENT_NOT_FOUND) => None,
        Err(e) => return Err(map_repo(e)),
    };
    if let Some(packed) = packed {
        let bytes = read(&packed, PACKED_REFS_CAP).map_err(map_repo)?;
        let refs = std::str::from_utf8(&bytes).map_err(|_| NOT_REPO)?;
        if refs.lines().any(|line| line.split_once(' ').is_some_and(|(_, name)| name.starts_with("refs/replace/"))) {
            return Err(NOT_REPO);
        }
    }
    budget(deadline)
}

fn walk_git(
    folder: &File, relative: &str, depth: usize, count: &mut usize, limit: usize,
    deadline: Instant, root_dirs: &mut (bool, bool),
) -> BoundaryResult<()> {
    budget(deadline)?;
    let base = final_name(folder).map_err(map_repo)?;
    visit_native(folder, |entry| {
        if *count % 256 == 0 { budget(deadline)?; }
        if *count == limit { return Err("GIT_REPOSITORY_TOO_LARGE"); }
        *count += 1;
        let name = entry.name.as_deref().filter(|name| plain_component(name)).ok_or(NOT_REPO)?;
        if depth >= 32 { return Err(NOT_REPO); }
        let directory = entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let Some(child) = verify_git_child(folder, &base, name, &entry)? else { return Ok(()) };
        let full = if relative.is_empty() { name.to_owned() } else { format!("{relative}/{name}") };
        if matches!(full.to_ascii_lowercase().as_str(),
            "shallow" | "commondir" | "gitdir" | "reftable" | "refs/replace" | "info/grafts" |
            "objects/info/alternates" | "objects/info/http-alternates")
        {
            return Err(NOT_REPO);
        }
        if directory {
            if depth == 0 {
                root_dirs.0 |= name == "refs";
                root_dirs.1 |= name == "objects";
            }
            walk_git(&child, &full, depth + 1, count, limit, deadline, root_dirs)?;
        }
        Ok(())
    }).map_err(|e| match e {
        LINK | "GIT_REPOSITORY_TOO_LARGE" | CHANGED | TIMED_OUT => e,
        _ => map_repo(e),
    })?;
    budget(deadline)
}

fn git_directory(root: &File) -> BoundaryResult<File> {
    let git = open_component_shared(root, ".git", true, 0, DIR_SHARE).map_err(map_repo)?;
    // The ordinary .git folder may carry Windows' hidden bit.
    let attrs = metadata(&git, EntryKind::Directory, false).map_err(map_repo)?.dwFileAttributes;
    if attrs & FILE_ATTRIBUTE_SYSTEM != 0
        || final_name(&git).map_err(map_repo)? != format!("{}\\.git", final_name(root).map_err(map_repo)?)
    {
        return Err(NOT_REPO);
    }
    Ok(git)
}

fn config_bytes(config: &File) -> BoundaryResult<Vec<u8>> {
    read(config, CONFIG_LIMIT).map_err(|e| if e == RACE { CHANGED } else { CONFIG })
}

impl ReadRoots {
    fn local_git_call(
        &self, path: &str, entry_limit: usize, deadline: Instant,
        action: impl FnOnce(&Path, Instant) -> BoundaryResult<Value>,
    ) -> BoundaryResult<Value> {
        self.local_git_context(path, entry_limit, deadline, |path, deadline, _, _, _| action(path, deadline), config_bytes)
    }

    #[cfg(test)]
    fn local_git_call_with(
        &self, path: &str, entry_limit: usize,
        action: impl FnOnce(&Path, Instant) -> BoundaryResult<Value>,
        read_again: impl FnOnce(&File) -> BoundaryResult<Vec<u8>>,
    ) -> BoundaryResult<Value> {
        self.local_git_context(path, entry_limit, Instant::now() + transport::TIMEOUT,
            |path, deadline, _, _, _| action(path, deadline), read_again)
    }

    fn local_git_context(
        &self, path: &str, entry_limit: usize, deadline: Instant,
        action: impl FnOnce(&Path, Instant, &File, &File, &[u8]) -> BoundaryResult<Value>,
        read_again: impl FnOnce(&File) -> BoundaryResult<Vec<u8>>,
    ) -> BoundaryResult<Value> {
        budget(deadline)?;
        let root_path = Path::new(path);
        if path.contains(';') || root_path.parent().is_none() { return Err("PATH_NOT_ALLOWED"); }
        let parsed = DosPath::parse(path).map_err(|_| "PATH_NOT_ALLOWED")?;
        let (_walk, root) = self.open_parsed_target(&parsed, EntryKind::Directory, DIR_SHARE,
            |walk, leaf| walk.open_child_shared(leaf, EntryKind::Directory, 0, DIR_SHARE))
            .map_err(|e| if e == RACE { CHANGED } else { "PATH_NOT_ALLOWED" })?;
        let git = git_directory(&root)?;
        inspect_git_tree(&git, entry_limit, deadline)?;
        let config = child(&git, "config", EntryKind::File).map_err(map_repo)?.ok_or(CONFIG)?;
        let original = config_bytes(&config)?;
        if !config_allowed(&original) { return Err(CONFIG); }
        let git_id = identity(&git).map_err(map_repo)?;
        let config_id = identity(&config).map_err(map_repo)?;
        budget(deadline)?;
        let reply = action(root_path, deadline, &root, &git, &original);
        budget(deadline)?;
        let recheck = || -> BoundaryResult<()> {
            let current_git = git_directory(&root)?;
            let current_config = child(&current_git, "config", EntryKind::File)?.ok_or(CHANGED)?;
            if identity(&current_git)? != git_id || identity(&current_config)? != config_id
                || read_again(&current_config)? != original
            {
                return Err(CHANGED);
            }
            inspect_git_tree(&current_git, entry_limit, deadline)
        };
        recheck().map_err(|e| if e == TIMED_OUT { e } else { CHANGED })?;
        budget(deadline)?;
        reply
    }

    pub fn git_log_local(
        &self, path: &str, limit: usize, paths: Option<&[String]>, runner: Option<&GitLocalRunner<'_>>,
    ) -> BoundaryResult<Value> {
        let deadline = Instant::now() + transport::TIMEOUT;
        if !(1..=200).contains(&limit) { return Err("INVALID_GIT_LOG_LIMIT"); }
        let paths = paths.unwrap_or_default();
        if paths.len() > 32 { return Err("GIT_PATH_LIMIT"); }
        for path in paths { check_name(path)?; }
        self.local_git_call(path, ENTRY_LIMIT, deadline, |root, deadline| {
            let args = args("log", &[
                format!("-n{limit}"), "--format=%H%x09%an%x09%ad%x09%s".into(),
                "--date=iso-strict".into(), "--".into(),
            ], paths);
            let mut session = Session::new(root, deadline, runner);
            let reply = session.run(args, None, false)?;
            Ok(json!({"content":String::from_utf8_lossy(&reply.stdout)}))
        })
    }

    pub fn git_show_local(
        &self, path: &str, rev: &str, file: Option<&str>, offset: usize, runner: Option<&GitLocalRunner<'_>>,
    ) -> BoundaryResult<Value> {
        let deadline = Instant::now() + transport::TIMEOUT;
        if offset > MAX_OFFSET { return Err("INVALID_OFFSET"); }
        if !valid_rev(rev) { return Err(INVALID_REVISION); }
        if let Some(file) = file { check_name(file)?; }
        self.local_git_call(path, ENTRY_LIMIT, deadline, |root, deadline| {
            let mut session = Session::new(root, deadline, runner);
            show(&mut session, rev, file, offset)
        })
    }
}

fn check_name(name: &str) -> BoundaryResult<()> {
    if !name.split('/').all(plain_component) { return Err("INVALID_FILE_PATH"); }
    if name.split('/').any(denied_name) { return Err("PROTECTED_FILE"); }
    Ok(())
}

fn valid_rev(rev: &str) -> bool {
    (1..=200).contains(&rev.len()) && !rev.starts_with(['-', '^']) && !rev.contains("..")
        && rev.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/@^~-".contains(&b))
}

fn resolved_sha(raw: &[u8]) -> BoundaryResult<String> {
    if raw.len() != 41 || raw[40] != b'\n' ||
        !raw[..40].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(INVALID_REVISION);
    }
    String::from_utf8(raw[..40].to_vec()).map_err(|_| INVALID_REVISION)
}

fn args(verb: &str, options: &[String], paths: &[String]) -> Vec<String> {
    [verb].into_iter().chain(DIFF.iter().copied()).map(str::to_owned)
        .chain(options.iter().chain(paths).cloned()).collect()
}

fn commit_paths(raw: &[u8]) -> BoundaryResult<(Vec<String>, usize)> {
    let raw = if raw.is_empty() { raw } else { raw.strip_suffix(b"\0").ok_or(OUTPUT)? };
    if raw.is_empty() { return Ok((Vec::new(), 0)); }
    filter_paths(raw.split(|&b| b == 0), |name| check_name(name).is_ok())
}

fn filter_paths<'a>(
    names: impl Iterator<Item = &'a [u8]>, allow: impl Fn(&str) -> bool,
) -> BoundaryResult<(Vec<String>, usize)> {
    let (mut allowed, denied): (Vec<_>, Vec<_>) = names.partition(|name| {
        std::str::from_utf8(name).is_ok_and(&allow)
    });
    // Literal Git directory pathspecs still select descendants, so exclude
    // every ancestor of a denied name. An unrelated prefix is not an ancestor.
    let mut ancestors = BTreeSet::new();
    for name in &denied {
        for (i, b) in name.iter().enumerate() {
            if *b == b'/' { ancestors.insert(&name[..i]); }
        }
    }
    let found = allowed.len();
    allowed.retain(|name| !ancestors.contains(name));
    let omitted = denied.len() + found - allowed.len();
    let allowed = allowed.into_iter().map(|name| {
        std::str::from_utf8(name).map(str::to_owned).map_err(|_| OUTPUT)
    }).collect::<BoundaryResult<_>>()?;
    Ok((allowed, omitted))
}

fn show(session: &mut Session<'_>, rev: &str, file: Option<&str>, offset: usize) -> BoundaryResult<Value> {
    let mut resolve = ["rev-parse", "--verify", "--quiet", "--end-of-options"].map(str::to_owned).to_vec();
    resolve.push(format!("{rev}^{{commit}}"));
    let sha = resolved_sha(&session.run(resolve, None, true)?.stdout)?;
    if let Some(file) = file {
        let blob = vec!["cat-file".into(), "blob".into(), format!("{sha}:{file}")];
        let out = session.run(blob, Some((offset, CAP + 4)), false)?;
        return Ok(page(&out.stdout, offset, out.total));
    }
    let opts = |tail: &[&str], paths: &[String]| {
        let mut options = vec!["--diff-merges=first-parent".into(), sha.clone()];
        options.extend(tail.iter().map(|s| (*s).to_owned()));
        let mut args = args("show", &options, paths);
        args.insert(0, format!("--attr-source={sha}"));
        args
    };
    let names = session.run(opts(&["--format=", "--name-only", "-z", "--"], &[]), None, false)?;
    let (safe, omitted) = commit_paths(&names.stdout)?;
    patch_page(offset, omitted, !safe.is_empty(), |window| {
        session.run(opts(&["--stat", "--patch", "--"], &safe), Some(window), false)
    })
}

fn patch_page(
    offset: usize, omitted: usize, has_paths: bool,
    patch: impl FnOnce((usize, usize)) -> BoundaryResult<GitLocalOutput>,
) -> BoundaryResult<Value> {
    let prefix_len = omitted.checked_mul(OMITTED.len()).ok_or(OUTPUT)?;
    let remaining_prefix = prefix_len.saturating_sub(offset);
    let prefix_keep = remaining_prefix.min(CAP + 4);
    let mut bytes: Vec<_> = OMITTED.iter().copied().cycle().skip(offset.min(prefix_len) % OMITTED.len())
        .take(prefix_keep).collect();
    let mut total = prefix_len;
    if has_paths {
        let patch = patch((offset.saturating_sub(prefix_len), CAP + 4 - prefix_keep))?;
        total = total.checked_add(patch.total).ok_or(OUTPUT)?;
        bytes.extend(patch.stdout);
    }
    Ok(page(&bytes, offset, total))
}

fn page(bytes: &[u8], offset: usize, total: usize) -> Value {
    let mut end = bytes.len().min(CAP);
    if end < bytes.len() {
        // Check only the at most three positions before the cut at which a
        // valid codepoint might straddle it. Invalid bytes remain lossy.
        for start in end.saturating_sub(3)..end {
            let width = match bytes[start] {
                0xc2..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf4 => 4, _ => continue,
            };
            let stop = start + width;
            if stop > end && stop <= bytes.len() && std::str::from_utf8(&bytes[start..stop]).is_ok() {
                end = start;
                break;
            }
        }
    }
    let next = offset + end;
    json!({"content": String::from_utf8_lossy(&bytes[..end]), "offset": offset,
        "next_offset": (next < total).then_some(next)})
}

fn local_command(
    install: &transport::Install, root: &Path, args: &[String], env: impl Fn(&str) -> Option<OsString>,
) -> transport::CommandSpec {
    let argv = transport::OPTIONS.iter().map(|&arg| if arg == "protocol.https.allow=always" {
        "protocol.https.allow=never"
    } else { arg }).chain(["-c", "log.mailmap=false", "-c", "core.attributesFile=NUL", "-C"])
        .map(OsString::from).chain([root.as_os_str().to_owned()])
        .chain(args.iter().map(OsString::from)).collect();
    let mut spec = transport::base_command(install, argv, env);
    spec.environment.insert("GIT_CEILING_DIRECTORIES", root.parent().unwrap().as_os_str().to_owned());
    for key in ["GIT_NO_LAZY_FETCH", "GIT_NO_REPLACE_OBJECTS", "GIT_ATTR_NOSYSTEM"] {
        spec.environment.insert(key, "1".into());
    }
    spec
}

struct Session<'a> {
    root: &'a Path,
    deadline: Instant,
    runner: Option<&'a GitLocalRunner<'a>>,
    install: Option<transport::Install>,
}

impl<'a> Session<'a> {
    fn new(root: &'a Path, deadline: Instant, runner: Option<&'a GitLocalRunner<'a>>) -> Self {
        Self { root, deadline, runner, install: None }
    }

    fn run(&mut self, args: Vec<String>, page: Option<(usize, usize)>, resolve: bool) -> BoundaryResult<GitLocalOutput> {
        self.run_profile(args, page, resolve, None, false)
    }

    fn argument_units(&mut self, args: &[String], ignore: bool) -> BoundaryResult<usize> {
        if self.runner.is_some() {
            // Allow fakes to exercise batching even without an installation.
            return Ok(512 + self.root.as_os_str().to_string_lossy().encode_utf16().count()
                + args.iter().map(|s| s.encode_utf16().count() + 3).sum::<usize>());
        }
        let command = self.command(args, None, ignore)?;
        Ok(transport::command_line(command.executable.as_os_str(), &command.argv).len())
    }

    fn command(&mut self, args: &[String], index: Option<&Path>, ignore: bool) -> BoundaryResult<transport::CommandSpec> {
        if self.install.is_none() {
            let install = transport::discover(|key| std::env::var_os(key))?;
            transport::ensure_neutral_directory(&install.directory)?;
            self.install = Some(install);
        }
        let mut command = local_command(self.install.as_ref().unwrap(), self.root, args, |k| std::env::var_os(k));
        if ignore {
            if let Some(position) = command.argv.iter().position(|arg| arg == "--literal-pathspecs") {
                command.argv.remove(position);
            }
        }
        if let Some(index) = index {
            command.environment.insert("GIT_INDEX_FILE", index.as_os_str().to_owned());
        }
        #[cfg(test)]
        for key in ["TEMP", "TMP"] {
            let scratch = index.and_then(Path::parent).unwrap_or(self.root);
            command.environment.insert(key, scratch.as_os_str().to_owned());
        }
        Ok(command)
    }

    fn run_profile(
        &mut self, args: Vec<String>, page: Option<(usize, usize)>, resolve: bool,
        index: Option<&Path>, ignore: bool,
    ) -> BoundaryResult<GitLocalOutput> {
        if Instant::now() >= self.deadline { return Err("GIT_TIMEOUT"); }
        let result = if let Some(runner) = self.runner {
            runner(GitLocalCommand { root: self.root, args: &args, deadline: self.deadline, page, index_copy: index })?
        } else {
            let command = self.command(&args, index, ignore)?;
            if transport::command_line(command.executable.as_os_str(), &command.argv).len() > 24_000 {
                return Err("GIT_PATH_LIMIT");
            }
            let (output, total) = transport::run_with(&command, self.deadline, page)
                .map_err(transport::RunFailure::code)?;
            GitLocalOutput { exit_code: output.exit_code, stdout: output.stdout, total }
        };
        if result.exit_code != 0 && !(ignore && result.exit_code == 1 && result.stdout.is_empty() && result.total == 0) {
            return Err(if resolve && result.exit_code == 1 { INVALID_REVISION } else { "GIT_FAILED" });
        }
        match page {
            Some((offset, count)) if result.stdout.len() != result.total.saturating_sub(offset).min(count) => Err(OUTPUT),
            None if result.stdout.len() > CAP => Err("GIT_OUTPUT_LIMIT"),
            _ => Ok(result),
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf, sync::{Mutex, atomic::{AtomicUsize, Ordering}}, time::{SystemTime, UNIX_EPOCH}};

    const SHA: &str = "0123456789012345678901234567890123456789";
    const CORE: &str = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n";

    pub(super) struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = PathBuf;
        fn deref(&self) -> &Self::Target { &self.0 }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if std::thread::panicking() { return; }
            let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
            assert_eq!(self.0.parent(), Some(target.as_path()));
            assert!(self.0.file_name().unwrap().to_string_lossy().starts_with("git-local-read-"));
            if let Err(e) = remove_fixture(&self.0) { panic!("fixture cleanup stopped: {e}"); }
        }
    }

    fn remove_fixture(root: &Path) -> std::io::Result<()> {
        use std::os::windows::fs::MetadataExt;
        fn collect(path: &Path, objects: bool, files: &mut Vec<(PathBuf, bool)>, dirs: &mut Vec<PathBuf>)
            -> std::io::Result<()>
        {
            let m = fs::symlink_metadata(path)?;
            if m.file_attributes() & UNSAFE_ATTRIBUTES != 0 {
                return Err(std::io::Error::other("unexpected link in fixture"));
            }
            if m.is_dir() {
                let objects = objects || (path.file_name().is_some_and(|s| s == "objects")
                    && path.parent().and_then(Path::file_name).is_some_and(|s| s == ".git"));
                for entry in fs::read_dir(path)? {
                    collect(&entry?.path(), objects, files, dirs)?;
                }
                dirs.push(path.to_owned());
            } else {
                if !m.is_file() || m.permissions().readonly() && !objects {
                    return Err(std::io::Error::other("unexpected file or read-only attribute"));
                }
                files.push((path.to_owned(), objects));
            }
            Ok(())
        }
        let (mut files, mut dirs) = (Vec::new(), Vec::new());
        collect(root, false, &mut files, &mut dirs)?;
        for (file, objects) in files {
            let stat = fs::symlink_metadata(&file)?;
            if !stat.is_file() || stat.file_attributes() & UNSAFE_ATTRIBUTES != 0 {
                return Err(std::io::Error::other("fixture file changed"));
            }
            if stat.permissions().readonly() && objects {
                let mut perm = stat.permissions();
                perm.set_readonly(false);
                fs::set_permissions(&file, perm)?;
            }
            fs::remove_file(file)?;
        }
        for dir in dirs {
            let stat = fs::symlink_metadata(&dir)?;
            if !stat.is_dir() || stat.file_attributes() & UNSAFE_ATTRIBUTES != 0 {
                return Err(std::io::Error::other("fixture directory changed"));
            }
            fs::remove_dir(dir)?;
        }
        Ok(())
    }

    pub(super) fn scratch() -> Scratch {
        scratch_at(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())
    }

    fn scratch_at(nanos: u128) -> Scratch {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let meta = fs::symlink_metadata(&target).unwrap();
        use std::os::windows::fs::MetadataExt;
        assert!(meta.is_dir() && meta.file_attributes() & UNSAFE_ATTRIBUTES == 0);
        loop {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let repo = target.join(format!("git-local-read-{}-{nanos}-{seq}", std::process::id()));
            match fs::create_dir(&repo) {
                Ok(()) => return Scratch(repo),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("cannot create Git fixture: {e}"),
            }
        }
    }

    #[test]
    fn scratch_directories_are_distinct_in_the_same_clock_tick() {
        let first = scratch_at(42);
        let second = scratch_at(42);
        assert_ne!(*first, *second);
        drop(first);
        assert!(second.is_dir());
    }

    fn fixture() -> Scratch {
        let repo = scratch();
        fs::create_dir(repo.join(".git")).unwrap();
        fs::create_dir(repo.join(".git/objects")).unwrap();
        fs::create_dir(repo.join(".git/refs")).unwrap();
        fs::write(repo.join(".git/config"), CORE).unwrap();
        repo
    }

    pub(super) fn boundary(repo: &Path) -> ReadRoots {
        ReadRoots::from_args(["--read-root".into(), repo.to_str().unwrap().to_owned()]).unwrap()
    }

    fn reply(command: GitLocalCommand<'_>, bytes: &[u8]) -> GitLocalOutput {
        let (start, size) = command.page.unwrap_or((0, bytes.len()));
        let from = start.min(bytes.len());
        let to = start.saturating_add(size).min(bytes.len());
        GitLocalOutput { exit_code: 0, stdout: bytes[from..to].to_vec(), total: bytes.len() }
    }

    #[test]
    fn config_accepts_an_ordinary_clone_and_refuses_unrecognized_syntax() {
        assert!(config_allowed(format!("{CORE}\tfilemode = true\r\n\
            \tautocrlf = input\r\n[remote \"origin\"]\r\n\turl = https://example.invalid/a.git\r\n\
            \tfetch = +refs/heads/*:refs/remotes/origin/*\r\n\tfetch = +refs/tags/*:refs/tags/*\r\n\
            [branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n\
            [user]\n\tname = \"Example Author\"\n\temail = author@example.invalid").as_bytes()));
        for extra in [
            "[include]\npath = x", "[includeIf \"gitdir:x\"]\npath = x", "[filter \"x\"]\nclean = x",
            "[diff \"x\"]\ntextconv = x", "[extensions]\nobjectformat = sha256",
            "[url \"x\"]\ninsteadOf = y", "[credential]\nhelper = x", "[alias]\nx = y",
            "[core]\nworktree = x", "[core]\nfsmonitor = x", "[core]\nhooksPath = x",
            "[core]\nsshCommand = x", "[core]\nattributesFile = x", "[remote \"x\"]\npromisor = true",
            "[core] trailing\nignorecase = true", "[core]\nignorecase", "[core]\nignorecase = true\\",
            "[core]\nignorecase = tr\u{0007}ue", "[core]\nrepositoryformatversion = 1",
            "[core]\nbare = true", "[core]\neol = unexpected",
        ] {
            assert!(!config_allowed(format!("{CORE}{extra}").as_bytes()), "{extra:?}");
        }
        assert!(!config_allowed(b"[core]\nbare=false\n"));
        assert!(!config_allowed(&[0xff]));
        assert!(!config_allowed(&vec![b' '; CONFIG_LIMIT + 1]));
    }

    #[test]
    fn rejects_arguments_without_runner_and_rejects_noncanonical_shas() {
        let repo = fixture();
        let p = repo.to_str().unwrap();
        let roots = boundary(&repo);
        let never = |_: GitLocalCommand<'_>| panic!("bad argument reached Git");
        for rev in ["^HEAD", "-h", "a..b", "a b", "", "é", "a:{b}"] {
            assert_eq!(roots.git_show_local(p, rev, None, 0, Some(&never)), Err(INVALID_REVISION));
        }
        for path in ["", "../bar", "a//b", "a\\b", "a:b", "/abs", "a/"] {
            assert_eq!(roots.git_show_local(p, "HEAD", Some(path), 0, Some(&never)), Err("INVALID_FILE_PATH"));
            assert_eq!(roots.git_log_local(p, 1, Some(&[path.into()]), Some(&never)), Err("INVALID_FILE_PATH"));
        }
        assert_eq!(roots.git_show_local(p, "HEAD", None, MAX_OFFSET + 1, Some(&never)), Err("INVALID_OFFSET"));
        assert_eq!(roots.git_log_local(p, 0, None, Some(&never)), Err("INVALID_GIT_LOG_LIMIT"));
        assert_eq!(roots.git_log_local(p, 201, None, Some(&never)), Err("INVALID_GIT_LOG_LIMIT"));
        assert_eq!(roots.git_log_local(p, 1, Some(&vec!["bar".into(); 33]), Some(&never)), Err("GIT_PATH_LIMIT"));
        for name in ["a.key", "nested/credentials.json", ".hidden"] {
            assert_eq!(roots.git_show_local(p, "HEAD", Some(name), 0, Some(&never)), Err("PROTECTED_FILE"));
            assert_eq!(roots.git_log_local(p, 1, Some(&[name.into()]), Some(&never)), Err("PROTECTED_FILE"));
        }
        for output in [format!("^{SHA}\n"), SHA.into(), format!("{SHA}\r\n"), format!("{SHA}\nextra")] {
            assert_eq!(resolved_sha(output.as_bytes()), Err(INVALID_REVISION));
        }
        let once = |cmd: GitLocalCommand<'_>| {
            assert_eq!(cmd.args[0], "rev-parse");
            Ok(reply(cmd, format!("^{SHA}\n").as_bytes()))
        };
        assert_eq!(roots.git_show_local(p, "HEAD", None, 0, Some(&once)), Err(INVALID_REVISION));
        let missing = |_: GitLocalCommand<'_>| Ok(GitLocalOutput { exit_code: 1, stdout: Vec::new(), total: 0 });
        assert_eq!(roots.git_show_local(p, "absent", None, 0, Some(&missing)), Err(INVALID_REVISION));
    }

    #[test]
    fn exact_commands_and_shared_deadline() {
        let repo = fixture();
        let roots = boundary(&repo);
        let p = repo.to_str().unwrap();
        let calls = AtomicUsize::new(0);
        let deadline = Mutex::new(None);
        let log = |cmd: GitLocalCommand<'_>| {
            assert_eq!(cmd.root, repo.as_path());
            assert_eq!(cmd.args, ["log", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames",
                "-n20", "--format=%H%x09%an%x09%ad%x09%s", "--date=iso-strict", "--", "ok.txt"]);
            assert_eq!(cmd.page, None);
            Ok(reply(cmd, b"log line\n"))
        };
        assert_eq!(roots.git_log_local(p, 20, Some(&["ok.txt".into()]), Some(&log)).unwrap()["content"], "log line\n");
        let file = |cmd: GitLocalCommand<'_>| {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    assert_eq!(cmd.args, ["rev-parse", "--verify", "--quiet", "--end-of-options", "HEAD~1^{commit}"]);
                    assert_eq!(cmd.page, None);
                    *deadline.lock().unwrap() = Some(cmd.deadline);
                    Ok(reply(cmd, format!("{SHA}\n").as_bytes()))
                }
                1 => {
                    assert_eq!(*deadline.lock().unwrap(), Some(cmd.deadline));
                    assert_eq!(cmd.args, ["cat-file", "blob", &format!("{SHA}:ok.txt")]);
                    assert_eq!(cmd.page, Some((2, CAP + 4)));
                    Ok(reply(cmd, b"01234"))
                }
                _ => panic!("unexpected process"),
            }
        };
        assert_eq!(roots.git_show_local(p, "HEAD~1", Some("ok.txt"), 2, Some(&file)).unwrap(),
            json!({"content":"234","offset":2,"next_offset":null}));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn exact_commit_arguments_hide_protected_paths_and_their_ancestors() {
        let repo = fixture();
        let roots = boundary(&repo);
        let p = repo.to_str().unwrap();
        let calls = AtomicUsize::new(0);
        let run = |cmd: GitLocalCommand<'_>| {
            let profile = format!("--attr-source={SHA}");
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(reply(cmd, format!("{SHA}\n").as_bytes())),
                1 => {
                    assert_eq!(cmd.args, [&profile, "show", "--no-ext-diff", "--no-textconv", "--no-color",
                        "--no-renames", "--diff-merges=first-parent", SHA, "--format=", "--name-only", "-z", "--"]);
                    Ok(reply(cmd, b"bar\0foo\0foo/a.key\0foo/ok.txt\0"))
                }
                2 => {
                    assert_eq!(cmd.args, [&profile, "show", "--no-ext-diff", "--no-textconv", "--no-color",
                        "--no-renames", "--diff-merges=first-parent", SHA, "--stat", "--patch", "--", "bar", "foo/ok.txt"]);
                    Ok(reply(cmd, b"safe patch\n"))
                }
                _ => panic!("unexpected process"),
            }
        };
        assert_eq!(roots.git_show_local(p, "HEAD", None, 0, Some(&run)).unwrap()["content"],
            "Protected file content omitted.\nProtected file content omitted.\nsafe patch\n");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(commit_paths(b"FOO\0foo\0foo/a.key\0foobar\0").unwrap(),
            (vec!["FOO".into(), "foobar".into()], 2));
    }

    #[test]
    fn skip_patch_for_only_omitted_names_and_page_inside_prefix() {
        let repo = fixture();
        let roots = boundary(&repo);
        let run = |cmd: GitLocalCommand<'_>| match cmd.args[0].as_str() {
            "rev-parse" => Ok(reply(cmd, format!("{SHA}\n").as_bytes())),
            _ if cmd.args.iter().any(|arg| arg == "--name-only") => Ok(reply(cmd, b"foo\0foo/a.key\0")),
            _ => panic!("all paths omitted"),
        };
        let p = repo.to_str().unwrap();
        let result = roots.git_show_local(p, "HEAD", None, OMITTED.len() + 1, Some(&run)).unwrap();
        assert_eq!(result, json!({"content":"rotected file content omitted.\n","offset":OMITTED.len()+1,"next_offset":null}));
    }

    #[test]
    fn pages_count_raw_bytes_and_do_not_split_a_character() {
        let mut bytes = vec![b'a'; CAP - 1];
        bytes.extend("月!".as_bytes());
        let first = page(&bytes, 0, bytes.len());
        assert_eq!(first["next_offset"], CAP - 1);
        assert_eq!(first["content"].as_str().unwrap().len(), CAP - 1);
        let last = page(&bytes[CAP - 1..], CAP - 1, bytes.len());
        assert_eq!(last, json!({"content":"月!","offset":CAP-1,"next_offset":null}));
        assert_eq!(page(&[0xff], 0, 1)["content"], "�");
        assert_eq!(page(b"", 100, 1), json!({"content":"","offset":100,"next_offset":null}));
    }

    #[test]
    fn rechecks_config_even_when_process_output_is_available() {
        let repo = fixture();
        let roots = boundary(&repo);
        // Test an observed byte change without defeating the genuine share
        // lock; a fake action produces output and the fake re-read differs.
        assert_eq!(roots.local_git_call_with(repo.to_str().unwrap(), ENTRY_LIMIT,
            |_, _| Ok(json!({"content":"discard me"})),
            |_| Ok(format!("{CORE}[user]\nname = changed\n").into_bytes())), Err(CHANGED));
        // Write access must be denied while the guard owns the read handle.
        let run = |cmd: GitLocalCommand<'_>| {
            let err = fs::OpenOptions::new().write(true).open(repo.join(".git/config")).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(32));
            Ok(reply(cmd, b"only safe stdout"))
        };
        let p = repo.to_str().unwrap();
        assert_eq!(roots.git_log_local(p, 1, None, Some(&run)).unwrap()["content"], "only safe stdout");
        assert_eq!(roots.local_git_call(p, 1, Instant::now() + transport::TIMEOUT, |_, _| panic!("entry limit must reject before launch")),
            Err("GIT_REPOSITORY_TOO_LARGE"));
        let run = |cmd: GitLocalCommand<'_>| {
            fs::write(repo.join(".git/commondir"), b"synthetic\n").unwrap();
            Ok(reply(cmd, b"discard me"))
        };
        assert_eq!(roots.git_log_local(p, 1, None, Some(&run)), Err(CHANGED));
    }

    /// Hold the spawn guard only while std creates the child, so that it cannot
    /// inherit the runner's handles and a slow child cannot delay the runner.
    fn output_for_test(command: &mut std::process::Command) -> std::process::Output {
        use std::process::Stdio;
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let guard = crate::broker_runner::spawn_inheritance_guard_for_test();
        let child = command.spawn();
        drop(guard);
        child.unwrap().wait_with_output().unwrap()
    }

    pub(super) fn fixture_git(repo: &Path, args: &[&str]) -> String {
        use std::process::Command;
        let install = transport::discover(|key| std::env::var_os(key)).unwrap();
        let mut verb = vec!["-c".into(), "user.name=Synthetic Author".into(),
            "-c".into(), "user.email=synthetic@example.invalid".into(),
            "-c".into(), "commit.gpgsign=false".into()];
        verb.extend(args.iter().map(|a| (*a).to_owned()));
        let spec = local_command(&install, repo, &verb, |key| match key {
            "TEMP" | "TMP" => Some(repo.as_os_str().to_owned()),
            _ => std::env::var_os(key),
        });
        let output = output_for_test(Command::new(spec.executable).args(spec.argv).current_dir(spec.cwd)
            .env_clear().envs(spec.environment));
        assert!(output.status.success(), "synthetic Git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    pub(super) fn snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fn visit(dir: &Path, rows: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
            use std::os::windows::fs::MetadataExt;
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let stat = fs::symlink_metadata(&path).unwrap();
                assert_eq!(stat.file_attributes() & UNSAFE_ATTRIBUTES, 0);
                if stat.is_dir() { visit(&path, rows); }
                else { rows.insert(path.clone(), fs::read(path).unwrap()); }
            }
        }
        let mut rows = std::collections::BTreeMap::new();
        visit(root, &mut rows);
        rows
    }

    #[test]
    #[ignore = "requires Git for Windows and an ordinary synthetic target directory"]
    fn native_packed_merge_patches_and_working_tree_overrides() {
        let repo = scratch();
        fs::create_dir(repo.join("empty-template")).unwrap();
        fixture_git(&repo, &["init", "-b", "main", "--template=empty-template"]);
        fs::write(repo.join("file.txt"), "older\n").unwrap();
        fixture_git(&repo, &["add", "--", "file.txt"]);
        fixture_git(&repo, &["commit", "-m", "initial"]);
        fixture_git(&repo, &["branch", "side"]);
        fs::write(repo.join("file.txt"), "main edit\n").unwrap();
        fixture_git(&repo, &["add", "--", "file.txt"]);
        fixture_git(&repo, &["commit", "-m", "main edit"]);
        fixture_git(&repo, &["switch", "side"]);
        fs::write(repo.join("side.txt"), "visible side content\n").unwrap();
        let mut large = vec![b'x'; CAP - 1];
        large.extend("\u{6708}end\n".as_bytes());
        large.resize(CAP * 3, b'y');
        fs::write(repo.join("zlarge.txt"), &large).unwrap();
        fixture_git(&repo, &["add", "--", "side.txt", "zlarge.txt"]);
        fixture_git(&repo, &["commit", "-m", "side edit"]);
        fixture_git(&repo, &["switch", "main"]);
        fixture_git(&repo, &["merge", "--no-ff", "-m", "merge side", "side"]);
        fixture_git(&repo, &["repack", "-ad"]);
        fixture_git(&repo, &["pack-refs", "--all"]);
        let roots = boundary(&repo);
        let p = repo.to_str().unwrap();
        let before = snapshot(&repo);
        assert!(before.keys().any(|file| file.extension().is_some_and(|ext| ext == "pack")));
        let log = roots.git_log_local(p, 20, None, None).unwrap();
        let lines: Vec<_> = log["content"].as_str().unwrap().lines()
            .map(|line| line.rsplit_once('\t').unwrap().1).collect();
        assert_eq!(lines.first(), Some(&"merge side"));
        assert_eq!(lines.last(), Some(&"initial"));
        assert!(lines.contains(&"main edit") && lines.contains(&"side edit"));
        let filtered = roots.git_log_local(p, 20, Some(&["file.txt".into()]), None).unwrap();
        let log_text = filtered["content"].as_str().unwrap();
        assert!(log_text.contains("main edit") && !log_text.contains("side edit"));
        let show = roots.git_show_local(p, "HEAD~1", Some("file.txt"), 0, None).unwrap();
        assert_eq!(show["content"], "main edit\n");
        assert_eq!(roots.git_show_local(p, "HEAD~2", Some("file.txt"), 0, None).unwrap()["content"], "older\n");
        let blob_page = roots.git_show_local(p, "HEAD", Some("zlarge.txt"), 0, None).unwrap();
        assert_eq!(blob_page["content"].as_str().unwrap().len(), CAP - 1);
        assert_eq!(blob_page["next_offset"], CAP - 1);
        let tail = roots.git_show_local(p, "HEAD", Some("zlarge.txt"), large.len() - 5, None).unwrap();
        assert_eq!(tail, json!({"content":"yyyyy","offset":large.len()-5,"next_offset":null}));
        let patch = roots.git_show_local(p, "HEAD", None, 0, None).unwrap();
        assert!(patch["content"].as_str().unwrap().contains("+visible side content"));
        assert_eq!(snapshot(&repo), before);
        fs::write(repo.join(".gitattributes"), "*.txt -diff\n").unwrap();
        fs::write(repo.join(".mailmap"), "Different Name <different@example.invalid> <synthetic@example.invalid>\n").unwrap();
        let before = snapshot(&repo);
        assert_eq!(roots.git_log_local(p, 20, None, None).unwrap(), log);
        assert_eq!(roots.git_show_local(p, "HEAD", None, 0, None).unwrap(), patch);
        assert_eq!(snapshot(&repo), before);
    }

    #[test]
    #[ignore = "requires Git for Windows in synthetic target only"]
    fn native_file_directory_transitions_return_only_safe_patch() {
        let repo = scratch();
        fs::create_dir(repo.join("empty-template")).unwrap();
        fixture_git(&repo, &["init", "-b", "main", "--template=empty-template"]);
        fs::write(repo.join("foo"), "plain foo\n").unwrap();
        fs::write(repo.join("bar"), "bar initial\n").unwrap();
        fixture_git(&repo, &["add", "--", "bar", "foo"]);
        fixture_git(&repo, &["commit", "-m", "initial"]);
        fs::remove_file(repo.join("foo")).unwrap();
        fs::create_dir(repo.join("foo")).unwrap();
        fs::write(repo.join("foo/a.key"), "synthetic private marker\n").unwrap();
        fs::write(repo.join("foo/ok.txt"), "safe child\n").unwrap();
        fs::write(repo.join("bar"), "bar changed\n").unwrap();
        fixture_git(&repo, &["add", "--", "bar", "foo"]);
        fixture_git(&repo, &["commit", "-m", "directory"]);
        let roots = boundary(&repo);
        let p = repo.to_str().unwrap();
        let count = |label: &str| {
            let result = roots.git_show_local(p, "HEAD", None, 0, None).unwrap();
            let patch = result["content"].as_str().unwrap();
            assert!(patch.starts_with("Protected file content omitted.\nProtected file content omitted.\n"));
            assert!(patch.contains("foo/ok.txt") && patch.contains(label));
            assert!(!patch.contains("foo/a.key") && !patch.contains("synthetic private marker"));
        };
        count("+bar changed");
        fs::remove_file(repo.join("foo/a.key")).unwrap();
        fs::remove_file(repo.join("foo/ok.txt")).unwrap();
        fs::remove_dir(repo.join("foo")).unwrap();
        fs::write(repo.join("foo"), "plain again\n").unwrap();
        fs::write(repo.join("bar"), "bar reversed\n").unwrap();
        fixture_git(&repo, &["add", "--", "bar", "foo"]);
        fixture_git(&repo, &["commit", "-m", "file"]);
        count("+bar reversed");
    }

    #[test]
    fn local_launch_profile_has_exact_allowlisted_environment() {
        let repo = fixture();
        let install_base = scratch();
        let expected_install = install_base.join("Git");
        for dir in ["cmd", "mingw64/bin", "mingw64/libexec/git-core"] {
            fs::create_dir_all(expected_install.join(dir)).unwrap();
        }
        for file in ["cmd/git.exe", "mingw64/bin/git.exe", "mingw64/libexec/git-core/git-remote-https.exe"] {
            fs::write(expected_install.join(file), []).unwrap();
        }
        let install = transport::discover(|key| (key == "ProgramFiles").then(|| install_base.clone().into_os_string())).unwrap();
        let cmd = local_command(&install, &repo, &["log".into()], |key| Some(format!("synthetic-{key}").into()));
        assert_eq!(cmd.cwd, expected_install);
        assert_eq!(cmd.executable, expected_install.join("cmd/git.exe"));
        let mut argv: Vec<OsString> = [
            "-c","core.fsmonitor=false","-c","core.hooksPath=NUL","-c","core.pager=cat",
            "-c","diff.external=","-c","core.untrackedCache=false","-c","protocol.allow=never",
            "-c","protocol.https.allow=never","-c","credential.helper=","-c","log.showSignature=false",
            "-c","core.quotePath=false","-c","core.askPass=","-c","http.emptyAuth=false",
            "-c","http.followRedirects=false","--no-pager","--literal-pathspecs",
            "-c","log.mailmap=false","-c","core.attributesFile=NUL","-C",
        ].into_iter().map(Into::into).collect();
        argv.extend([repo.clone().into_os_string(), "log".into()]);
        assert_eq!(cmd.argv, argv);
        let mut exe_path = expected_install.join("cmd").into_os_string();
        exe_path.push(";");
        exe_path.push(expected_install.join("mingw64").join("bin"));
        let mut expected: std::collections::BTreeMap<_, OsString> = [
            ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "NUL"),
            ("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0"), ("GIT_ASKPASS", ""),
            ("SSH_ASKPASS", ""), ("GIT_PAGER", "cat"), ("PAGER", "cat"), ("LANG", "C"),
            ("SystemRoot", "synthetic-SystemRoot"), ("TEMP", "synthetic-TEMP"), ("TMP", "synthetic-TMP"),
            ("GIT_NO_LAZY_FETCH", "1"), ("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_ATTR_NOSYSTEM", "1"),
        ].into_iter().map(|(k,v)| (k,v.into())).collect();
        expected.insert("PATH", exe_path);
        expected.insert("GIT_EXEC_PATH", expected_install.join("mingw64").join("libexec").join("git-core").into_os_string());
        expected.insert("GIT_CEILING_DIRECTORIES", repo.parent().unwrap().as_os_str().to_owned());
        assert_eq!(cmd.environment, expected);
    }

    pub(super) fn junction(link: &Path, target: &Path) {
        use std::{os::windows::fs::MetadataExt, process::Command};
        let system = std::env::var_os("SystemRoot").unwrap();
        let powershell = Path::new(&system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let output = output_for_test(Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:R4_LINK -Target $env:R4_TARGET | Out-Null"])
            .env_clear().env("SystemRoot", system).env("R4_LINK", link).env("R4_TARGET", target)
            .current_dir(link.parent().unwrap()));
        assert!(output.status.success(), "junction fixture: {}", String::from_utf8_lossy(&output.stderr));
        assert_ne!(fs::symlink_metadata(link).unwrap().file_attributes() & UNSAFE_ATTRIBUTES, 0);
    }

    #[test]
    #[ignore = "requires native Windows junction support under synthetic target"]
    fn native_junctions_refuse_both_tools_before_any_runner_and_discard_post_run_output() {
        let repo = fixture();
        let inert = scratch();
        let roots = boundary(&repo);
        let p = repo.to_str().unwrap();
        let n = AtomicUsize::new(0);
        let never = |_: GitLocalCommand<'_>| {
            n.fetch_add(1, Ordering::SeqCst);
            Err("UNEXPECTED_TEST_RUNNER")
        };
        for name in ["objects/pack", "objects/11", "refs/fixture"] {
            let link = repo.join(".git").join(name);
            junction(&link, &inert);
            let log = roots.git_log_local(p, 1, None, Some(&never));
            let show = roots.git_show_local(p, "HEAD", None, 0, Some(&never));
            fs::remove_dir(&link).unwrap(); // Remove the junction itself, not its target.
            assert_eq!(log, Err(LINK));
            assert_eq!(show, Err(LINK));
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);
        let link = repo.join(".git/refs/during-run");
        let run = |cmd: GitLocalCommand<'_>| {
            junction(&link, &inert);
            Ok(reply(cmd, b"must not be returned"))
        };
        let result = roots.git_log_local(p, 1, None, Some(&run));
        fs::remove_dir(&link).unwrap();
        assert_eq!(result, Err(CHANGED));
        assert!(inert.is_dir());
    }

    #[test]
    fn scan_skips_disappearance_and_rejects_a_different_file_id() {
        use super::super::super::directory_entries::NativeEntry;
        let repo = fixture();
        let roots = boundary(&repo);
        let (_walk, directory) = roots.open_target(repo.to_str().unwrap(), EntryKind::Directory).unwrap();
        let base = final_name(&directory).unwrap();
        let missing = NativeEntry { name: None, attributes: 0, id: [9; 16] };
        assert!(verify_git_child(&directory, &base, "gone", &missing).unwrap().is_none());
        fs::write(repo.join("present"), b"inert").unwrap();
        assert_eq!(verify_git_child(&directory, &base, "present", &missing).unwrap_err(), RACE);
    }

    #[test]
    fn config_rejection_never_launches_a_runner() {
        let repo = fixture();
        let roots = boundary(&repo);
        let p = repo.to_str().unwrap();
        let runner = |_: GitLocalCommand<'_>| panic!("unsafe configuration reached Git");
        for setting in ["[diff \"x\"]\ntextconv = marker", "[filter \"x\"]\nclean = marker",
            "[core]\nfsmonitor = marker", "[remote \"x\"]\npromisor = true"]
        {
            fs::write(repo.join(".git/config"), format!("{CORE}{setting}\n")).unwrap();
            assert_eq!(roots.git_log_local(p, 1, None, Some(&runner)), Err(CONFIG));
            assert_eq!(roots.git_show_local(p, "HEAD", None, 0, Some(&runner)), Err(CONFIG));
            assert_eq!(roots.git_log_local(p, 1, None, None), Err(CONFIG));
            assert_eq!(roots.git_show_local(p, "HEAD", None, 0, None), Err(CONFIG));
            assert!(!repo.join("marker").exists());
        }
    }
}
