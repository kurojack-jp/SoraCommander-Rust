//! Worktree admission for the two local Git tools that can read working files.
use super::*;
use super::super::super::{
    ComponentOpen, UNSAFE_ATTRIBUTES, anchor, component_handle,
    metadata, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_LIST_DIRECTORY, FILE_READ_DATA,
    FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Write, path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use windows_sys::{
    Wdk::Storage::FileSystem::{FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_NON_DIRECTORY_FILE,
        FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT},
    Win32::Foundation::OBJ_CASE_INSENSITIVE,
};

const INDEX_CAP: usize = 16 * 1024 * 1024;
const INDEX_LIST_CAP: usize = 4 * 1024 * 1024;
const FOLDER_CAP: usize = 4096;
const FILE_CAP: usize = 50_000;
const BIG: &str = "GIT_REPOSITORY_TOO_LARGE";
const UNSUPPORTED: &str = "GIT_INDEX_UNSUPPORTED";
const WORKTREE_LINK: &str = "GIT_WORKTREE_LINK";
const BUSY: &str = "GIT_FILE_BUSY";
const TEMP: &str = "GIT_TEMP_UNAVAILABLE";
const UNTRACKED: &str = "GIT_UNTRACKED_LIMIT";
const SHARING: &str = "Windows reported a component sharing violation.";

// Check the complete index framing before Git interprets any extension.
// The Git command separately validates all returned entry modes and paths.
fn index_structure(bytes: &[u8], deadline: Instant) -> BoundaryResult<()> {
    budget(deadline)?;
    let (body, hash) = bytes.split_at_checked(bytes.len().checked_sub(20).ok_or(UNSUPPORTED)?)
        .ok_or(UNSUPPORTED)?;
    let (header, mut tail) = body.split_at_checked(12).ok_or(UNSUPPORTED)?;
    if &header[..4] != b"DIRC" || !crate::sha1_matches(body, hash) { return Err(UNSUPPORTED); }
    let version = u32::from_be_bytes(header[4..8].try_into().unwrap());
    if !matches!(version, 2..=4) { return Err(UNSUPPORTED); }
    let count = u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize;
    // An unmerged name can occupy up to three entries.
    if count > FILE_CAP * 3 { return Err(BIG); }
    let mut previous_len = 0usize;
    let mut spans = Vec::with_capacity(count);
    for item in 0..count {
        if item % 256 == 0 { budget(deadline)?; }
        spans.push(body.len() - tail.len());
        let flags = tail.get(60..62).ok_or(UNSUPPORTED)?;
        let extended = flags[0] & 0x40 != 0;
        if extended && version == 2 { return Err(UNSUPPORTED); }
        let fixed = if extended { 64 } else { 62 };
        let mut path = tail.get(fixed..).ok_or(UNSUPPORTED)?;
        let mut removed = 0usize;
        if version == 4 {
            let mut value = 0usize;
            loop {
                let (&byte, rest) = path.split_first().ok_or(UNSUPPORTED)?;
                path = rest;
                value = value.checked_mul(128).and_then(|n| n.checked_add((byte & 127) as usize))
                    .ok_or(UNSUPPORTED)?;
                if byte & 128 == 0 { removed = value; break; }
                value = value.checked_add(1).ok_or(UNSUPPORTED)?;
            }
        }
        let suffix = path.iter().position(|&b| b == 0).ok_or(UNSUPPORTED)?;
        let len = previous_len.checked_sub(removed).and_then(|n| {
            if version == 4 { n.checked_add(suffix) } else { Some(suffix) }
        }).ok_or(UNSUPPORTED)?;
        let flag_len = (u16::from_be_bytes(flags.try_into().unwrap()) & 0xfff) as usize;
        if len == 0 || len.min(0xfff) != flag_len { return Err(UNSUPPORTED); }
        previous_len = len;
        let end = tail.len() - path.len() + suffix + 1;
        let next = if version == 4 { end } else { end.next_multiple_of(8) };
        if tail.get(end..next).ok_or(UNSUPPORTED)?.iter().any(|&b| b != 0) { return Err(UNSUPPORTED); }
        tail = tail.get(next..).ok_or(UNSUPPORTED)?;
    }
    let extension_start = body.len() - tail.len();
    let mut extension_headers = Vec::new();
    let mut seen = BTreeSet::new();
    while !tail.is_empty() {
        budget(deadline)?;
        let (header, data) = tail.split_at_checked(8).ok_or(UNSUPPORTED)?;
        let (signature, len) = header.split_at(4);
        // Required (lowercase-leading) extensions include link (split index)
        // and sparse index. Never give Git an index depending on either.
        if !signature[0].is_ascii_uppercase() || !seen.insert(signature) { return Err(UNSUPPORTED); }
        let len = u32::from_be_bytes(len.try_into().unwrap()) as usize;
        let (payload, rest) = data.split_at_checked(len).ok_or(UNSUPPORTED)?;
        // Git may use these acceleration tables instead of its sequential
        // scan. Check the offsets against the entry frames above.
        if signature == b"EOIE" {
            if !rest.is_empty() || len != 24
                || u32::from_be_bytes(payload[..4].try_into().unwrap()) as usize != extension_start
                || !crate::sha1_matches(&extension_headers, &payload[4..])
            {
                return Err(UNSUPPORTED);
            }
        }
        if signature == b"IEOT" {
            let records = payload.strip_prefix(&1u32.to_be_bytes()).ok_or(UNSUPPORTED)?;
            if records.is_empty() || records.len() % 8 != 0 { return Err(UNSUPPORTED); }
            let mut i = 0usize;
            for row in records.chunks_exact(8) {
                let entry_offset = u32::from_be_bytes(row[..4].try_into().unwrap()) as usize;
                let entries = u32::from_be_bytes(row[4..].try_into().unwrap()) as usize;
                if entries == 0 || spans.get(i) != Some(&entry_offset) { return Err(UNSUPPORTED); }
                i = i.checked_add(entries).ok_or(UNSUPPORTED)?;
            }
            if i != count { return Err(UNSUPPORTED); }
        }
        extension_headers.extend_from_slice(header);
        tail = rest;
    }
    Ok(())
}

fn sharing(error: &'static str) -> &'static str {
    if error == SHARING { BUSY } else { WORKTREE_LINK }
}

fn relative(
    parent: &File, part: &str, access: u32, share: u32,
) -> BoundaryResult<Option<File>> {
    if !plain_component(part) { return Err(WORKTREE_LINK); }
    match component_handle(parent, part, OBJ_CASE_INSENSITIVE, ComponentOpen {
        access, share, disposition: FILE_OPEN, options: FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
    }) {
        Ok(file) => Ok(Some(file)),
        Err(COMPONENT_NOT_FOUND) => Ok(None),
        Err(e) => Err(sharing(e)),
    }
}

fn long_name(parent: &File, file: &File, part: &str) -> BoundaryResult<()> {
    let parent_name = final_name(parent).map_err(|_| WORKTREE_LINK)?;
    let expected = format!("{}\\{part}", parent_name.trim_end_matches('\\'));
    let actual = final_name(file).map_err(|_| WORKTREE_LINK)?;
    if expected == actual || expected.to_lowercase() == actual.to_lowercase() { Ok(()) }
    else { Err(WORKTREE_LINK) }
}

fn inspect(parent: &File, name: &str, access: u32, share: u32) -> BoundaryResult<Option<(File, u32)>> {
    let Some(handle) = relative(parent, name, access, share)? else { return Ok(None) };
    let attrs = metadata(&handle, EntryKind::Either, false).map_err(|_| WORKTREE_LINK)?.dwFileAttributes;
    long_name(parent, &handle, name)?;
    Ok(Some((handle, attrs)))
}

struct IndexData { bytes: Vec<u8>, written: SystemTime }

fn live_index(git: &File, deadline: Instant) -> BoundaryResult<IndexData> {
    budget(deadline)?;
    let mut scanned = 0usize;
    visit_native(git, |ent| {
        if scanned % 256 == 0 { budget(deadline)?; }
        scanned += 1;
        let name = ent.name.ok_or(UNSUPPORTED)?;
        if name.to_ascii_lowercase().starts_with("sharedindex.") { Err(UNSUPPORTED) } else { Ok(()) }
    }).map_err(|e| if e == TIMED_OUT { e } else { UNSUPPORTED })?;
    budget(deadline)?;
    let live = inspect(git, "index", FILE_READ_DATA, FILE_SHARE_READ)?
        .ok_or("GIT_INDEX_UNAVAILABLE")?.0;
    let bytes = read(&live, INDEX_CAP).map_err(|e| match e {
        RACE => CHANGED, "GIT_METADATA_TOO_LARGE" => BIG, _ => UNSUPPORTED,
    })?;
    let written = live.metadata().and_then(|m| m.modified()).map_err(|_| UNSUPPORTED)?;
    drop(live);
    index_structure(&bytes, deadline)?;
    Ok(IndexData { bytes, written })
}

struct CopyIndex {
    _copy: File,
    _folders: Vec<File>,
    path: PathBuf,
}

impl CopyIndex {
    fn create(temp: &Path, source: &IndexData, deadline: Instant) -> BoundaryResult<Self> {
        fn make(temp: &Path, source: &IndexData, deadline: Instant) -> BoundaryResult<CopyIndex> {
            budget(deadline)?;
            let parsed = DosPath::parse(temp.to_str().ok_or(TEMP)?)?;
            let (root, _) = anchor(&parsed)?;
            let mut folders = vec![root];
            for part in &parsed.parts {
                budget(deadline)?;
                let parent = folders.last().ok_or(TEMP)?;
                let (directory, attrs) = inspect(parent, part, FILE_LIST_DIRECTORY | FILE_TRAVERSE,
                    DIR_SHARE)?.ok_or(TEMP)?;
                if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 { return Err(TEMP); }
                folders.push(directory);
            }
            static SERIAL: AtomicU64 = AtomicU64::new(0);
            let time = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| TEMP)?.as_nanos();
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            let name = format!("sora-index-{}-{time}-{serial}", std::process::id());
            let parent = folders.last().ok_or(TEMP)?;
            // Creation is relative to the verified, held TEMP handle. Delete
            // access is required by Windows for delete-on-close.
            let mut copy = component_handle(parent, &name, OBJ_CASE_INSENSITIVE, ComponentOpen {
                access: FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | 0x0001_0000,
                share: FILE_SHARE_READ, disposition: FILE_CREATE,
                options: FILE_NON_DIRECTORY_FILE | FILE_DELETE_ON_CLOSE |
                    FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
            })?;
            long_name(parent, &copy, &name)?;
            copy.write_all(&source.bytes).map_err(|_| TEMP)?;
            copy.set_modified(source.written).map_err(|_| TEMP)?;
            budget(deadline)?;
            Ok(CopyIndex { _copy: copy, _folders: folders, path: temp.join(name) })
        }
        make(temp, source, deadline).map_err(|e| if e == TIMED_OUT { e } else { TEMP })
    }
}

fn nul_rows(bytes: &[u8]) -> BoundaryResult<impl Iterator<Item = &[u8]>> {
    let raw = if bytes.is_empty() { bytes } else { bytes.strip_suffix(b"\0").ok_or(OUTPUT)? };
    Ok(raw.split(|&b| b == 0).take(if bytes.is_empty() { 0 } else { usize::MAX }))
}

fn index_path(name: &str) -> bool {
    name.split('/').all(|part| plain_component(part) && !part.eq_ignore_ascii_case(".git"))
}

fn index_names(output: &GitLocalOutput, deadline: Instant) -> BoundaryResult<BTreeSet<String>> {
    if output.total > INDEX_LIST_CAP { return Err(BIG); }
    let mut names = BTreeSet::new();
    for (i, row) in nul_rows(&output.stdout).map_err(|_| UNSUPPORTED)?.enumerate() {
        if i % 256 == 0 { budget(deadline)?; }
        let tab = row.iter().position(|&b| b == b'\t').ok_or(UNSUPPORTED)?;
        let fields = std::str::from_utf8(&row[..tab]).map_err(|_| UNSUPPORTED)?;
        let columns: Vec<_> = fields.split(' ').collect();
        if columns.len() != 3 { return Err(UNSUPPORTED); }
        match columns[0] {
            "160000" => return Err("GIT_SUBMODULE_UNSUPPORTED"),
            "100644" | "100755" | "120000" => {}
            _ => return Err(UNSUPPORTED),
        }
        if columns[1].len() != 40 || !columns[1].bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
            || !matches!(columns[2], "0" | "1" | "2" | "3") { return Err(UNSUPPORTED); }
        let name = std::str::from_utf8(&row[tab + 1..]).map_err(|_| UNSUPPORTED)?;
        if !index_path(name) { return Err(UNSUPPORTED); }
        names.insert(name.to_owned());
        if names.len() > FILE_CAP { return Err(BIG); }
    }
    Ok(names)
}

fn config_flags(raw: &[u8]) -> (bool, bool) {
    // local_git_context has already validated this exact config.
    let mut core = false;
    let mut autocrlf = false;
    let mut ignorecase = false;
    for line in std::str::from_utf8(raw).unwrap_or_default().lines().map(str::trim) {
        if line.starts_with('[') { core = line.eq_ignore_ascii_case("[core]"); }
        else if core {
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                if key.eq_ignore_ascii_case("autocrlf") { autocrlf = true; }
                if key.eq_ignore_ascii_case("ignorecase") {
                    ignorecase = matches!(value.trim().trim_matches('"').to_ascii_lowercase().as_str(),
                        "true" | "yes" | "on" | "1");
                }
            }
        }
    }
    (autocrlf, ignorecase)
}

fn flags(has_autocrlf: bool) -> Vec<String> {
    let mut flags = ["-c", "diff.autoRefreshIndex=false", "-c", "core.excludesFile=NUL"]
        .map(str::to_owned).to_vec();
    if !has_autocrlf {
        flags.extend(["-c", "core.autocrlf=input", "-c", "core.safecrlf=false"].map(str::to_owned));
    }
    flags
}

struct WorkGit<'a> {
    session: Session<'a>,
    options: Vec<String>,
    head: String,
}

impl WorkGit<'_> {
    fn resolve(&mut self, rev: &str, head: bool) -> BoundaryResult<String> {
        let mut args = self.options.clone();
        args.extend(["rev-parse", "--verify", "--quiet", "--end-of-options"].map(str::to_owned));
        args.push(format!("{rev}^{{commit}}"));
        let out = self.session.run(args, None, true)
            .map_err(|e| if e == INVALID_REVISION && head { "GIT_HEAD_UNRESOLVED" } else { e })?;
        resolved_sha(&out.stdout)
    }

    fn command(&self, verb: &str, options: Vec<String>) -> Vec<String> {
        let mut args = self.options.clone();
        if matches!(verb, "status" | "diff" | "ls-files") {
            args.push(format!("--attr-source={}", self.head));
        }
        args.push(verb.into());
        if verb == "diff" { args.extend(DIFF.iter().map(|s| (*s).to_owned())); }
        if matches!(verb, "status" | "diff") {
            args.push("--ignore-submodules=all".into());
            if verb == "status" { args.push("--no-renames".into()); }
        }
        args.extend(options);
        args
    }

    fn run(&mut self, verb: &str, args: Vec<String>, index: Option<&Path>,
        page: Option<(usize, usize)>) -> BoundaryResult<GitLocalOutput>
    {
        let args = self.command(verb, args);
        self.session.run_profile(args, page, false, index, verb == "check-ignore")
    }
}

fn words(args: &[&str]) -> Vec<String> { args.iter().map(|s| (*s).to_owned()).collect() }

fn parent_of(name: &str) -> (&str, &str) {
    name.rsplit_once('/').unwrap_or(("", name))
}

struct Tree<'a> {
    root: &'a File,
    folders: BTreeMap<String, Option<File>>,
    // Ignore files have read handles; other untracked files are never opened.
    ignores: Vec<File>,
    ignored_folders_checked: BTreeSet<String>,
    payloads: Vec<File>,
    names: BTreeSet<String>,
    files: BTreeMap<String, String>,
    folder_names: BTreeMap<String, String>,
    ignorecase: bool,
    deadline: Instant,
}

impl<'a> Tree<'a> {
    fn prepare(root: &'a File, names: BTreeSet<String>, ignorecase: bool, deadline: Instant) -> BoundaryResult<Self> {
        budget(deadline)?;
        let mut paths = BTreeSet::new();
        for (i, name) in names.iter().enumerate() {
            if i % 256 == 0 { budget(deadline)?; }
            for (i, _) in name.match_indices('/') {
                paths.insert(name[..i].to_owned());
                if paths.len() > FOLDER_CAP { return Err(BIG); }
            }
        }
        let mut this = Self {
            root, folders: BTreeMap::new(), ignores: Vec::new(), ignored_folders_checked: BTreeSet::new(),
            payloads: Vec::new(), files: BTreeMap::new(), folder_names: BTreeMap::new(), names, ignorecase, deadline,
        };
        for path in paths {
            budget(deadline)?;
            let (parent, leaf) = parent_of(&path);
            let folder = match this.folder(parent) {
                Some(dir) => inspect(dir, leaf, FILE_LIST_DIRECTORY | FILE_TRAVERSE, DIR_SHARE)?
                    .and_then(|(f, attrs)| (attrs & FILE_ATTRIBUTE_DIRECTORY != 0).then_some(f)),
                None => None,
            };
            this.folder_names.insert(this.key(&path), path.clone());
            this.folders.insert(path, folder);
        }
        for (i, name) in this.names.iter().enumerate() {
            if i % 256 == 0 { budget(deadline)?; }
            this.files.insert(this.key(name), name.clone());
        }
        this.probe_files()?;
        Ok(this)
    }

    fn key(&self, path: &str) -> String {
        if self.ignorecase { path.to_ascii_lowercase() } else { path.to_owned() }
    }

    fn folder(&self, path: &str) -> Option<&File> {
        if path.is_empty() { Some(self.root) }
        else { self.folders.get(path).and_then(Option::as_ref) }
    }

    fn probe_files(&self) -> BoundaryResult<()> {
        budget(self.deadline)?;
        for (i, path) in self.names.iter().enumerate() {
            if i % 256 == 0 { budget(self.deadline)?; }
            let (parent, leaf) = parent_of(path);
            let Some(folder) = self.folder(parent) else { continue };
            // Only admit attributes here; do not make cold Git paths incur
            // a read-access open before the child even needs them.
            let _ = inspect(folder, leaf, 0, DIR_SHARE)?;
        }
        budget(self.deadline)
    }

    fn probe_read_access(&self, name: &str) -> BoundaryResult<()> {
        budget(self.deadline)?;
        let Some(index_name) = self.files.get(&self.key(name)) else { return Ok(()) };
        let (parent, leaf) = parent_of(index_name);
        let Some(folder) = self.folder(parent) else { return Ok(()) };
        let Some((_metadata, attrs)) = inspect(folder, leaf, 0, DIR_SHARE)? else { return Ok(()) };
        if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            let _ = inspect(folder, leaf, FILE_READ_DATA, DIR_SHARE)?;
        }
        budget(self.deadline)
    }

    fn check_failed_command(&self, original: &'static str) -> &'static str {
        if original == TIMED_OUT { return original; }
        for name in &self.names {
            match self.probe_read_access(name) {
                Err(e @ (BUSY | TIMED_OUT)) => return e,
                _ => {}
            }
        }
        original
    }

    fn finish(&self) -> BoundaryResult<()> {
        // Reopen even previously absent parents: they may now exist and
        // contain an unsafe component that the first pass could not inspect.
        Self::prepare(self.root, self.names.clone(), self.ignorecase, self.deadline).map(|_| ())
            .map_err(|e| if e == TIMED_OUT { e } else { CHANGED })
    }

    fn hold_payload(&mut self, name: &str) -> BoundaryResult<bool> {
        budget(self.deadline)?;
        let Some(index_name) = self.files.get(&self.key(name)) else { return Ok(true) };
        let (parent, leaf) = parent_of(index_name);
        // Git emits the index spelling for files it reads.
        let Some(folder) = self.folder(parent) else { return Ok(true) };
        let Some((handle, attrs)) = inspect(folder, leaf, FILE_READ_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE)
            .map_err(|e| if e == BUSY { e } else { CHANGED })? else { return Ok(true) };
        if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 { return Ok(true); }
        if attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 { return Ok(false); }
        self.payloads.push(handle);
        Ok(true)
    }

    fn hold_ignore(&mut self, path: &str) -> BoundaryResult<()> {
        if self.ignored_folders_checked.contains(path) { return Ok(()); }
        let folder = self.folder(path).ok_or(CHANGED)?;
        if let Some((handle, attrs)) = inspect(folder, ".gitignore", FILE_READ_DATA, DIR_SHARE)? {
            if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 { self.ignores.push(handle); }
        }
        self.ignored_folders_checked.insert(path.to_owned());
        Ok(())
    }

    fn status_untracked(&mut self, git: &mut WorkGit<'_>, index: &Path)
        -> BoundaryResult<(Vec<String>, usize)>
    {
        let mut current = VecDeque::from([(String::new(), String::new(), 0usize)]);
        let mut accepted = Vec::new();
        let mut omitted = 0usize;
        let mut total = 0usize;
        while !current.is_empty() {
            let mut next = VecDeque::new();
            let mut candidates = Vec::new();
            for (parent, display, depth) in current.drain(..) {
                budget(self.deadline)?;
                if depth > 32 { return Err(UNTRACKED); }
                self.hold_ignore(&parent)?;
                let dir = self.folder(&parent).ok_or(CHANGED)?;
                visit_native(dir, |entry| {
                    if total % 256 == 0 { budget(self.deadline)?; }
                    total += 1;
                    if total > FILE_CAP { return Err(UNTRACKED); }
                    let Some(leaf) = entry.name else { omitted += 1; return Ok(()) };
                    if leaf.eq_ignore_ascii_case(".git") { return Ok(()); }
                    let name = if display.is_empty() { leaf.clone() } else { format!("{display}/{leaf}") };
                    let key = self.key(&name);
                    let directory = entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                    if let Some(path) = self.folder_names.get(&key).filter(|_| directory) {
                        if self.folder(path).is_none() || entry.attributes & UNSAFE_ATTRIBUTES != 0 {
                            return Err(CHANGED);
                        }
                        next.push_back((path.clone(), name, depth + 1));
                    } else if directory || !self.files.contains_key(&key) {
                        if !plain_component(&leaf) || leaf.contains('\u{7f}') { omitted += 1; }
                        else { candidates.push((name, parent.clone(), leaf, depth, entry.attributes, entry.id)); }
                    }
                    Ok(())
                }).map_err(|e| if matches!(e, UNTRACKED | CHANGED | TIMED_OUT) { e } else { WORKTREE_LINK })?;
            }
            let ignored = ignore_matches(git, index, candidates.iter().map(|t| t.0.as_str()))?;
            for (i, (name, parent_key, leaf, depth, attrs, id)) in candidates.into_iter().enumerate() {
                if i % 256 == 0 || attrs & FILE_ATTRIBUTE_DIRECTORY != 0 { budget(self.deadline)?; }
                if ignored.contains(&name) { continue; }
                if attrs & UNSAFE_ATTRIBUTES != 0 || check_name(&name).is_err() {
                    omitted += 1;
                    continue;
                }
                if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
                    accepted.push(name);
                    continue;
                }
                if self.folders.len() >= FOLDER_CAP { return Err(UNTRACKED); }
                let parent = self.folder(&parent_key).ok_or(CHANGED)?;
                let (dir, actual) = inspect(parent, &leaf, FILE_LIST_DIRECTORY | FILE_TRAVERSE, DIR_SHARE)?
                    .ok_or(CHANGED)?;
                if actual & FILE_ATTRIBUTE_DIRECTORY == 0 || identity(&dir).map_err(|_| CHANGED)?.1 != id {
                    return Err(CHANGED);
                }
                let nested = relative(&dir, ".git", 0, DIR_SHARE)?.is_some();
                if nested {
                    accepted.push(format!("{name}/"));
                } else {
                    self.folders.insert(name.clone(), Some(dir));
                    next.push_back((name.clone(), name, depth + 1));
                }
            }
            current = next;
        }
        accepted.sort_unstable();
        if accepted.iter().map(|name| name.len() + 1).sum::<usize>() > CAP { return Err("GIT_OUTPUT_LIMIT"); }
        Ok((accepted, omitted))
    }
}

fn ignore_matches<'a>(
    git: &mut WorkGit<'_>, index: &Path, input: impl Iterator<Item = &'a str>,
) -> BoundaryResult<BTreeSet<String>> {
    let mut input = input.peekable();
    let prefix = words(&["--"]);
    let mut ignored = BTreeSet::new();
    if input.peek().is_none() { return Ok(ignored); }
    let base = git.session.argument_units(&git.command("check-ignore", prefix.clone()), true)?;
    while input.peek().is_some() {
        let mut args = prefix.clone();
        let mut sent = BTreeSet::new();
        let mut units = base;
        while let Some(&name) = input.peek() {
            // Names passed plain_component and use only '/' separators: no
            // Windows quotes or backslashes need escaping.
            let cost = name.encode_utf16().count() + 3;
            if units + cost > 24_000 { break; }
            units += cost;
            sent.insert(name);
            args.push(name.to_owned());
            input.next();
        }
        if sent.is_empty() { return Err("GIT_PATH_LIMIT"); }
        const IGNORE_REPLY_CAP: usize = 3 * 24_000;
        let out = git.run("check-ignore", args, Some(index), Some((0, IGNORE_REPLY_CAP)))?;
        if out.total > IGNORE_REPLY_CAP { return Err(OUTPUT); }
        if out.exit_code == 1 { continue; }
        let raw = std::str::from_utf8(&out.stdout).map_err(|_| OUTPUT)?;
        let raw = raw.strip_suffix('\n').ok_or(OUTPUT)?;
        for line in raw.split('\n') {
            if !sent.remove(line) || !ignored.insert(line.to_owned()) { return Err(OUTPUT); }
        }
    }
    Ok(ignored)
}

fn status_record(row: &[u8]) -> BoundaryResult<(&[u8], bool)> {
    let unmerged = row.starts_with(b"u ");
    let count = if row.starts_with(b"1 ") { 9 } else if unmerged { 11 } else { return Err(OUTPUT) };
    let mut columns = row.splitn(count, |&b| b == b' ');
    columns.next();
    let xy = columns.next().filter(|s| s.len() == 2).ok_or(OUTPUT)?;
    if columns.by_ref().take(count - 3).count() != count - 3 { return Err(OUTPUT); }
    let path = columns.next().ok_or(OUTPUT)?;
    Ok((path, unmerged || !matches!(xy[1], b'.' | b'D')))
}

fn status_text(bytes: &[u8], head: &str) -> BoundaryResult<(String, usize)> {
    let mut result = String::new();
    let mut omitted = 0;
    let mut seen_head = false;
    for row in nul_rows(bytes)? {
        if let Some(header) = row.strip_prefix(b"# ") {
            if let Some(raw) = header.strip_prefix(b"branch.oid ") {
                if seen_head { return Err(OUTPUT); }
                if raw != head.as_bytes() { return Err(CHANGED); }
                seen_head = true;
            }
        } else {
            let (path, _) = status_record(row)?;
            if std::str::from_utf8(path).map_or(true, |s| check_name(s).is_err()) {
                omitted += 1;
                continue;
            }
        }
        if !result.is_empty() { result.push('\n'); }
        result.push_str(&String::from_utf8_lossy(row));
        if result.len() > CAP { return Err("GIT_OUTPUT_LIMIT"); }
    }
    if !seen_head { return Err(OUTPUT); }
    Ok((result, omitted))
}

fn numstat_names(bytes: &[u8]) -> BoundaryResult<Vec<&[u8]>> {
    let mut names = Vec::new();
    let valid = |field: &[u8]| field == b"-" || (!field.is_empty() && field.iter().all(u8::is_ascii_digit));
    for row in nul_rows(bytes)? {
        let mut fields = row.splitn(3, |&b| b == b'\t');
        let added = fields.next().ok_or(OUTPUT)?;
        let removed = fields.next().ok_or(OUTPUT)?;
        let name = fields.next().filter(|s| !s.is_empty()).ok_or(OUTPUT)?;
        if !valid(added) || !valid(removed) || ((added == b"-") != (removed == b"-")) { return Err(OUTPUT); }
        names.push(name);
    }
    Ok(names)
}

enum Request<'a> {
    Snapshot(bool),
    Diff { base: Option<&'a str>, paths: &'a [String], stat_only: bool, offset: usize },
}

impl ReadRoots {
    pub fn git_snapshot_local(&self, path: &str, include_untracked: bool, runner: Option<&GitLocalRunner<'_>>)
        -> BoundaryResult<Value>
    {
        self.worktree_call(path, Request::Snapshot(include_untracked), runner, None)
    }

    pub fn git_diff_local(
        &self, path: &str, base: Option<&str>, paths: Option<&[String]>, stat_only: bool,
        offset: usize, runner: Option<&GitLocalRunner<'_>>,
    ) -> BoundaryResult<Value> {
        self.worktree_call(path, Request::Diff {
            base, paths: paths.unwrap_or_default(), stat_only, offset,
        }, runner, None)
    }

    fn worktree_call(&self, path: &str, request: Request<'_>, runner: Option<&GitLocalRunner<'_>>, test_temp: Option<&Path>)
        -> BoundaryResult<Value>
    {
        let deadline = Instant::now() + transport::TIMEOUT;
        if let Request::Diff { base, paths, offset, .. } = &request {
            if *offset > MAX_OFFSET { return Err("INVALID_OFFSET"); }
            if base.is_some_and(|s| !valid_rev(s)) { return Err(INVALID_REVISION); }
            if paths.len() > 32 { return Err("GIT_PATH_LIMIT"); }
            for path in *paths { check_name(path)?; }
        }
        self.local_git_context(path, ENTRY_LIMIT, deadline, |repo, deadline, root, git_dir, config| {
            let (autocrlf, ignorecase) = config_flags(config);
            let uses_worktree = !matches!(request, Request::Diff { base: Some(_), .. });
            // A supported byte structure is checked before handing the index
            // to Git. No live index handle is retained during the commands.
            let index_data = if uses_worktree { Some(live_index(git_dir, deadline)) } else { None };
            if index_data.as_ref().is_some_and(|result| matches!(result, Err(UNSUPPORTED | BIG | BUSY | WORKTREE_LINK | CHANGED | TIMED_OUT))) {
                return Err(index_data.unwrap().err().unwrap());
            }
            let mut git = WorkGit { session: Session::new(repo, deadline, runner), options: flags(autocrlf), head: String::new() };
            git.head = git.resolve("HEAD", true)?;
            let index = if let Some(source) = index_data {
                let source = source?;
                let owned_temp;
                let temp = if let Some(path) = test_temp { path } else {
                    if cfg!(test) { return Err(TEMP); }
                    owned_temp = PathBuf::from(std::env::var_os("TEMP").ok_or(TEMP)?);
                    &owned_temp
                };
                Some(CopyIndex::create(temp, &source, deadline)?)
            } else { None };
            let index = index.as_ref().map(|copy| copy.path.as_path());
            let mut tree = if let Some(index) = index {
                let output = git.run("ls-files", words(&["-z", "-s"]), Some(index), Some((0, INDEX_LIST_CAP)))?;
                Some(Tree::prepare(root, index_names(&output, deadline)?, ignorecase, deadline)?)
            } else { None };
            let result = (|| match request {
                Request::Snapshot(include) => {
                    let tree = tree.as_mut().unwrap();
                    let snapshot = git.run("status", words(&["--porcelain=v2", "-z", "--branch", "--untracked-files=no"]), index, None)
                        .map_err(|e| tree.check_failed_command(e))?;
                    let (status, status_omitted) = status_text(&snapshot.stdout, &git.head)?;
                    for row in nul_rows(&snapshot.stdout)? {
                        budget(deadline)?;
                        if row.starts_with(b"# ") { continue; }
                        let (path, probe) = status_record(row)?;
                        if probe {
                            if let Ok(name) = std::str::from_utf8(path) { tree.probe_read_access(name)?; }
                        }
                    }
                    let log_args = vec!["--oneline".into(), "--no-decorate".into(), "-n10".into(), git.head.clone()];
                    let log = git.run("log", log_args, index, None)?;
                    let (untracked, omitted) = tree.status_untracked(&mut git, index.unwrap())?;
                    Ok(json!({"status":status,"log":String::from_utf8_lossy(&log.stdout),
                        "untracked_count":untracked.len(),"untracked":if include {untracked} else {Vec::new()},
                        "omitted_count":omitted + status_omitted}))
                }
                Request::Diff { base, paths, stat_only, offset } => {
                    let range = if let Some(base) = base {
                        let sha = git.resolve(base, false)?;
                        format!("{sha}...{}", git.head)
                    } else { git.head.clone() };
                    let options = |verbs: &[&str], paths: &[String]| {
                        let mut args = words(verbs);
                        args.extend([range.clone(), "--".into()]);
                        args.extend(paths.iter().cloned());
                        args
                    };
                    let stat = git.run("diff", options(&["--numstat", "-z"], paths), index, None)
                        .map_err(|e| tree.as_ref().map_or(e, |tree| tree.check_failed_command(e)))?;
                    let all = numstat_names(&stat.stdout)?;
                    let (first, _) = filter_paths(all.iter().copied(), |name| check_name(name).is_ok())?;
                    let mut withheld = BTreeSet::new();
                    if let Some(ref mut tree) = tree {
                        for name in first {
                            if !tree.hold_payload(&name)? { withheld.insert(name); }
                        }
                    }
                    let (safe, omitted) = filter_paths(all.into_iter(), |name|
                        check_name(name).is_ok() && !withheld.contains(name))?;
                    let style = if stat_only { "--stat" } else { "--patch" };
                    patch_page(offset, omitted, !safe.is_empty(), |window| {
                        git.run("diff", options(&[style], &safe), index, Some(window))
                            .map_err(|e| tree.as_ref().map_or(e, |tree| tree.check_failed_command(e)))
                    })
                }
            })();
            budget(deadline)?;
            if let Some(tree) = tree { tree.finish()?; }
            budget(deadline)?;
            result
        }, config_bytes)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{boundary, fixture_git, junction, scratch, snapshot, Scratch};
    use std::{fs, sync::Mutex};

    const COMMIT: &str = "aaaaaaaabbbbbbbbccccccccddddddddeeeeeeee";

    struct Fixture { _root: Scratch, repo: PathBuf, temp: PathBuf, roots: ReadRoots }

    impl Fixture {
        fn new(native: bool) -> Self {
            let root = scratch();
            let repo = root.join("repo");
            let temp = root.join("scratch");
            fs::create_dir(&repo).unwrap();
            fs::create_dir(&temp).unwrap();
            if native {
                let template = root.join("template");
                fs::create_dir(&template).unwrap();
                fixture_git(&repo, &["init", "-b", "main", "--template", template.to_str().unwrap()]);
                fs::write(repo.join("kept.txt"), "old\n").unwrap();
                fs::write(repo.join("other.txt"), "original\n").unwrap();
                fixture_git(&repo, &["add", "--", "kept.txt", "other.txt"]);
                fixture_git(&repo, &["commit", "-m", "initial"]);
            } else {
                fs::create_dir_all(repo.join(".git/refs")).unwrap();
                fs::create_dir(repo.join(".git/objects")).unwrap();
                fs::write(repo.join(".git/config"), "[core]\nrepositoryformatversion = 0\nbare = false\n").unwrap();
                fs::write(repo.join(".git/index"), index_bytes(None)).unwrap();
            }
            let roots = boundary(&repo);
            Self { _root: root, repo, temp, roots }
        }

        fn call(&self, request: Request<'_>, run: Option<&GitLocalRunner<'_>>) -> BoundaryResult<Value> {
            let reply = self.roots.worktree_call(self.repo.to_str().unwrap(), request, run, Some(&self.temp));
            assert_eq!(fs::read_dir(&self.temp).unwrap().count(), 0, "private index left behind");
            reply
        }

        fn diff(&self, base: Option<&str>, stat_only: bool) -> BoundaryResult<Value> {
            self.call(Request::Diff { base, paths: &[], stat_only, offset: 0 }, None)
        }
    }

    fn index_bytes(extension: Option<&[u8; 4]>) -> Vec<u8> {
        let mut result = b"DIRC\x00\x00\x00\x02\x00\x00\x00\x00".to_vec();
        if let Some(extension) = extension {
            result.extend(extension);
            result.extend(0u32.to_be_bytes());
        }
        let hash = match sha1_checked::Sha1::try_digest(&result) {
            sha1_checked::CollisionResult::Ok(hash) => hash,
            _ => panic!("fixture checksum"),
        };
        result.extend(&hash[..]);
        result
    }

    fn result(cmd: GitLocalCommand<'_>, bytes: &[u8], exit: u32) -> GitLocalOutput {
        let (offset, size) = cmd.page.unwrap_or((0, bytes.len()));
        GitLocalOutput {
            exit_code: exit, total: bytes.len(),
            stdout: bytes[offset.min(bytes.len())..offset.saturating_add(size).min(bytes.len())].to_vec(),
        }
    }

    fn verb<'a>(args: &'a [String]) -> &'a str {
        let mut i = 0;
        while let Some(a) = args.get(i) {
            if a == "-c" { i += 2; }
            else if a.starts_with("--attr-source=") { i += 1; }
            else { return a; }
        }
        panic!("missing Git verb")
    }

    fn entry(path: &[u8], mode: &str) -> Vec<u8> {
        let mut row = format!("{mode} {COMMIT} 0\t").into_bytes();
        row.extend(path);
        row.push(0);
        row
    }

    #[test]
    fn index_structure_and_modes_reject_without_worktree_process() {
        assert_eq!(index_structure(&index_bytes(None), deadline()), Ok(()));
        assert_eq!(index_structure(&index_bytes(Some(b"TREE")), deadline()), Ok(()));
        assert_eq!(index_structure(&index_bytes(Some(b"link")), deadline()), Err(UNSUPPORTED));
        assert_eq!(index_structure(&index_bytes(Some(b"sdir")), deadline()), Err(UNSUPPORTED));
        assert_eq!(index_structure(b"broken", deadline()), Err(UNSUPPORTED));
        let f = Fixture::new(false);
        let paths: &[&[u8]] = &[b"../sib.txt", b"C:/sib.txt", b"..\\sib.txt", b"sub/../../sib.txt",
            b".git/config", b"//./pipe/name", b"//server/share/x", b".GIT/x", b"a:b/x", &[0xff],
            b"/abs", b"two//parts"];
        for (path, mode, code) in paths.iter().map(|p| (*p, "100644", UNSUPPORTED))
            .chain([(b"ordinary".as_slice(), "160000", "GIT_SUBMODULE_UNSUPPORTED"),
                (b"ordinary".as_slice(), "100777", UNSUPPORTED)])
        {
            let commands = Mutex::new(Vec::new());
            let run = |cmd: GitLocalCommand<'_>| {
                let name = verb(cmd.args);
                commands.lock().unwrap().push(name.to_owned());
                match name {
                    "rev-parse" => Ok(result(cmd, format!("{COMMIT}\n").as_bytes(), 0)),
                    "ls-files" => Ok(result(cmd, &entry(path, mode), 0)),
                    _ => panic!("worktree command ran"),
                }
            };
            assert_eq!(f.call(Request::Snapshot(true), Some(&run)), Err(code));
            assert_eq!(&*commands.lock().unwrap(), &["rev-parse", "ls-files"]);
        }
    }

    #[test]
    fn errors_before_worktree_read_and_large_output() {
        let f = Fixture::new(false);
        let run = |cmd: GitLocalCommand<'_>| {
            assert_eq!(verb(cmd.args), "rev-parse");
            Ok(result(cmd, format!("{COMMIT}\n").as_bytes(), 0))
        };
        fs::remove_file(f.repo.join(".git/index")).unwrap();
        assert_eq!(f.call(Request::Snapshot(true), Some(&run)), Err("GIT_INDEX_UNAVAILABLE"));
        fs::write(f.repo.join(".git/index"), index_bytes(Some(b"link"))).unwrap();
        let never = |_: GitLocalCommand<'_>| panic!("split index reached Git");
        assert_eq!(f.call(Request::Snapshot(false), Some(&never)), Err(UNSUPPORTED));
        fs::write(f.repo.join(".git/index"), index_bytes(None)).unwrap();
        fs::write(f.repo.join(".git/sharedindex.synthetic"), b"unused").unwrap();
        assert_eq!(f.call(Request::Snapshot(false), Some(&never)), Err(UNSUPPORTED));
        fs::remove_file(f.repo.join(".git/sharedindex.synthetic")).unwrap();
        assert_eq!(f.roots.worktree_call(f.repo.to_str().unwrap(), Request::Snapshot(true), Some(&run),
            Some(&f.temp.join("missing"))), Err(TEMP));
        let run = |cmd: GitLocalCommand<'_>| match verb(cmd.args) {
            "rev-parse" => Ok(result(cmd, format!("{COMMIT}\n").as_bytes(), 0)),
            "ls-files" => Ok(result(cmd, &vec![b'x'; INDEX_LIST_CAP + 1], 0)),
            _ => panic!("index overflow reached the worktree"),
        };
        assert_eq!(f.call(Request::Snapshot(true), Some(&run)), Err(BIG));
        let run = |cmd: GitLocalCommand<'_>| match verb(cmd.args) {
            "rev-parse" => Ok(result(cmd, format!("{COMMIT}\n").as_bytes(), 0)),
            "ls-files" => Ok(result(cmd, b"", 0)),
            "status" => Ok(result(cmd, &vec![b'x'; CAP + 1], 0)),
            _ => panic!("status overflow reached next step"),
        };
        assert_eq!(f.call(Request::Snapshot(true), Some(&run)), Err("GIT_OUTPUT_LIMIT"));
    }

    #[test]
    fn porcelain_and_numstat_names_and_omission() {
        let bytes = format!("# branch.oid {COMMIT}\0# branch.head main\0\
            1 .M N... 100644 100644 100644 x y with space.txt\0\
            u UU N... 100644 100644 100644 100644 x y z conflict.txt\0\
            1 .M N... 100644 100644 100644 x y safe/a.key\0");
        let (status, omitted) = status_text(bytes.as_bytes(), COMMIT).unwrap();
        assert_eq!(omitted, 1);
        assert!(status.ends_with("conflict.txt") && status.contains("with space.txt") && !status.contains("a.key"));
        assert_eq!(status_text(b"# branch.oid different\0", COMMIT), Err(CHANGED));
        assert_eq!(status_text(b"2 unknown\0", COMMIT), Err(OUTPUT));
        assert_eq!(numstat_names(b"x\t1\tname\0"), Err(OUTPUT));
        assert_eq!(numstat_names(b"1\t0\0"), Err(OUTPUT));
        assert_eq!(numstat_names(b"1\t0\t\0foo\0bar\0"), Err(OUTPUT));
        let names = numstat_names(b"1\t0\tfoo\0-\t-\tfoo/a.key\0-\t-\tfoo/ok.txt\0").unwrap();
        assert_eq!(filter_paths(names.into_iter(), |n| check_name(n).is_ok()).unwrap(),
            (vec!["foo/ok.txt".into()], 2));
    }

    #[test]
    fn protected_diff_skips_patch_and_base_does_not_get_an_index() {
        let f = Fixture::new(false);
        let run = |cmd: GitLocalCommand<'_>| {
            assert!(cmd.index_copy.is_none());
            match verb(cmd.args) {
                "rev-parse" => Ok(result(cmd, format!("{COMMIT}\n").as_bytes(), 0)),
                "diff" => {
                    assert!(cmd.args.iter().any(|a| a == "--numstat"));
                    assert!(cmd.args.iter().any(|a| a == &format!("{COMMIT}...{COMMIT}")));
                    Ok(result(cmd, b"0\t1\tfolder\0-\t-\tfolder/a.key\0", 0))
                }
                _ => panic!("unexpected process"),
            }
        };
        let value = f.call(Request::Diff { base: Some("HEAD~1"), paths: &[], stat_only: false, offset: 0 },
            Some(&run)).unwrap();
        assert_eq!(value["content"], "Protected file content omitted.\nProtected file content omitted.\n");
    }

    #[test]
    fn exact_worktree_command_profiles_and_checked_bytes() {
        let f = Fixture::new(false);
        let p = f.repo.join(".git/index");
        let original = fs::read(&p).unwrap();
        let written = fs::metadata(&p).unwrap().modified().unwrap();
        fs::write(f.repo.join("listed.txt"), b"fixture").unwrap();
        let args_seen = Mutex::new(Vec::new());
        let run = |cmd: GitLocalCommand<'_>| {
            let name = verb(cmd.args);
            args_seen.lock().unwrap().push(cmd.args.to_vec());
            if name == "rev-parse" {
                assert!(cmd.index_copy.is_none());
            } else {
                let copy = cmd.index_copy.unwrap();
                assert_eq!(copy.parent(), Some(f.temp.as_path()));
                assert_eq!(fs::read(copy).unwrap(), original);
                assert_eq!(fs::metadata(copy).unwrap().modified().unwrap(), written);
            }
            match name {
                "rev-parse" => Ok(result(cmd, format!("{COMMIT}\n").as_bytes(), 0)),
                "ls-files" => Ok(result(cmd, b"", 0)),
                "status" => Ok(result(cmd, format!("# branch.oid {COMMIT}\0").as_bytes(), 0)),
                "log" => Ok(result(cmd, b"aaaaaaa test\n", 0)),
                "check-ignore" => Ok(result(cmd, b"", 1)),
                "diff" => {
                    let bytes = if cmd.args.iter().any(|arg| arg == "--numstat") {
                        b"1\t0\tlisted.txt\0".as_slice()
                    } else { b"+fixture\n" };
                    Ok(result(cmd, bytes, 0))
                }
                _ => panic!("unexpected command"),
            }
        };
        let got = f.call(Request::Snapshot(true), Some(&run)).unwrap();
        assert_eq!(got["untracked"], json!(["listed.txt"]));
        let got = f.call(Request::Diff { base: None, paths: &[], stat_only: false, offset: 0 }, Some(&run)).unwrap();
        assert_eq!(got["content"], "+fixture\n");
        let got = f.call(Request::Diff { base: None, paths: &[], stat_only: true, offset: 0 }, Some(&run)).unwrap();
        assert_eq!(got["content"], "+fixture\n");
        let seen = args_seen.into_inner().unwrap();
        let expected = |options: &[&str]| {
            let mut expected = words(&["-c", "diff.autoRefreshIndex=false", "-c", "core.excludesFile=NUL",
                "-c", "core.autocrlf=input", "-c", "core.safecrlf=false"]);
            expected.extend(words(options));
            expected
        };
        let attr = &format!("--attr-source={COMMIT}");
        assert_eq!(seen[0], expected(&["rev-parse", "--verify", "--quiet", "--end-of-options", "HEAD^{commit}"]));
        assert_eq!(seen[1], expected(&[attr, "ls-files", "-z", "-s"]));
        assert_eq!(seen[2], expected(&[attr, "status", "--ignore-submodules=all", "--no-renames",
            "--porcelain=v2", "-z", "--branch", "--untracked-files=no"]));
        assert_eq!(seen[3], expected(&["log", "--oneline", "--no-decorate", "-n10", COMMIT]));
        assert_eq!(seen[4], expected(&["check-ignore", "--", "listed.txt"]));
        assert_eq!(seen[7], expected(&[attr, "diff", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames",
            "--ignore-submodules=all", "--numstat", "-z", COMMIT, "--"]));
        assert_eq!(seen[8], expected(&[attr, "diff", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames",
            "--ignore-submodules=all", "--patch", COMMIT, "--", "listed.txt"]));
        assert!(seen.last().unwrap().contains(&"--stat".to_owned()));
        assert_eq!(flags(config_flags(b"[core]\n autocrlf = true\n").0).len(), 4);
        assert_eq!(config_flags(b"[core]\n ignoreCase = \"true\"\n"), (false, true));
    }

    #[test]
    fn ignore_batches_and_exit_status() {
        let f = Fixture::new(false);
        let names: Vec<_> = (0..300).map(|n| format!("{}-{n}.txt", "x".repeat(180))).collect();
        let calls = Mutex::new(0);
        let runner = |cmd: GitLocalCommand<'_>| {
            *calls.lock().unwrap() += 1;
            assert_eq!(verb(cmd.args), "check-ignore");
            assert_eq!(cmd.index_copy, Some(f.temp.as_path()));
            assert!(!cmd.args.iter().any(|arg| arg == "--literal-pathspecs"));
            Ok(result(cmd, b"", 1))
        };
        let mut git = WorkGit { session: Session::new(&f.repo, Instant::now() + transport::TIMEOUT, Some(&runner)),
            options: flags(false), head: COMMIT.into() };
        assert!(ignore_matches(&mut git, &f.temp, names.iter().map(String::as_str)).unwrap().is_empty());
        assert!(*calls.lock().unwrap() > 1);
        for (exit, bytes, reason) in [(128, b"".as_slice(), "GIT_FAILED"), (0, b"not-sent\n".as_slice(), OUTPUT)] {
            let runner = |cmd: GitLocalCommand<'_>| Ok(result(cmd, bytes, exit));
            let mut git = WorkGit { session: Session::new(&f.repo, Instant::now() + transport::TIMEOUT,
                Some(&runner)), options: flags(false), head: COMMIT.into() };
            assert_eq!(ignore_matches(&mut git, &f.temp, ["example.txt"].into_iter()), Err(reason));
        }
    }

    #[test]
    #[ignore = "requires native Git for Windows; all files remain in the synthetic target"]
    fn native_worktree_diff_snapshot_and_untracked_filters() {
        let f = Fixture::new(true);
        fs::write(f.repo.join("kept.txt"), "revised\r\n").unwrap();
        fs::write(f.repo.join(".gitignore"), "*.key\nhide/\n").unwrap();
        fs::write(f.repo.join(".gitattributes"), "*.txt -diff\n").unwrap();
        fs::write(f.repo.join("ignore.key"), "ignored").unwrap();
        fs::write(f.repo.join("with space 日本.txt"), "untracked").unwrap();
        fs::create_dir(f.repo.join("loose")).unwrap();
        fs::write(f.repo.join("loose/show.txt"), "untracked").unwrap();
        fs::write(f.repo.join("loose/.gitignore"), "*.txt\n!show.txt\n").unwrap();
        fs::create_dir(f.repo.join("empty")).unwrap();
        fs::create_dir(f.repo.join("embedded")).unwrap();
        fs::write(f.repo.join("embedded/.git"), "inert synthetic marker\n").unwrap();
        let dest = f._root.join("inert");
        fs::create_dir(&dest).unwrap();
        let link = f.repo.join("loose/link");
        junction(&link, &dest);
        let before = snapshot(&f.repo.join(".git"));
        let status = f.call(Request::Snapshot(true), None);
        fs::remove_dir(&link).unwrap();
        let status = status.unwrap();
        assert_eq!(status["untracked"], json!(["embedded/", "loose/show.txt", "with space 日本.txt"]));
        assert_eq!(status["omitted_count"], 4);
        assert!(status["status"].as_str().unwrap().contains("kept.txt"));
        let value = f.diff(None, false).unwrap();
        assert!(value["content"].as_str().unwrap().contains("+revised"));
        assert!(f.diff(None, true).unwrap()["content"].as_str().unwrap().contains("1 file changed"));
        assert_eq!(snapshot(&f.repo.join(".git")), before);
    }

    #[test]
    #[ignore = "requires native Git and Windows file sharing under target"]
    fn native_link_and_sharing_refusals_and_readable_writer() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new(true);
        fs::write(f.repo.join("kept.txt"), "updated\n").unwrap();
        let path = f.repo.join("kept.txt");
        let file = File::options().write(true).share_mode(FILE_SHARE_WRITE).open(&path).unwrap();
        assert_eq!(f.diff(None, false), Err(BUSY));
        assert_eq!(f.call(Request::Snapshot(true), None), Err(BUSY));
        drop(file);
        let held = File::options().write(true).share_mode(FILE_SHARE_WRITE).open(f.repo.join("other.txt")).unwrap();
        match f.call(Request::Snapshot(false), None) {
            Err(BUSY) => {}
            Ok(reply) => assert!(!reply["status"].as_str().unwrap().contains("other.txt")),
            other => panic!("unexpected locked-file status: {other:?}"),
        }
        drop(held);
        let file = File::options().write(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&path).unwrap();
        assert!(f.diff(None, false).unwrap()["content"].as_str().unwrap().contains("+updated"));
        drop(file);

        let local = f._root.join("local-only.txt");
        fs::write(&local, "inert").unwrap();
        fs::hard_link(&local, f.repo.join(".gitignore")).unwrap();
        assert_eq!(f.call(Request::Snapshot(true), None), Err(WORKTREE_LINK));
        fs::remove_file(f.repo.join(".gitignore")).unwrap();
        fs::remove_file(&path).unwrap();
        fs::hard_link(&local, &path).unwrap();
        assert_eq!(f.diff(None, false), Err(WORKTREE_LINK));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    #[ignore = "requires the installed Git; uses only a synthetic object store"]
    fn native_base_merge_and_detached_head() {
        let f = Fixture::new(true);
        let initial = fixture_git(&f.repo, &["rev-parse", "HEAD"]).trim().to_owned();
        fs::write(f.repo.join("kept.txt"), "committed revision\n").unwrap();
        fixture_git(&f.repo, &["add", "kept.txt"]);
        fixture_git(&f.repo, &["commit", "-m", "committed change"]);
        fixture_git(&f.repo, &["switch", "--detach", "HEAD"]);
        fs::write(f.repo.join("kept.txt"), "not committed\n").unwrap();
        let content = f.diff(Some(&initial), false).unwrap()["content"].as_str().unwrap().to_owned();
        assert!(content.contains("+committed revision") && !content.contains("not committed"));
        let status = f.call(Request::Snapshot(false), None).unwrap();
        assert!(status["status"].as_str().unwrap().contains("# branch.head (detached)"));
        assert_eq!(status["untracked"], json!([]));
        assert_eq!(f.diff(Some("no_such_ref"), false), Err(INVALID_REVISION));
        let tree = fixture_git(&f.repo, &["rev-parse", "HEAD^{tree}"]);
        let unrelated = fixture_git(&f.repo, &["commit-tree", tree.trim(), "-m", "independent"]);
        assert_eq!(f.diff(Some(unrelated.trim()), false), Err("GIT_FAILED"));
    }

    #[test]
    #[ignore = "requires Git for Windows; live and copied indexes are both synthetic"]
    fn native_live_index_update_does_not_change_the_copy() {
        let f = Fixture::new(true);
        let end = deadline();
        let parsed = DosPath::parse(f.repo.to_str().unwrap()).unwrap();
        let (_walk, pinned_root) = f.roots.open_parsed_target(&parsed, EntryKind::Directory, DIR_SHARE,
            |walk, leaf| walk.open_child_shared(leaf, EntryKind::Directory, 0, DIR_SHARE)).unwrap();
        let git_dir = git_directory(&pinned_root).unwrap();
        let data = live_index(&git_dir, end).unwrap();
        let saved = CopyIndex::create(&f.temp, &data, end).unwrap();
        fs::write(f.repo.join("staged.txt"), "new but not in the checked copy\n").unwrap();
        // Ordinary Git can still replace the live index while our copy exists.
        fixture_git(&f.repo, &["add", "--", "staged.txt"]);
        let mut git = WorkGit {
            session: Session::new(&f.repo, Instant::now() + transport::TIMEOUT, None),
            options: flags(false), head: String::new(),
        };
        git.head = git.resolve("HEAD", true).unwrap();
        let copy_names = index_names(&git.run("ls-files", words(&["-z", "-s"]),
            Some(&saved.path), Some((0, INDEX_LIST_CAP))).unwrap(), end).unwrap();
        assert!(copy_names.contains("kept.txt") && !copy_names.contains("staged.txt"));
        drop(saved);
        assert_eq!(fs::read_dir(&f.temp).unwrap().count(), 0);
        assert_ne!(data.bytes, live_index(&git_dir, end).unwrap().bytes);
        // Switch to a valid v4 index and verify the route still handles it.
        fixture_git(&f.repo, &["update-index", "--index-version=4"]);
        assert!(f.call(Request::Snapshot(false), None).unwrap()["status"].as_str().unwrap().contains("staged.txt"));
    }

    #[test]
    #[ignore = "requires Windows junctions and native Git inside target"]
    fn native_parent_case_and_tracked_junction_guard() {
        let f = Fixture::new(true);
        fs::create_dir(f.repo.join("Dir")).unwrap();
        fs::write(f.repo.join("Dir/tracked.txt"), "initial\n").unwrap();
        fixture_git(&f.repo, &["add", "--", "Dir"]);
        fixture_git(&f.repo, &["commit", "-m", "tracked folder"]);
        fs::rename(f.repo.join("Dir"), f.repo.join("intermediate")).unwrap();
        fs::rename(f.repo.join("intermediate"), f.repo.join("dir")).unwrap();
        fs::write(f.repo.join("dir/extra.txt"), "untracked\n").unwrap();
        fs::write(f.repo.join("dir/tracked.txt"), "changed\n").unwrap();
        let expected: Vec<_> = fixture_git(&f.repo, &["ls-files", "--others", "--exclude-standard"])
            .lines().map(str::to_owned).collect();
        assert_eq!(f.call(Request::Snapshot(true), None).unwrap()["untracked"], json!(expected));
        assert!(f.diff(None, false).unwrap()["content"].as_str().unwrap().contains("+changed"));
        fs::rename(f.repo.join("dir"), f.repo.join("held-ordinary")).unwrap();
        let inert = f._root.join("empty-link-target");
        fs::create_dir(&inert).unwrap();
        let mixed = f.repo.join("dIR");
        junction(&mixed, &inert);
        let snapshot = f.call(Request::Snapshot(true), None);
        let diff = f.diff(None, false);
        fs::remove_dir(&mixed).unwrap();
        assert_eq!(snapshot, Err(WORKTREE_LINK));
        assert_eq!(diff, Err(WORKTREE_LINK));
    }

    fn deadline() -> Instant { Instant::now() + transport::TIMEOUT }

    fn native_command(cmd: GitLocalCommand<'_>) -> BoundaryResult<GitLocalOutput> {
        let mut session = Session::new(cmd.root, cmd.deadline, None);
        let name = verb(cmd.args);
        session.run_profile(cmd.args.to_vec(), cmd.page, name == "rev-parse", cmd.index_copy, name == "check-ignore")
    }

    fn setup_sub(f: &Fixture) {
        fs::create_dir(f.repo.join("sub")).unwrap();
        fs::write(f.repo.join("sub/stable.txt"), "stable subfile\n").unwrap();
        fixture_git(&f.repo, &["add", "--", "sub/stable.txt"]);
        fixture_git(&f.repo, &["commit", "-m", "track safe subfolder"]);
    }

    #[test]
    #[ignore = "uses native Git and an ordinary writer only in the synthetic target"]
    fn native_all_routes_allow_writer_and_keep_index_reply_coherent() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        for mode in ["log", "show", "base", "snapshot-commit", "diff-commit", "snapshot", "diff"] {
            let f = Fixture::new(true);
            setup_sub(&f);
            let previous = fixture_git(&f.repo, &["rev-parse", "HEAD"]);
            let base = previous.trim();
            fs::write(f.repo.join("kept.txt"), "worktree edit\n").unwrap();
            let written = AtomicBool::new(false);
            let runner = |cmd: GitLocalCommand<'_>| {
                let name = verb(cmd.args);
                let early = matches!(mode, "log" | "show" | "base");
                if (early || matches!(name, "status" | "diff")) &&
                    !written.swap(true, AtomicOrdering::SeqCst)
                {
                    if !early {
                        for path in [f.repo.clone(), f.repo.join(".git"), f.repo.join("sub")] {
                            let target = path.with_extension("must-not-rename");
                            assert_eq!(fs::rename(&path, target).unwrap_err().raw_os_error(), Some(32));
                        }
                    }
                    fs::write(f.repo.join("staged.txt"), "new index entry\n").unwrap();
                    fixture_git(&f.repo, &["add", "--", "staged.txt"]);
                    if !matches!(mode, "snapshot" | "diff") {
                        fixture_git(&f.repo, &["commit", "-m", "concurrent commit"]);
                        fixture_git(&f.repo, &["pack-refs", "--all"]);
                    }
                    for path in [f.repo.join("other.txt"), f.repo.join("sub/stable.txt")] {
                        let save = path.with_extension("save-scratch");
                        fs::write(&save, fs::read(&path).unwrap()).unwrap();
                        fs::rename(&save, &path).unwrap();
                    }
                }
                native_command(cmd)
            };
            let path = f.repo.to_str().unwrap();
            let response = match mode {
                "log" => f.roots.git_log_local(path, 5, None, Some(&runner)),
                "show" => f.roots.git_show_local(path, "HEAD", Some("staged.txt"), 0, Some(&runner)),
                "base" => f.call(Request::Diff { base: Some(base), paths: &[], stat_only: false, offset: 0 }, Some(&runner)),
                "snapshot" | "snapshot-commit" => f.call(Request::Snapshot(true), Some(&runner)),
                _ => f.call(Request::Diff { base: None, paths: &[], stat_only: false, offset: 0 }, Some(&runner)),
            };
            assert!(written.load(AtomicOrdering::SeqCst), "{mode}: writer not reached");
            if mode == "snapshot-commit" { assert_eq!(response, Err(CHANGED)); continue; }
            if mode == "diff-commit" && response == Err(CHANGED) { continue; }
            let response = response.unwrap_or_else(|e| panic!("{mode}: {e}"));
            match mode {
                "log" => assert!(response["content"].as_str().unwrap().contains("concurrent commit")),
                "show" => assert_eq!(response["content"], "new index entry\n"),
                "base" => assert!(response["content"].as_str().unwrap().contains("+new index entry")),
                "snapshot" => {
                    let status = response["status"].as_str().unwrap();
                    assert!(status.contains("kept.txt") && !status.contains("staged.txt"));
                    assert_eq!(response["untracked"], json!(["staged.txt"]));
                }
                _ => {
                    let patch = response["content"].as_str().unwrap();
                    assert!(patch.contains("+worktree edit") && !patch.contains("staged.txt"), "{mode}");
                }
            }
        }
    }

    #[test]
    #[ignore = "uses Git for Windows and an inert, synthetic junction target"]
    fn native_untracked_replacement_directory_is_walked() {
        let f = Fixture::new(true);
        let replaced = f.repo.join("kept.txt");
        fs::remove_file(&replaced).unwrap();
        fs::create_dir(&replaced).unwrap();
        fs::write(replaced.join("in.txt"), "new untracked file").unwrap();
        let target = f._root.join("junction-target");
        fs::create_dir(&target).unwrap();
        let link = replaced.join("l");
        junction(&link, &target);
        let r = f.call(Request::Snapshot(true), None);
        fs::remove_dir(&link).unwrap();
        let r = r.unwrap();
        assert_eq!(r["untracked"], json!(["kept.txt/in.txt"]));
        assert_eq!(r["untracked_count"], 1);
        assert_eq!(r["omitted_count"], 1);
    }

    #[test]
    #[ignore = "uses an inert junction without running Git across that junction"]
    fn native_postcheck_detects_junction_at_previously_absent_parent() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        let f = Fixture::new(true);
        setup_sub(&f);
        let head = fixture_git(&f.repo, &["rev-parse", "HEAD"]);
        fs::rename(f.repo.join("sub"), f.repo.join("saved")).unwrap();
        let inert = f._root.join("inert");
        fs::create_dir(&inert).unwrap();
        let link = f.repo.join("sub");
        let made = AtomicBool::new(false);
        let runner = |cmd: GitLocalCommand<'_>| if verb(cmd.args) == "status" {
            junction(&link, &inert);
            made.store(true, AtomicOrdering::SeqCst);
            Ok(result(cmd, format!("# branch.oid {}\0", head.trim()).as_bytes(), 0))
        } else { native_command(cmd) };
        let r = f.call(Request::Snapshot(true), Some(&runner));
        if made.load(AtomicOrdering::SeqCst) { fs::remove_dir(&link).unwrap(); }
        assert!(made.load(AtomicOrdering::SeqCst));
        assert_eq!(r, Err(CHANGED));
    }

    #[test]
    fn expired_host_work_returns_timeout() {
        let f = Fixture::new(false);
        let passed = Instant::now() - std::time::Duration::from_millis(1);
        let (_walk, root) = f.roots.open_target(f.repo.to_str().unwrap(), EntryKind::Directory).unwrap();
        let gd = git_directory(&root).unwrap();
        assert_eq!(inspect_git_tree(&gd, ENTRY_LIMIT, passed), Err(TIMED_OUT));
        assert!(matches!(Tree::prepare(&root, BTreeSet::new(), false, passed), Err(TIMED_OUT)));
        let mut tree = Tree::prepare(&root, BTreeSet::new(), false, deadline()).unwrap();
        tree.deadline = passed;
        let mut git = WorkGit { session: Session::new(&f.repo, passed, None), options: flags(false), head: COMMIT.into() };
        assert_eq!(tree.status_untracked(&mut git, &f.temp), Err(TIMED_OUT));
        assert_eq!(tree.finish(), Err(TIMED_OUT));
    }

}
