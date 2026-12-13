//! Bounded Windows directory enumeration through verified handles.
use super::{
    BoundaryResult, EntryKind, Identity, ReadRoots, RACE, UNSAFE, denied_name, final_name,
    identity, metadata, open_component, plain_component, raw,
};
use serde_json::{Value, json};
use std::{collections::VecDeque, fs::File, io, mem::offset_of, slice};
use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_ID_EXTD_DIR_INFO,
    FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo, GetFileInformationByHandleEx,
};

const MAX_IMMEDIATE: usize = 10_000;
const MAX_NAVIGATION: usize = 8_000;
const DIRECTORY_ERROR: &str = "Directory could not be enumerated safely.";
const MAX_RESULTS: usize = 200;
const NAV_SKIP: &[&str] = &["dist", "build", "target", "artifacts"];

struct Entry {
    name: String,
    relative: String,
    directory: bool,
    id: Identity,
}

impl Entry {
    fn label(&self) -> &'static str {
        if self.directory { "directory" } else { "file" }
    }

    fn row(&self, recursive: bool) -> Value {
        let mut value = json!({"name": self.name, "type": self.label()});
        if recursive {
            value["path"] = json!(self.relative);
        }
        value
    }
}

pub(super) struct NativeEntry {
    pub(super) name: Option<String>,
    pub(super) attributes: u32,
    pub(super) id: [u8; 16],
}

fn walk_buffer(data: &[u8], mut visit: impl FnMut(NativeEntry) -> BoundaryResult<()>)
    -> BoundaryResult<()>
{
    const HEADER: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
    const ATTRIBUTES: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, FileAttributes);
    const NAMELEN: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength);
    const FILE_ID: usize = offset_of!(FILE_ID_EXTD_DIR_INFO, FileId);

    let mut tail = data;
    loop {
        if tail.len() < HEADER {
            return Err(DIRECTORY_ERROR);
        }
        // The header check covers these fixed-width fields. Decode with no
        // alignment assumptions about records returned by the OS.
        let field = |offset| u32::from_le_bytes(tail[offset..offset + 4].try_into().unwrap());
        let next = field(0) as usize;
        let length = field(NAMELEN) as usize;
        if length == 0 || length % 2 != 0 || length > 510 {
            return Err(DIRECTORY_ERROR);
        }
        let end = HEADER + length;
        if end > tail.len()
            || (next != 0 && (next < end || next % 8 != 0 || next >= tail.len()))
        {
            return Err(DIRECTORY_ERROR);
        }
        let wide: Vec<_> = tail[HEADER..end]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let name = String::from_utf16(&wide).ok();
        if !matches!(name.as_deref(), Some("." | "..")) {
            visit(NativeEntry {
                name,
                attributes: field(ATTRIBUTES),
                id: tail[FILE_ID..FILE_ID + 16].try_into().unwrap(),
            })?;
        }
        if next == 0 {
            return Ok(());
        }
        tail = &tail[next..];
    }
}

fn sort_key(name: &str) -> String {
    crate::python_casefold::fold(name)
}

pub(super) fn visit_native(
    folder: &File, mut visit: impl FnMut(NativeEntry) -> BoundaryResult<()>,
) -> BoundaryResult<()> {
    // The Windows information class uses variable-size records aligned to 8.
    let mut aligned = vec![0u64; 8192];
    let mut class = FileIdExtdDirectoryRestartInfo;
    loop {
        aligned.fill(0);
        let length = std::mem::size_of_val(aligned.as_slice());
        // SAFETY: owned aligned buffer, live handle, and exact writable length.
        let ok = unsafe {
            GetFileInformationByHandleEx(raw(folder), class, aligned.as_mut_ptr().cast(), length as u32)
        };
        if ok == 0 {
            if io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                return Ok(());
            }
            return Err(DIRECTORY_ERROR);
        }
        // SAFETY: u64 storage is fully initialized and the slice covers only that storage.
        let bytes = unsafe { slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), length) };
        walk_buffer(bytes, &mut visit)?;
        class = FileIdExtdDirectoryInfo;
    }
}

pub(super) fn verify_child(
    folder: &File, base_name: &str, name: &str, directory: bool, id: [u8; 16],
) -> BoundaryResult<(File, Identity)> {
    let kind = if directory { EntryKind::Directory } else { EntryKind::File };
    let child = open_component(folder, name, directory)?;
    metadata(&child, kind, true)?;
    let child_id = identity(&child)?;
    if child_id.1 != id || final_name(&child)? != format!("{base_name}\\{name}") {
        return Err(RACE);
    }
    Ok((child, child_id))
}

/// A read-only Git scan may see lock files come and go. Probe files by
/// attributes only and do not hold writers across this short inspection.
pub(super) fn verify_git_child(
    folder: &File, base: &str, name: &str, record: &NativeEntry,
) -> BoundaryResult<Option<File>> {
    use super::{ComponentOpen, COMPONENT_NOT_FOUND, FILE_LIST_DIRECTORY, FILE_TRAVERSE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_SHARE_DELETE, FILE_OPEN,
        FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT, component_handle};
    let is_dir = record.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let child = match component_handle(folder, name, 0, ComponentOpen {
        access: if is_dir { FILE_LIST_DIRECTORY | FILE_TRAVERSE } else { 0 },
        share: FILE_SHARE_READ | FILE_SHARE_WRITE | if is_dir { 0 } else { FILE_SHARE_DELETE },
        disposition: FILE_OPEN,
        options: FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
    }) {
        Ok(file) => file,
        Err(COMPONENT_NOT_FOUND) => return Ok(None),
        Err(e) => return Err(e),
    };
    if identity(&child)?.1 != record.id || final_name(&child)? != format!("{base}\\{name}") {
        return Err(RACE);
    }
    let kind = if is_dir { EntryKind::Directory } else { EntryKind::File };
    if record.attributes & super::UNSAFE_ATTRIBUTES != 0 {
        return Err("GIT_REPOSITORY_LINK");
    }
    metadata(&child, kind, true)?;
    Ok(Some(child))
}

fn children(
    folder: &File, base_name: &str, visited: &mut usize, maximum: usize, navigation: bool,
) -> BoundaryResult<Vec<Entry>> {
    let mut results = Vec::new();
    visit_native(folder, |record| {
        *visited += 1;
        if *visited > maximum {
            return Err("Directory entry budget exceeded.");
        }
        let Some(name) = record.name else { return Ok(()) };
        if !plain_component(&name) || denied_name(&name)
            || record.attributes & (super::UNSAFE_ATTRIBUTES | FILE_ATTRIBUTE_HIDDEN
                | FILE_ATTRIBUTE_SYSTEM) != 0
            || (navigation && NAV_SKIP.contains(&sort_key(&name).as_str()))
        {
            return Ok(());
        }
        let directory = record.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let Ok((_child, child_id)) = verify_child(folder, base_name, &name, directory, record.id) else {
            return Ok(());
        };
        results.push(Entry { name, relative: String::new(), directory, id: child_id });
        Ok(())
    })?;
    Ok(results)
}

fn source_name(name: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "py", "pyi", "md", "txt", "toml", "json", "jsonl", "yaml", "yml", "js", "jsx",
        "ts", "tsx", "css", "html", "rs", "ps1", "psm1", "sh", "bat", "cmd", "vbs", "ini",
        "cfg", "xml", "sql", "go", "c", "h", "cpp", "hpp", "cs",
    ];
    name.rsplit_once('.').is_some_and(|(_, suffix)| SUFFIXES.contains(&sort_key(suffix).as_str()))
}

fn match_excerpt(line: &str, needle: &str) -> Option<String> {
    let at = sort_key(line).find(needle)?;
    let mut folded_position = 0;
    let mut start = None;
    for (index, ch) in line.chars().enumerate() {
        let length = if ch.is_ascii() { 1 }
            else { crate::python_casefold::replacement(ch).map_or(ch.len_utf8(), str::len) };
        folded_position += length;
        if folded_position > at && start.is_none() {
            start = Some(index.saturating_sub(75));
        }
        if folded_position >= at + needle.len() {
            let start = start?;
            return Some(line.chars().skip(start).take((index + 1 + 115 - start).min(300)).collect());
        }
    }
    None
}

impl ReadRoots {
    fn scan_directory(&self, path: &str, depth: usize, navigation: bool)
        -> BoundaryResult<(Vec<Entry>, usize)>
    {
        let (base_walk, base) = self.open_target(path, EntryKind::Directory)?;
        let base_id = identity(&base)?;
        let base_name = &base_walk.name;
        let host_path = path.replace('/', "\\");
        let budget = if navigation { MAX_NAVIGATION } else { MAX_IMMEDIATE };
        let mut visited = 0;
        let mut visible = Vec::new();
        let mut pending = VecDeque::new();
        let mut accept = |entries: Vec<Entry>, prefix: &str, level: usize| {
            let mut entries = entries;
            if navigation {
                entries.sort_by_cached_key(|entry| (sort_key(&entry.name), entry.name.clone()));
            }
            for mut entry in entries {
                entry.relative = if prefix.is_empty() { entry.name.clone() }
                    else { format!("{prefix}/{}", entry.name) };
                if level < depth && entry.directory {
                    pending.push_back((entry.relative.clone(), level + 1, entry.id.clone()));
                }
                visible.push(entry);
            }
        };
        accept(children(&base, base_name, &mut visited, budget, navigation)?, "", 0);
        // Release closure borrows while dequeuing. Keep a bounded queue of names
        // and identities, not a handle for every queued directory.
        while let Some((prefix, level, id)) = pending.pop_front() {
            let path = format!("{}\\{}", host_path, prefix.replace('/', "\\"));
            let (walk, folder) = self.open_target(&path, EntryKind::Directory)?;
            if identity(&folder)? != id {
                return Err(RACE);
            }
            let mut entries = children(&folder, &walk.name, &mut visited, budget, true)?;
            entries.sort_by_cached_key(|entry| (sort_key(&entry.name), entry.name.clone()));
            if identity(&folder)? != id || final_name(&folder)? != walk.name {
                return Err(RACE);
            }
            for mut entry in entries {
                entry.relative = format!("{prefix}/{}", entry.name);
                if level < depth && entry.directory {
                    pending.push_back((entry.relative.clone(), level + 1, entry.id.clone()));
                }
                visible.push(entry);
            }
        }
        if identity(&base)? != base_id || final_name(&base)? != *base_name {
            return Err(UNSAFE);
        }
        let omitted = visited - visible.len();
        Ok((visible, omitted))
    }

    pub fn list_folder(&self, path: &str, limit: usize, depth: usize) -> BoundaryResult<Value> {
        if !(1..=MAX_RESULTS).contains(&limit) || depth > 4 {
            return Err("Invalid directory listing bounds.");
        }
        let (mut entries, omitted) = self.scan_directory(path, depth, depth != 0)?;
        if depth == 0 {
            entries.sort_by_cached_key(|entry| entry.name.to_lowercase());
        }
        let truncated = entries.len() > limit;
        Ok(json!({
            "entries": entries.iter().take(limit).map(|entry| entry.row(depth != 0)).collect::<Vec<_>>(),
            "truncated": truncated, "omitted_entries": omitted
        }))
    }

    pub fn list_folder_page(&self, path: &str, offset: usize, limit: usize) -> BoundaryResult<Value> {
        if offset > MAX_IMMEDIATE || !(1..=MAX_RESULTS).contains(&limit) {
            return Err("Invalid directory page bounds.");
        }
        let (mut entries, omitted) = self.scan_directory(path, 0, false)?;
        if offset > entries.len() {
            return Err("Directory offset exceeds visible entries.");
        }
        entries.sort_by_cached_key(|entry| (sort_key(&entry.name), entry.name.clone()));
        let end = (offset + limit).min(entries.len());
        Ok(json!({
            "entries": entries[offset..end].iter().map(|entry| entry.row(false)).collect::<Vec<_>>(),
            "offset": offset, "next_offset": end, "total_entries": entries.len(),
            "truncated": end < entries.len(), "omitted_entries": omitted
        }))
    }

    pub fn find_files(&self, path: &str, name: &str, maximum: usize, depth: usize) -> BoundaryResult<Value> {
        if name.is_empty() || name.chars().count() > 120 || name.contains('\0')
            || !(1..=100).contains(&maximum) || depth > 12
        {
            return Err("Invalid filename query bounds.");
        }
        let (entries, _) = self.scan_directory(path, depth, true)?;
        let query = sort_key(name);
        let mut matches = entries.iter()
            .filter(|entry| sort_key(&entry.relative).contains(&query));
        let found: Vec<_> = matches.by_ref().take(maximum)
            .map(|entry| json!({"path": entry.relative, "type": entry.label()})).collect();
        Ok(json!({"count": found.len(), "matches": found, "truncated": matches.next().is_some()}))
    }

    pub fn search_code(&self, path: &str, text: &str, maximum: usize, depth: usize)
        -> BoundaryResult<Value>
    {
        const FILE_LIMIT: usize = 1024 * 1024;
        const SEARCH_LIMIT: usize = 12 * 1024 * 1024;
        if text.is_empty() || text.chars().count() > 120 || text.contains(['\0', '\r', '\n'])
            || !(1..=100).contains(&maximum) || depth > 12
        {
            return Err("Invalid source search bounds.");
        }
        let (entries, _) = self.scan_directory(path, depth, true)?;
        let needle = sort_key(text);
        let prefix = path.replace('/', "\\");
        let mut matches = Vec::new();
        let mut scanned_files = 0;
        let mut scanned_bytes = 0;
        let mut skipped_large = 0;
        let mut truncated = false;
        'files: for entry in entries {
            if entry.directory || !source_name(&entry.name) {
                continue;
            }
            let file_path = format!("{}\\{}", prefix, entry.relative.replace('/', "\\"));
            let (walk, file) = self.open_target(&file_path, EntryKind::File)?;
            if identity(&file)? != entry.id {
                return Err(RACE);
            }
            let (size, _) = super::stamp(&file)?;
            if size > FILE_LIMIT as u64 {
                skipped_large += 1;
                continue;
            }
            let remaining = SEARCH_LIMIT - scanned_bytes;
            if size > remaining as u64 {
                truncated = true;
                break;
            }
            let (data, _, _) = super::ReadRoots::read_opened(
                walk, file, remaining.min(FILE_LIMIT), "Search byte budget exceeded.", super::read_all,
            )?;
            scanned_files += 1;
            scanned_bytes += data.len();
            let Ok(decoded) = std::str::from_utf8(&data) else { continue };
            for (line_no, line) in super::lines_with_endings(decoded).enumerate() {
                let line = line.trim_end_matches(super::line_separator);
                if let Some(excerpt) = match_excerpt(line, &needle) {
                    if matches.len() == maximum {
                        truncated = true;
                        break 'files;
                    }
                    matches.push(json!({"path": entry.relative, "line": line_no + 1, "excerpt": excerpt}));
                }
            }
        }
        Ok(json!({"matches": matches, "count": matches.len(), "truncated": truncated,
            "scanned_files": scanned_files, "skipped_large": skipped_large}))
    }
}
