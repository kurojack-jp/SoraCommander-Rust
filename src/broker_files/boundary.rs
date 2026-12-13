//! Anchored operations for the Broker. Ordinary readers keep their existing shares.
use std::{io::{Seek, Write}, mem::{offset_of, size_of}, ptr::null_mut};

use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_RENAME_INFORMATION,
        FileRenameInformation, NtSetInformationFile,
    },
    Win32::{
        Foundation::{GENERIC_WRITE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE},
        Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        Storage::FileSystem::{FILE_ATTRIBUTE_READONLY, FILE_DISPOSITION_INFO, FileDispositionInfo,
            READ_CONTROL, SetFileInformationByHandle},
    },
};

use super::{
    BAD_PATH, BoundaryResult, COMPONENT_NOT_FOUND, ComponentOpen, DENIED, DosPath, EntryKind,
    FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT, FILE_READ_DATA, FILE_SHARE_READ,
    FILE_SHARE_WRITE, DELETE, File, FullAccessRoots, HANDLE, IO_STATUS_BLOCK,
    Identity, MAX_READ_BYTES, RACE, ReadRoots, Walk, component_handle, denied_name, hash_stream,
    hex_digest, identity, info_stamp, metadata, open_component_with_attributes, raw, read_all,
};

#[path = "acl.rs"]
mod acl;

const PARENT_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
const MAX_LEAF_UNITS: usize = 255;

pub(crate) struct WritePath(DosPath);

impl WritePath {
    pub(crate) fn parse(value: &str) -> BoundaryResult<Self> {
        if value.chars().count() > 1024 || value.chars().any(char::is_control) {
            return Err(BAD_PATH);
        }
        let path = DosPath::parse(value)?;
        if path.parts.is_empty() || path.parts.iter().any(|part| denied_name(part)) {
            return Err(DENIED);
        }
        Ok(Self(path))
    }

    pub(crate) fn within(&self, other: &Self) -> bool {
        self.0.folded().within(&other.0.folded())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint(Identity, (u64, u64));

fn fingerprint(file: &File, kind: EntryKind) -> BoundaryResult<Fingerprint> {
    Ok(Fingerprint(identity(file)?, info_stamp(&metadata(file, kind, true)?)))
}

fn require_absent(parent: &Walk, leaf: &str) -> BoundaryResult<()> {
    match open_component_with_attributes(parent.current(), leaf, false, OBJ_CASE_INSENSITIVE) {
        Err(COMPONENT_NOT_FOUND) => Ok(()),
        // An inaccessible entry, a link and mismatched case all prevent a create.
        _ => Err(RACE),
    }
}

pub(crate) struct HeldTarget {
    parent: Walk,
    leaf: String,
}

pub(crate) struct HeldSource {
    parent: Walk,
    leaf: String,
    file: File,
}

pub(crate) enum Rename { Verified, RefusedInPlace, Uncertain }

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TextVersion {
    parent: Identity,
    file: Fingerprint,
}

#[cfg(test)]
impl TextVersion {
    pub(crate) fn same_file(&self, other: &Self) -> bool { self.file.0 == other.file.0 }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TextSnapshot<T> {
    pub(crate) version: T,
    pub(crate) content: String,
}

pub(crate) struct TextReplacement<'a> {
    pub(crate) content: &'a [u8],
    pub(crate) old_sha256: &'a str,
    pub(crate) new_sha256: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplaceFailure { NotStarted, OutcomeUnknown, VerificationFailed }

impl FullAccessRoots {
    pub(crate) fn absent_file_target(&self, path: &WritePath) -> BoundaryResult<(HeldTarget, Fingerprint)> {
        let mut parent_path = path.0.clone();
        let leaf = parent_path.parts.pop().ok_or(BAD_PATH)?;
        let (mut parent, directory) = self.0.open_parsed_target(
            &parent_path, EntryKind::Directory, PARENT_SHARE, |walk, leaf| {
                let directory = walk.open_child_shared(leaf, EntryKind::Directory, 0, PARENT_SHARE)?;
                walk.name = walk.child_name(leaf);
                Ok(directory)
            },
        )?;
        let expected = fingerprint(&directory, EntryKind::Directory)?;
        parent.parents.push(directory);
        require_absent(&parent, &leaf)?;
        Ok((HeldTarget { parent, leaf }, expected))
    }

    pub(crate) fn inspect_move_source(&self, path: &WritePath) -> BoundaryResult<Fingerprint> {
        let (_parent, file) = self.0.open_parsed_target(
            &path.0, EntryKind::File, PARENT_SHARE, |walk, leaf| {
                walk.open_child_shared(leaf, EntryKind::File, 0, FILE_SHARE_READ)
            },
        )?;
        fingerprint(&file, EntryKind::File)
    }

    pub(crate) fn hold_move_source(&self, path: &WritePath) -> BoundaryResult<(HeldSource, Fingerprint)> {
        let (parent, file) = self.0.open_parsed_target(
            &path.0, EntryKind::File, PARENT_SHARE, |walk, leaf| {
                let file = component_handle(walk.current(), leaf, 0, ComponentOpen {
                    access: FILE_READ_DATA | DELETE, share: 0, disposition: FILE_OPEN,
                    options: FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
                })?;
                walk.verify_child(&file, leaf, EntryKind::File)?;
                Ok(file)
            },
        )?;
        let leaf = path.0.parts.last().ok_or(BAD_PATH)?.clone();
        let expected = fingerprint(&file, EntryKind::File)?;
        Ok((HeldSource { parent, leaf, file }, expected))
    }

    fn open_text_target(&self, path: &WritePath) -> BoundaryResult<(HeldTarget, File)> {
        let (parent, file) = self.0.open_parsed_target(
            &path.0, EntryKind::File, PARENT_SHARE, |walk, leaf| open_text_file(walk, leaf, 0),
        )?;
        let leaf = path.0.parts.last().ok_or(BAD_PATH)?.clone();
        Ok((HeldTarget { parent, leaf }, file))
    }

    pub(crate) fn snapshot_text(&self, path: &WritePath) -> BoundaryResult<TextSnapshot<TextVersion>> {
        let (target, file) = self.open_text_target(path)?;
        let version = target.text_version(&file)?;
        let (bytes, _, _) = ReadRoots::read_pinned_file(
            &target.parent.child_name(&target.leaf), &file, MAX_READ_BYTES, RACE, read_all,
        )?;
        Ok(TextSnapshot { version, content: String::from_utf8(bytes).map_err(|_| RACE)? })
    }

    pub(crate) fn replace_text(
        &self, path: &WritePath, reviewed: &TextVersion, replacement: &TextReplacement<'_>,
        still_current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure> {
        let (target, original) = self.open_text_target(path).map_err(|_| ReplaceFailure::NotStarted)?;
        target.verify_text(&original, reviewed, replacement.old_sha256).map_err(|_| ReplaceFailure::NotStarted)?;
        drop(original);
        target.replace_text(reviewed, replacement, still_current)
    }
}

fn open_text_file(parent: &Walk, leaf: &str, access: u32) -> BoundaryResult<File> {
    let file = component_handle(parent.current(), leaf, OBJ_DONT_REPARSE, ComponentOpen {
        access: FILE_READ_DATA | access, share: FILE_SHARE_READ, disposition: FILE_OPEN,
        options: FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
    })?;
    parent.verify_child(&file, leaf, EntryKind::File)?;
    Ok(file)
}

impl HeldTarget {
    pub(crate) fn create_directory(&self) -> BoundaryResult<()> {
        let directory = self.create(0, FILE_DIRECTORY_FILE)?;
        self.parent.verify_child(&directory, &self.leaf, EntryKind::Directory)
    }

    pub(crate) fn create_file(&self, content: &[u8], sha256: &str) -> BoundaryResult<()> {
        let mut file = self.create(GENERIC_WRITE, FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL)?;
        self.parent.verify_child(&file, &self.leaf, EntryKind::File)?;
        let created = identity(&file)?;
        file.write_all(content).and_then(|()| file.sync_all()).map_err(|_| RACE)?;
        drop(file);
        let reopened = self.parent.open_child_shared(&self.leaf, EntryKind::File, 0, FILE_SHARE_READ)?;
        if identity(&reopened)? != created {
            return Err(RACE);
        }
        let (digest, len, _) = ReadRoots::read_pinned_file(
            &self.parent.child_name(&self.leaf), &reopened, MAX_READ_BYTES, RACE, hash_stream,
        )?;
        if digest != sha256 || len != content.len() as u64 {
            return Err(RACE);
        }
        Ok(())
    }

    fn create(&self, access: u32, options: u32) -> BoundaryResult<File> {
        // The checked parent and single leaf do not rely on a DOS drive lookup.
        // Refuse reparsing even for a directory create, whose options cannot
        // combine FILE_DIRECTORY_FILE with FILE_OPEN_REPARSE_POINT.
        component_handle(
            self.parent.current(), &self.leaf, OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            ComponentOpen { access, share: 0, disposition: FILE_CREATE, options },
        )
    }

    pub(crate) fn move_file(&self, source: HeldSource, expected: &Fingerprint) -> Rename {
        let HeldSource { parent, leaf, file } = source;
        let status = RenameInformation::new(self, false).execute(&file);
        drop(file);
        if status < 0 {
            let original = parent.open_child_shared(&leaf, EntryKind::File, 0, FILE_SHARE_READ)
                .and_then(|file| fingerprint(&file, EntryKind::File));
            return if original.as_ref() == Ok(expected) { Rename::RefusedInPlace } else { Rename::Uncertain };
        }
        if status != 0 {
            return Rename::Uncertain;
        }
        let Ok(moved) = self.parent.open_child_shared(&self.leaf, EntryKind::File, 0, FILE_SHARE_READ) else {
            return Rename::Uncertain;
        };
        if fingerprint(&moved, EntryKind::File).as_ref() == Ok(expected) && require_absent(&parent, &leaf).is_ok() {
            Rename::Verified
        } else {
            Rename::Uncertain
        }
    }

    fn text_version(&self, file: &File) -> BoundaryResult<TextVersion> {
        let info = metadata(file, EntryKind::File, true)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_READONLY != 0 {
            return Err(DENIED);
        }
        Ok(TextVersion {
            parent: identity(self.parent.current())?,
            file: Fingerprint(identity(file)?, info_stamp(&info)),
        })
    }

    fn verify_text(&self, file: &File, expected: &TextVersion, sha256: &str) -> BoundaryResult<()> {
        if &self.text_version(file)? != expected || self.hash_text(file)?.0 != sha256 {
            return Err(RACE);
        }
        Ok(())
    }

    fn hash_text(&self, file: &File) -> BoundaryResult<(String, u64, u64)> {
        ReadRoots::read_pinned_file(
            &self.parent.child_name(&self.leaf), file, MAX_READ_BYTES, RACE, hash_stream,
        )
    }

    fn stage_text(&self, replacement: &TextReplacement<'_>) -> BoundaryResult<(StagedFile, Identity)> {
        if replacement.content.len() > MAX_READ_BYTES {
            return Err(RACE);
        }
        let mut nonce = [0u8; 16];
        // SAFETY: the system RNG writes only within the supplied live buffer.
        let status = unsafe {
            BCryptGenRandom(null_mut(), nonce.as_mut_ptr(), nonce.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
        };
        if status != 0 {
            return Err(RACE);
        }
        let leaf = format!(".sora-next-{}.tmp", hex_digest(&nonce));
        let file = component_handle(self.parent.current(), &leaf, OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            ComponentOpen { access: GENERIC_WRITE | FILE_READ_DATA | DELETE, share: 0,
                disposition: FILE_CREATE, options: FILE_NON_DIRECTORY_FILE | FILE_OPEN_NO_RECALL })?;
        let mut staged = StagedFile { file, leaf, cleanup: true };
        self.parent.verify_child(&staged.file, &staged.leaf, EntryKind::File)?;
        let id = identity(&staged.file)?;
        staged.file.write_all(replacement.content).and_then(|()| staged.file.sync_all())
            .and_then(|()| staged.file.rewind()).map_err(|_| RACE)?;
        let (digest, bytes, _) = ReadRoots::read_pinned_file(
            &self.parent.child_name(&staged.leaf), &staged.file, MAX_READ_BYTES, RACE, hash_stream,
        )?;
        if digest != replacement.new_sha256 || bytes != replacement.content.len() as u64 {
            return Err(RACE);
        }
        Ok((staged, id))
    }

    fn replace_text(
        &self, reviewed: &TextVersion, replacement: &TextReplacement<'_>, still_current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure> {
        let (mut staged, id) = self.stage_text(replacement).map_err(|_| ReplaceFailure::NotStarted)?;
        if !still_current() {
            return Err(ReplaceFailure::NotStarted);
        }
        let request = RenameInformation::new(self, true);
        let destination = open_text_file(&self.parent, &self.leaf, READ_CONTROL)
            .map_err(|_| ReplaceFailure::NotStarted)?;
        self.verify_text(&destination, reviewed, replacement.old_sha256).map_err(|_| ReplaceFailure::NotStarted)?;
        acl::require_inherited(&destination)?;
        if !still_current() {
            return Err(ReplaceFailure::NotStarted);
        }

        // FileRenameInformation requires the existing destination closed. The
        // parent and staged file stay held across this cooperative check/replace.
        staged.cleanup = false;
        drop(destination);
        let status = request.execute(&staged.file);
        if status != 0 {
            // The held handle may now name the target. Delete only a verified stage.
            staged.cleanup = self.parent.verify_child(&staged.file, &staged.leaf, EntryKind::File).is_ok()
                && identity(&staged.file).is_ok_and(|current| current == id);
            return Err(ReplaceFailure::OutcomeUnknown);
        }
        drop(staged);
        let verified = open_text_file(&self.parent, &self.leaf, 0).and_then(|file| {
            if identity(&file)? != id || self.hash_text(&file)?.0 != replacement.new_sha256 {
                return Err(RACE);
            }
            Ok(())
        });
        verified.map_err(|_| ReplaceFailure::VerificationFailed)
    }
}

struct StagedFile {
    file: File,
    leaf: String,
    cleanup: bool,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.cleanup {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: only the DELETE-capable handle from this exclusive create
            // is marked for deletion. No path lookup or handle reopen is used.
            unsafe {
                SetFileInformationByHandle(raw(&self.file), FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32);
            }
        }
    }
}

#[repr(C)]
struct RenameInformation {
    replace: u32,
    root_directory: HANDLE,
    name_length: u32,
    name: [u16; MAX_LEAF_UNITS],
}

impl RenameInformation {
    fn new(target: &HeldTarget, replace: bool) -> Self {
        let mut request = Self {
            replace: u32::from(replace), root_directory: raw(target.parent.current()),
            name_length: 0, name: [0; MAX_LEAF_UNITS],
        };
        // DosPath has already proved that the leaf fits and is nonempty.
        for (index, unit) in target.leaf.encode_utf16().enumerate() {
            request.name[index] = unit;
            request.name_length += 2;
        }
        request
    }

    fn execute(&self, file: &File) -> i32 {
        let mut io = IO_STATUS_BLOCK::default();
        const NAME_OFFSET: usize = offset_of!(RenameInformation, name);
        const { assert!(NAME_OFFSET == offset_of!(FILE_RENAME_INFORMATION, FileName)); }
        // SAFETY: the caller keeps the request's parent and DELETE-capable file
        // open. The aligned request and bounded single leaf last for the call.
        unsafe {
            NtSetInformationFile(raw(file), &mut io, (self as *const Self).cast(),
                NAME_OFFSET as u32 + self.name_length, FileRenameInformation)
        }
    }
}
