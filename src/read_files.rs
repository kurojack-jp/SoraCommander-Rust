//! Windows only. Walk each component relative to the already verified handle.
#[path = "directory_entries.rs"]
mod directory_entries;
#[path = "image_reads.rs"]
mod image_reads;
#[path = "text_diff.rs"]
mod text_diff;
#[path = "edit_preview.rs"]
pub(crate) mod edit_preview;
#[path = "broker_files/boundary.rs"]
pub(crate) mod broker_file_boundary;
#[path = "git_refs.rs"]
mod git_refs;
#[path = "allowed_roots_config.rs"]
pub mod allowed_roots_config;
#[path = "config_builder.rs"]
pub mod config_builder;
#[path = "config_builder_package.rs"]
pub mod config_builder_package;
#[path = "config_builder_zip.rs"]
mod config_builder_zip;
#[path = "owner_branding.rs"]
pub mod owner_branding;
#[path = "dev_release.rs"]
pub mod dev_release;
pub use git_refs::{TrackedObservation, TrackedState, UntrackedObservation};

use sha2::{Digest, Sha256};
use std::{
    env, fs::File, io::Read, mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::{AsRawHandle, FromRawHandle}},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_OPEN,
            FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
            NtCreateFile,
        },
    },
    Win32::{
        Foundation::{HANDLE, UNICODE_STRING},
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
};

pub const MAX_READ_BYTES: usize = 65536;
const MAX_HASH_BYTES: usize = 512 * 1024 * 1024;
const MAX_PAGED_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROOTS: usize = 16;
const MAX_COMPONENTS: usize = 64;
const DRIVE_FIXED: u32 = 3;
const UNSAFE_ATTRIBUTES: u32 = FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_OFFLINE
    | FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

pub(crate) type BoundaryResult<T> = Result<T, &'static str>;
pub(crate) const COMPONENT_NOT_FOUND: &str = "Windows could not find the requested component.";
const BAD_PATH: &str = "Use an exact, absolute local drive path.";
const DENIED: &str = "The file is outside the permitted read scope.";
const UNSAFE: &str = "The path is unavailable or is not a supported local file.";
const RACE: &str = "The file changed or is in use.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DosPath {
    drive: u8,
    pub(crate) parts: Vec<String>,
}

impl DosPath {
    pub(crate) fn parse(value: &str) -> BoundaryResult<Self> {
        let raw = value.as_bytes();
        if raw.len() < 3 || raw.len() > 8192 || !raw[0].is_ascii_alphabetic()
            || raw[1] != b':' || !matches!(raw[2], b'\\' | b'/')
        {
            return Err(BAD_PATH);
        }
        let parts = if raw.len() == 3 {
            Vec::new()
        } else {
            value[3..].split(['\\', '/']).map(str::to_owned).collect::<Vec<_>>()
        };
        if parts.len() > MAX_COMPONENTS || parts.iter().any(|part| !plain_component(part)) {
            return Err(BAD_PATH);
        }
        Ok(Self { drive: raw[0].to_ascii_uppercase(), parts })
    }

    fn drive_root(&self) -> String {
        format!("{}:\\", char::from(self.drive))
    }

    fn within(&self, parent: &Self) -> bool {
        self.drive == parent.drive && self.parts.starts_with(&parent.parts)
    }

    fn folded(&self) -> Self {
        Self { drive: self.drive, parts: self.parts.iter().map(|p| p.to_lowercase()).collect() }
    }
}

fn plain_component(part: &str) -> bool {
    !part.is_empty() && !part.ends_with([' ', '.']) && part.encode_utf16().count() <= 255
        && !part.chars().any(|c| c < ' ' || matches!(c, ':' | '"' | '<' | '>' | '|' | '?' | '*' | '/' | '\\'))
        && !device_name(part)
}

fn device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or_default().trim_end().to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul" | "clock$" | "conin$" | "conout$")
        || ["com", "lpt"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|digit| {
                matches!(digit, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            })
        })
}

// Baseline: Next db6318a file_reads.py. The CLI intentionally applies the
// full rule to root names and every ancestor, as allowed-roots startup does.
fn denied_name(part: &str) -> bool {
    let name = crate::python_casefold::fold(part);
    const NAMES: &[&str] = &[
        "secrets", "secret", "credentials", "credential", "tokens", "token",
        "private_keys", "private-keys", "private_key", "private-key",
        "node_modules", "__pycache__", "venv", "auth.json", "oauth.json", "api-keys.json",
        "apikeys.json", "id_rsa", "id_ed25519", "id_dsa", "id_ecdsa",
        // Keep receipt artifacts out of the shared file/Git boundary even
        // when someone offers a path outside the usual local profile.
        "soracommanderrust", "command-receipts-v1.json",
        "start-sora-commander.cmd", "state", "runtime", "logs", "temp", "soracommandernext",
    ];
    const PREFIXES: &[&str] = &[
        "credentials.", "credential.", "secret.", "secrets.", "token.", "tokens.",
        "api_key.", "api-key.", "private_key.", "private-key.", "owner-output-archive.",
        "owner-command-journal.", "owner-journal.",
    ];
    const SUFFIXES: &[&str] = &[
        ".user.txt", ".pem", ".key", ".pfx", ".p12", ".jks", ".keystore", ".kdbx", ".env",
        ".sqlite", ".sqlite3", ".db", ".db3", ".wal", ".shm", ".journal",
        ".zip", ".7z", ".rar", ".tar", ".tgz", ".gz", ".bak", ".backup",
    ];
    name.starts_with('.') || NAMES.contains(&name.as_str())
        || PREFIXES.iter().any(|p| name.starts_with(p)) || SUFFIXES.iter().any(|s| name.ends_with(s))
}

fn location(key: &str) -> BoundaryResult<Option<DosPath>> {
    match env::var(key) {
        Ok(value) => DosPath::parse(&value).map(|path| Some(path.folded())),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(BAD_PATH),
    }
}

fn is_system_folder(path: &DosPath) -> bool {
    let first = path.parts.first().map(String::as_str);
    matches!(first, Some("windows" | "program files" | "program files (x86)" | "programdata"
        | "system volume information" | "$recycle.bin"))
}

fn check_root(path: &DosPath) -> BoundaryResult<()> {
    let folded = path.folded();
    let profile = location("USERPROFILE")?.ok_or("Owner profile environment is unavailable.")?;
    let mut app_data = profile.clone();
    app_data.parts.push("appdata".into());
    if path.parts.is_empty() || path.parts.iter().any(|name| denied_name(name))
        || profile.within(&folded) || folded.within(&app_data) || is_system_folder(&folded)
    {
        return Err(DENIED);
    }
    for key in ["SystemRoot", "WINDIR", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432",
        "ProgramData", "LOCALAPPDATA", "APPDATA"]
    {
        if let Some(blocked) = location(key)? {
            if folded.within(&blocked) || blocked.within(&folded) {
                return Err(DENIED);
            }
        }
    }
    Ok(())
}

fn raw(file: &File) -> HANDLE {
    file.as_raw_handle()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity(u64, [u8; 16]);

fn identity(file: &File) -> BoundaryResult<Identity> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: file owns the handle and the buffer matches the FileIdInfo class.
    let ok = unsafe {
        GetFileInformationByHandleEx(raw(file), FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32)
    };
    if ok == 0 || info.FileId.Identifier == [0; 16] {
        return Err(UNSAFE);
    }
    Ok(Identity(info.VolumeSerialNumber, info.FileId.Identifier))
}

fn final_name(file: &File) -> BoundaryResult<String> {
    // Bounded; the admitted input is capped at 8192 UTF-8 bytes.
    let mut name = vec![0u16; 16384];
    // SAFETY: file owns the handle and the buffer is writable for its stated capacity.
    let length = unsafe {
        GetFinalPathNameByHandleW(raw(file), name.as_mut_ptr(), name.len() as u32, VOLUME_NAME_GUID)
    } as usize;
    if length == 0 || length >= name.len() {
        return Err(UNSAFE);
    }
    String::from_utf16(&name[..length]).map_err(|_| UNSAFE)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Directory,
    Either,
}

fn metadata(file: &File, expected: EntryKind, below_anchor: bool) -> BoundaryResult<BY_HANDLE_FILE_INFORMATION> {
    metadata_with_links(file, expected, below_anchor, false)
}

fn metadata_with_links(
    file: &File, expected: EntryKind, below_anchor: bool, allow_hardlinks: bool,
) -> BoundaryResult<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: live owned handle and a writable correctly typed output buffer.
    let disk = unsafe { GetFileType(raw(file)) } == FILE_TYPE_DISK;
    let ok = unsafe { GetFileInformationByHandle(raw(file), &mut info) };
    let attrs = info.dwFileAttributes;
    let directory = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
    let kind = if directory { EntryKind::Directory } else { EntryKind::File };
    if !disk || ok == 0 || (expected != EntryKind::Either && kind != expected)
        || attrs & UNSAFE_ATTRIBUTES != 0
        || (below_anchor && attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0)
        || (!directory && (info.nNumberOfLinks == 0 || (!allow_hardlinks && info.nNumberOfLinks != 1)))
    {
        return Err(UNSAFE);
    }
    Ok(info)
}

fn anchor(path: &DosPath) -> BoundaryResult<(File, String)> {
    let drive = path.drive_root();
    let wide = drive.encode_utf16().chain([0]).collect::<Vec<_>>();
    // Query the mount manager for a local volume GUID, then open that volume,
    // not the DOS drive letter, which could be reassigned during the walk.
    let mut volume = [0u16; 64];
    // SAFETY: the drive string is terminated and the output buffer is writable.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(wide.as_ptr(), volume.as_mut_ptr(), volume.len() as u32)
    };
    if ok == 0 {
        return Err(UNSAFE);
    }
    let end = volume.iter().position(|&unit| unit == 0).ok_or(UNSAFE)?;
    let volume_name = String::from_utf16(&volume[..end]).map_err(|_| UNSAFE)?;
    let guid = volume_name.strip_prefix(r"\\?\Volume{").and_then(|rest| rest.strip_suffix("}\\"))
        .ok_or(UNSAFE)?;
    if guid.len() != 36 || !guid.bytes().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }
    }) {
        return Err(UNSAFE);
    }
    // SAFETY: the validated volume GUID string is NUL-terminated.
    if unsafe { GetDriveTypeW(volume.as_ptr()) } != DRIVE_FIXED {
        return Err(UNSAFE);
    }
    let file = File::options().access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL)
        .open(&volume_name).map_err(|_| UNSAFE)?;
    metadata(&file, EntryKind::Directory, false)?;
    let name = final_name(&file)?;
    if !name.eq_ignore_ascii_case(&volume_name) {
        return Err(UNSAFE);
    }
    Ok((file, name))
}

fn open_component(parent: &File, part: &str, directory: bool) -> BoundaryResult<File> {
    open_component_with_attributes(parent, part, directory, 0)
}

fn open_component_with_attributes(
    parent: &File, part: &str, directory: bool, attributes: u32,
) -> BoundaryResult<File> {
    open_component_shared(parent, part, directory, attributes, FILE_SHARE_READ)
}

fn open_component_shared(
    parent: &File, part: &str, directory: bool, attributes: u32, share: u32,
) -> BoundaryResult<File> {
    let access = if directory { FILE_LIST_DIRECTORY | FILE_TRAVERSE } else { FILE_READ_DATA };
    // Check directory vs file on the opened handle. FILE_DIRECTORY_FILE
    // cannot be combined with our required no-reparse/no-recall options.
    component_handle(parent, part, attributes, ComponentOpen {
        access, share, disposition: FILE_OPEN, options: FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
    })
}

struct ComponentOpen {
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
}

fn component_handle(
    parent: &File, part: &str, attributes: u32, open: ComponentOpen,
) -> BoundaryResult<File> {
    let mut wide = part.encode_utf16().collect::<Vec<_>>();
    let length = (wide.len() * 2) as u16;
    let mut name = UNICODE_STRING { Length: length, MaximumLength: length, Buffer: wide.as_mut_ptr() };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: raw(parent),
        ObjectName: &mut name,
        Attributes: attributes,
        SecurityDescriptor: null_mut(),
        SecurityQualityOfService: null_mut(),
    };
    let mut handle: HANDLE = null_mut();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: the checked name is a single relative component, all buffers
    // outlive the synchronous call, and valid returned handles transfer ownership once.
    let status = unsafe {
        NtCreateFile(&mut handle, open.access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs, &mut io, null(), 0, open.share, open.disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | open.options,
            null(), 0)
    };
    if status < 0 {
        return Err(match status as u32 {
            0xC0000022 => "Windows denied access to the requested component.",
            0xC0000043 => "Windows reported a component sharing violation.",
            0xC0000034 => COMPONENT_NOT_FOUND,
            0xC0000033 => "Windows rejected the component name.",
            0xC0000035 => "The requested component already exists.",
            _ => "Windows could not open the requested component.",
        });
    }
    if handle.is_null() || handle as isize == -1 {
        return Err(RACE);
    }
    // SAFETY: successful NtCreateFile returned a handle owned by this function.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(crate) struct Walk {
    parents: Vec<File>,
    name: String,
    volume: String,
}

impl Walk {
    pub(crate) fn new(path: &DosPath) -> BoundaryResult<Self> {
        let (anchor, volume) = anchor(path).map_err(|_| "Local fixed volume could not be opened.")?;
        Ok(Self { parents: vec![anchor], name: volume.clone(), volume })
    }

    fn open(&mut self, part: &str, kind: EntryKind) -> BoundaryResult<File> {
        self.open_with_attributes(part, kind, 0)
    }

    fn open_with_attributes(
        &mut self, part: &str, kind: EntryKind, attributes: u32,
    ) -> BoundaryResult<File> {
        let file = self.open_child(part, kind, attributes)?;
        self.name = self.child_name(part);
        Ok(file)
    }

    pub(crate) fn child_name(&self, part: &str) -> String {
        format!("{}\\{part}", self.name.trim_end_matches('\\'))
    }

    fn open_child(&self, part: &str, kind: EntryKind, attributes: u32) -> BoundaryResult<File> {
        self.open_child_shared(part, kind, attributes, FILE_SHARE_READ)
    }

    pub(crate) fn open_child_shared(
        &self, part: &str, kind: EntryKind, attributes: u32, share: u32,
    ) -> BoundaryResult<File> {
        let file = open_component_shared(
            self.current(), part, kind == EntryKind::Directory, attributes, share,
        )?;
        self.verify_child(&file, part, kind)?;
        Ok(file)
    }

    fn verify_child(&self, file: &File, part: &str, kind: EntryKind) -> BoundaryResult<()> {
        metadata(file, kind, true).map_err(|_| "Unsupported component attributes or link count.")?;
        // Compare the exact normalized long name opened by the OS. This also
        // rejects DOS short names and distinguishes case-sensitive siblings.
        if final_name(file).map_err(|_| "Component normalized name could not be queried.")? != self.child_name(part) {
            return Err("Component spelling differs from its normalized name.");
        }
        Ok(())
    }

    pub(crate) fn descend(&mut self, part: &str) -> BoundaryResult<()> {
        self.descend_shared(part, FILE_SHARE_READ)
    }

    fn descend_shared(&mut self, part: &str, share: u32) -> BoundaryResult<()> {
        let directory = self.open_child_shared(part, EntryKind::Directory, 0, share)?;
        self.name = self.child_name(part);
        self.parents.push(directory);
        Ok(())
    }

    fn current(&self) -> &File {
        self.parents.last().expect("walk always has a drive root")
    }
}

pub(crate) enum TunnelPathKind {
    Host,
    Client,
    ReadFolder,
}

/// Non-inheritable, read-shared handles. Escape the usual single-link rule
/// only for the Cargo-built Host; continue to refuse all reparse points.
pub(crate) fn open_tunnel_path(value: &str, role: TunnelPathKind) -> BoundaryResult<(Walk, File)> {
    let path = DosPath::parse(value)?;
    let (leaf, parents) = path.parts.split_last().ok_or(BAD_PATH)?;
    let mut walk = Walk::new(&path)?;
    for part in parents { walk.descend(part)?; }
    let file = match role {
        TunnelPathKind::Host => {
            let file = open_component(walk.current(), leaf, false)?;
            metadata_with_links(&file, EntryKind::File, true, true)?;
            if final_name(&file)? != walk.child_name(leaf) { return Err(UNSAFE); }
            file
        }
        TunnelPathKind::Client => walk.open_child(leaf, EntryKind::File, 0)?,
        TunnelPathKind::ReadFolder => walk.open_child_shared(leaf, EntryKind::Directory, 0,
            FILE_SHARE_READ | FILE_SHARE_WRITE)?,
    };
    Ok((walk, file))
}

pub(crate) fn same_tunnel_file(first: &File, second: &File) -> BoundaryResult<bool> {
    Ok(identity(first)? == identity(second)?)
}

struct Root {
    path: DosPath,
    id: Identity,
    volume: String,
}

impl Root {
    fn overlaps(&self, other: &Self) -> bool {
        if self.id == other.id {
            return true;
        }
        // Walk already verifies the normalized long name of every component.
        // Compare those paths on the same volume even if drive letters differ.
        self.volume.eq_ignore_ascii_case(&other.volume)
            && (self.path.parts.starts_with(&other.path.parts)
                || other.path.parts.starts_with(&self.path.parts))
    }
}

pub struct ReadRoots(Vec<Root>);

/// Explicit full-access roots for protected operation preflight.
/// Read access and preview availability confer no command access.
pub struct FullAccessRoots(ReadRoots);

pub type CommandRoots = FullAccessRoots;

impl FullAccessRoots {
    pub fn from_paths(full: &[String], read_only: &[String]) -> BoundaryResult<Self> {
        if full.len().saturating_add(read_only.len()) > MAX_ROOTS {
            return Err("Expected up to 16 allowed directories.");
        }
        let roots = |paths: &[String]| {
            ReadRoots::from_args(paths.iter().flat_map(|path| ["--read-root".to_owned(), path.clone()]))
        };
        let full = roots(full)?;
        let read_only = roots(read_only)?;
        if full.0.iter().any(|root| read_only.0.iter().any(|other| root.overlaps(other)))
        {
            return Err("Full and read-only directories overlap.");
        }
        Ok(Self(full))
    }

    pub(crate) fn check_cwd(&self, path: &str) -> BoundaryResult<()> {
        self.0.open_target(path, EntryKind::Directory)
            .map(|_| ())
            .map_err(|_| "FullScopeRequired")
    }

    pub(crate) fn open_cwd(&self, path: &str) -> BoundaryResult<Vec<File>> {
        let (mut walk, directory) = self.0.open_target(path, EntryKind::Directory)
            .map_err(|_| "FullScopeRequired")?;
        walk.parents.push(directory);
        Ok(walk.parents)
    }
}

impl ReadRoots {
    pub fn load_task_presets(&self, path: &str) -> BoundaryResult<Vec<crate::task_presets::TaskPreset>> {
        const REFUSED: &str = "Invalid or inaccessible task preset file.";
        let (bytes, _, _) = self.with_checked_file(
            path, crate::task_presets::MAX_BYTES, REFUSED, read_all,
        ).map_err(|_| REFUSED)?;
        crate::task_presets::parse(&bytes)
    }

    pub fn from_args(args: impl IntoIterator<Item = String>) -> BoundaryResult<Self> {
        let mut args = args.into_iter();
        let mut roots: Vec<Root> = Vec::new();
        while let Some(option) = args.next() {
            if option != "--read-root" || roots.len() == MAX_ROOTS {
                return Err("Expected up to 16 --read-root <absolute-directory> options.");
            }
            let path = DosPath::parse(&args.next().ok_or("Missing --read-root directory.")?)?;
            check_root(&path).map_err(|_| "Requested root failed startup policy.")?;
            if roots.iter().any(|root| root.path == path) {
                return Err("Duplicate --read-root directory.");
            }
            let mut walk = Walk::new(&path)?;
            for component in &path.parts {
                walk.descend(component)?;
            }
            roots.push(Root { id: identity(walk.current()).map_err(|_| "Requested root identity unavailable.")?, volume: walk.volume, path });
        }
        Ok(Self(roots))
    }

    pub fn has_overlapping_roots(&self) -> bool {
        self.0.iter().enumerate().any(|(i, root)| self.0[..i].iter().any(|other| root.overlaps(other)))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn read_text(&self, path: &str, max_bytes: usize) -> BoundaryResult<serde_json::Value> {
        if !(1..=MAX_READ_BYTES).contains(&max_bytes) {
            return Err("max_bytes must be an integer from 1 to 65536.");
        }
        let (data, _, _) = self.with_checked_file(path, max_bytes, "The file exceeds max_bytes.", read_all)?;
        let content = std::str::from_utf8(&data).map_err(|_| "UTF-8 text required.")?;
        Ok(serde_json::json!({
            "content": content,
            "bytes": data.len(),
            "sha256": hex_digest(&Sha256::digest(&data))
        }))
    }

    pub fn read_page(&self, path: &str, offset: usize, max_bytes: usize)
        -> BoundaryResult<serde_json::Value>
    {
        if offset > MAX_PAGED_BYTES || !(1..=MAX_READ_BYTES).contains(&max_bytes) {
            return Err("Invalid page bounds.");
        }
        let (data, _, _) = self.with_checked_file(
            path, MAX_PAGED_BYTES, "The file exceeds the 4 MiB page limit.", read_all,
        )?;
        let text = std::str::from_utf8(&data).map_err(|_| "UTF-8 text required.")?;
        if offset > data.len() {
            return Err("Page offset exceeds file size.");
        }
        if !text.is_char_boundary(offset) {
            return Err("Page offset splits a UTF-8 character.");
        }
        let mut end = (offset + max_bytes).min(data.len());
        while end > offset && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == offset && offset < data.len() {
            return Err("Page too short for a UTF-8 character.");
        }
        Ok(serde_json::json!({
            "content": &text[offset..end],
            "offset": offset,
            "next_offset": end,
            "total_bytes": data.len(),
            "sha256": hex_digest(&Sha256::digest(&data)),
            "truncated": end < data.len()
        }))
    }

    pub fn sha256_file(&self, path: &str) -> BoundaryResult<serde_json::Value> {
        let (digest, size, ticks) = self.with_checked_file(
            path, MAX_HASH_BYTES, "The file exceeds the 512 MiB hash limit.", hash_stream,
        )?;
        let modified_ns = epoch_ns(ticks)?;
        Ok(serde_json::json!({
            "sha256": digest,
            "size_bytes": size,
            "modified_ns": modified_ns
        }))
    }

    pub fn read_lines(&self, path: &str, start_line: usize, max_lines: usize)
        -> BoundaryResult<serde_json::Value>
    {
        if !(1..=1_000_000).contains(&start_line) || !(1..=100).contains(&max_lines) {
            return Err("Invalid line page bounds.");
        }
        let (data, _, _) = self.with_checked_file(
            path, MAX_PAGED_BYTES, "The file exceeds the 4 MiB line limit.", read_all,
        )?;
        let text = std::str::from_utf8(&data).map_err(|_| "UTF-8 text required.")?;
        let mut lines = Vec::with_capacity(max_lines);
        let mut total_lines = 0;
        let mut budget = 16384;
        let mut full = false;
        for line in lines_with_endings(text) {
            total_lines += 1;
            if total_lines < start_line || full {
                continue;
            }
            if line.len() > budget {
                if lines.is_empty() {
                    return Err("Line exceeds the result budget; use byte paging.");
                }
                full = true;
                continue;
            }
            budget -= line.len();
            lines.push(serde_json::json!({"line": total_lines, "text": line}));
            full = lines.len() == max_lines;
        }
        if start_line > total_lines + 1 {
            return Err("Line page starts beyond EOF.");
        }
        let next_line = start_line + lines.len();
        Ok(serde_json::json!({
            "lines": lines,
            "start_line": start_line,
            "next_line": next_line,
            "total_lines": total_lines,
            "sha256": hex_digest(&Sha256::digest(&data)),
            "truncated": next_line <= total_lines
        }))
    }

    pub fn read_many(&self, paths: &[String], limit: usize) -> BoundaryResult<serde_json::Value> {
        let mut unique = std::collections::HashSet::new();
        if !(1..=8).contains(&paths.len()) || !(1..=8192).contains(&limit)
            || paths.iter().any(|path| path.is_empty() || !unique.insert(path))
        {
            return Err("Invalid batch read bounds.");
        }
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let mut item = self.read_text(path, limit)?;
            item["path"] = serde_json::json!(path);
            files.push(item);
        }
        Ok(serde_json::json!({"count": files.len(), "files": files}))
    }

    pub fn read_chunk(&self, path: &str, offset: i64, limit: usize)
        -> BoundaryResult<serde_json::Value>
    {
        const MAX_STREAM: i64 = 256 * 1024 * 1024;
        if !(-1..=MAX_STREAM).contains(&offset) || !(4..=MAX_READ_BYTES).contains(&limit) {
            return Err("Invalid chunk bounds.");
        }
        let (walk, mut file) = self.open_target(path, EntryKind::File)?;
        let before_id = identity(&file)?;
        let before = stamp(&file)?;
        let total = before.0;
        if total > MAX_STREAM as u64 {
            return Err("The file exceeds the 256 MiB chunk source limit.");
        }
        let mut start = if offset == -1 { total.saturating_sub(limit as u64) } else { offset as u64 };
        if start > total {
            return Err("Chunk cursor exceeds EOF.");
        }
        let length = limit.min((total - start) as usize);
        let mut bytes = vec![0; length];
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(start)).map_err(|_| RACE)?;
        file.read_exact(&mut bytes).map_err(|_| RACE)?;
        let after = stamp(&file)?;
        if before != after || before_id != identity(&file)? || final_name(&file)? != walk.name {
            return Err(RACE);
        }
        let mut data = bytes.as_slice();
        let is_continuation = |byte: u8| byte & 0xc0 == 0x80;
        if start > 0 {
            if offset == -1 {
                let skip = data.iter().take_while(|&&byte| is_continuation(byte)).count();
                data = &data[skip..];
                start += skip as u64;
            } else if data.first().copied().is_some_and(is_continuation) {
                return Err("Chunk cursor splits a UTF-8 character.");
            }
        }
        let result = match std::str::from_utf8(data) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && start + (data.len() as u64) < total => {
                std::str::from_utf8(&data[..error.valid_up_to()]).map_err(|_| "Invalid UTF-8 chunk.")?
            }
            Err(_) => return Err("Invalid UTF-8 chunk."),
        };
        if result.is_empty() && start < total {
            return Err("No whole UTF-8 character in the chunk.");
        }
        let next = start + result.len() as u64;
        Ok(serde_json::json!({
            "content": result, "start_offset": start, "next_offset": next, "total_bytes": total,
            "truncated": next < total, "prefix_skipped": start > 0, "modified_ns": epoch_ns(after.1)?
        }))
    }

    pub fn path_info(&self, path: &str) -> BoundaryResult<serde_json::Value> {
        let (walk, mut entry) = self.open_target(path, EntryKind::Either)?;
        let initial_id = identity(&entry)?;
        let before = metadata(&entry, EntryKind::Either, true)?;
        let directory = before.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let kind = if directory { EntryKind::Directory } else { EntryKind::File };
        let (size, modified) = info_stamp(&before);
        let digest = if !directory && size <= MAX_PAGED_BYTES as u64 {
            let mut input = (&mut entry).take((MAX_PAGED_BYTES + 1) as u64);
            let (digest, count) = hash_stream(&mut input, size as usize)?;
            if count as u64 != size {
                return Err(RACE);
            }
            Some(digest)
        } else {
            None
        };
        let after = metadata(&entry, kind, true)?;
        if initial_id != identity(&entry)? || info_stamp(&after) != (size, modified)
            || final_name(&entry)? != walk.name
        {
            return Err(RACE);
        }
        Ok(serde_json::json!({
            "type": if directory { "directory" } else { "file" },
            "size_bytes": (!directory).then_some(size),
            "modified_ns": epoch_ns(modified)?,
            "sha256": digest
        }))
    }

    fn open_target(&self, value: &str, kind: EntryKind) -> BoundaryResult<(Walk, File)> {
        let path = DosPath::parse(value)?;
        self.open_parsed_target(&path, kind, FILE_SHARE_READ, |walk, leaf| walk.open(leaf, kind))
    }

    fn open_parsed_target(
        &self, path: &DosPath, kind: EntryKind, directory_share: u32,
        open: impl FnOnce(&mut Walk, &str) -> BoundaryResult<File>,
    ) -> BoundaryResult<(Walk, File)> {
        if path.parts.iter().any(|name| denied_name(name)) {
            return Err(DENIED);
        }
        let root = self.0.iter().filter(|root| {
            path.within(&root.path)
                && (kind != EntryKind::File || path.parts.len() > root.path.parts.len())
        }).max_by_key(|root| root.path.parts.len()).ok_or(DENIED)?;
        let (leaf, parents) = path.parts.split_last().ok_or(DENIED)?;
        let mut walk = Walk::new(path)?;
        if walk.volume != root.volume {
            return Err(RACE);
        }
        for (index, part) in parents.iter().enumerate() {
            walk.descend_shared(part, directory_share)?;
            if index + 1 == root.path.parts.len() && identity(walk.current())? != root.id {
                return Err(RACE);
            }
        }
        let file = open(&mut walk, leaf)?;
        if path.parts.len() == root.path.parts.len() && identity(&file)? != root.id {
            return Err(RACE);
        }
        Ok((walk, file))
    }

    // Anchored directory/file handles remain alive across this bounded read
    // and the consistency checks. No operation may reopen via a path.
    fn with_checked_file<T>(
        &self, path: &str, limit: usize, over_limit: &'static str,
        read: impl FnOnce(&mut dyn Read, usize) -> BoundaryResult<(T, usize)>,
    ) -> BoundaryResult<(T, u64, u64)> {
        let (walk, file) = self.open_target(path, EntryKind::File)?;
        Self::read_opened(walk, file, limit, over_limit, read)
    }

    fn read_opened<T>(
        walk: Walk, file: File, limit: usize, over_limit: &'static str,
        read: impl FnOnce(&mut dyn Read, usize) -> BoundaryResult<(T, usize)>,
    ) -> BoundaryResult<(T, u64, u64)> {
        Self::read_pinned_file(&walk.name, &file, limit, over_limit, read)
    }

    fn read_pinned_file<T>(
        expected_name: &str, file: &File, limit: usize, over_limit: &'static str,
        read: impl FnOnce(&mut dyn Read, usize) -> BoundaryResult<(T, usize)>,
    ) -> BoundaryResult<(T, u64, u64)> {
        Self::read_pinned_file_with_links(expected_name, file, limit, over_limit, 1, read)
    }

    fn read_pinned_file_with_links<T>(
        expected_name: &str, mut file: &File, limit: usize, over_limit: &'static str,
        expected_links: u32,
        read: impl FnOnce(&mut dyn Read, usize) -> BoundaryResult<(T, usize)>,
    ) -> BoundaryResult<(T, u64, u64)> {
        let allow_hardlinks = expected_links > 1;
        let before_id = identity(file)?;
        let before_info = metadata_with_links(file, EntryKind::File, true, allow_hardlinks)?;
        if before_info.nNumberOfLinks != expected_links {
            return Err(RACE);
        }
        let before = info_stamp(&before_info);
        if before.0 > limit as u64 {
            return Err(over_limit);
        }
        let mut stream = (&mut file).take((limit + 1) as u64);
        let (result, len) = read(&mut stream, before.0 as usize)?;
        let after_info = metadata_with_links(file, EntryKind::File, true, allow_hardlinks)?;
        let after = info_stamp(&after_info);
        if before != after || before_info.nNumberOfLinks != after_info.nNumberOfLinks
            || before_id != identity(file)? || after.0 != len as u64
            || len > limit || final_name(file)? != expected_name
        {
            return Err(RACE);
        }
        Ok((result, after.0, after.1))
    }
}

fn read_all(stream: &mut dyn Read, expected: usize) -> BoundaryResult<(Vec<u8>, usize)> {
    let mut data = Vec::with_capacity(expected);
    let len = stream.read_to_end(&mut data).map_err(|_| RACE)?;
    Ok((data, len))
}

// Python splitlines(keepends=True), keeping CRLF together and no final phantom line.
// Scanning borrows slices and only the selected lines are collected.
fn line_separator(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e'
        | '\u{0085}' | '\u{2028}' | '\u{2029}')
}

fn lines_with_endings(text: &str) -> impl Iterator<Item = &str> {
    let mut chars = text.char_indices().peekable();
    let mut start = 0;
    std::iter::from_fn(move || {
        while let Some((offset, ch)) = chars.next() {
            if line_separator(ch) {
                let mut end = offset + ch.len_utf8();
                if ch == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
                    chars.next();
                    end += 1;
                }
                let line = &text[start..end];
                start = end;
                return Some(line);
            }
        }
        if start == text.len() {
            return None;
        }
        let line = &text[start..];
        start = text.len();
        Some(line)
    })
}

fn hash_stream(stream: &mut dyn Read, _expected: usize) -> BoundaryResult<(String, usize)> {
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut length = 0;
    loop {
        let n = stream.read(&mut buffer).map_err(|_| RACE)?;
        if n == 0 {
            return Ok((hex_digest(&digest.finalize()), length));
        }
        digest.update(&buffer[..n]);
        length += n;
    }
}

pub(crate) fn hex_digest(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    digest.iter()
        .flat_map(|byte| [char::from(HEX[(byte >> 4) as usize]), char::from(HEX[(byte & 15) as usize])])
        .collect()
}

fn epoch_ns(ticks: u64) -> BoundaryResult<i64> {
    let ns = (i128::from(ticks) - 116_444_736_000_000_000) * 100;
    i64::try_from(ns).map_err(|_| "File timestamp is outside the supported range.")
}

fn stamp(file: &File) -> BoundaryResult<(u64, u64)> {
    Ok(info_stamp(&metadata(file, EntryKind::File, true)?))
}

fn info_stamp(info: &BY_HANDLE_FILE_INFORMATION) -> (u64, u64) {
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    let modified = info.ftLastWriteTime;
    let time = (u64::from(modified.dwHighDateTime) << 32) | u64::from(modified.dwLowDateTime);
    (size, time)
}


#[cfg(test)]
mod command_root_tests {
    use super::*;

    #[test]

    fn command_receipts_shared_path_policy_refuses_leaf_and_private_directory() {
        for name in ["soracommanderrust", "SoraCommanderRust", "COMMAND-RECEIPTS-V1.JSON",
            "command-receipts-v1.json", ".sora-session-synthetic.tmp"]
        {
            assert!(denied_name(name),"{name}");
        }
        assert!(!denied_name("SoraCommander-Rust"));
    }

    #[test]

    fn command_receipts_shared_routes_hide_synthetic_file_and_siblings() {
        use crate::broker_runner::tests::fixture;
        let directory=fixture();
        let visible=directory.join("visible.txt");
        let store=directory.join("SoraCommanderRust");
        let receipt=directory.join("COMMAND-RECEIPTS-V1.JSON");
        let nested=store.join("nested.txt");
        std::fs::create_dir(&store).unwrap();
        for path in [&visible,&receipt,&nested] {
            std::fs::write(path,"receipt-synthetic-test-marker").unwrap();
        }
        let path=directory.to_str().unwrap();
        let roots=ReadRoots::from_args(["--read-root".to_owned(),path.to_owned()]).unwrap();
        for protected in [&receipt,&nested] {
            let p=protected.to_str().unwrap();
            assert_eq!(roots.read_text(p,1024).unwrap_err(),DENIED);
            assert_eq!(roots.read_lines(p,1,1).unwrap_err(),DENIED);
            assert_eq!(roots.read_page(p,0,1024).unwrap_err(),DENIED);
            assert_eq!(roots.read_chunk(p,0,1024).unwrap_err(),DENIED);
            assert_eq!(roots.sha256_file(p).unwrap_err(),DENIED);
            assert_eq!(roots.path_info(p).unwrap_err(),DENIED);
            assert!(roots.read_image(p).is_err());
        }
        for result in [
            roots.list_folder(path,10,2).unwrap(),
            roots.list_folder_page(path,0,10).unwrap(),
            roots.find_files(path,"receipt",10,2).unwrap(),
            roots.search_code(path,"receipt-synthetic-test-marker",10,2).unwrap(),
        ] {
            let json=serde_json::to_string(&result).unwrap().to_ascii_lowercase();
            assert!(!json.contains("command-receipts") && !json.contains("soracommanderrust")
                && !json.contains("nested.txt"));
        }
        assert!(roots.read_text(visible.to_str().unwrap(),1024).is_ok());
        drop(roots);
        for file in [&visible,&receipt,&nested] { std::fs::remove_file(file).unwrap(); }
        std::fs::remove_dir(&store).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn overlap_uses_volume_and_components_across_drive_letters() {
        let root = |path, volume: &str, id| Root {
            path: DosPath::parse(path).unwrap(),
            volume: volume.to_owned(),
            id: Identity(1, [id; 16]),
        };
        let parent = root(r"D:\Synthetic\Projects", "volume-a", 1);
        let child = root(r"X:\Synthetic\Projects\Nested", "VOLUME-A", 2);
        let sibling = root(r"X:\Synthetic\Projects-other", "volume-a", 3);
        let different_volume = root(r"X:\Synthetic\Projects\Nested", "volume-b", 4);
        assert!(parent.overlaps(&child));
        assert!(child.overlaps(&parent));
        assert!(!parent.overlaps(&sibling));
        assert!(!parent.overlaps(&different_volume));
    }
}
