use super::{Descriptor, leaf::open_plain_directory};
use crate::{read_files::Walk, windows_broker_identity::token_user};
use std::{
    ffi::OsStr,
    fmt,
    fs::{File, OpenOptions},
    mem::size_of,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    slice,
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
            FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile},
    },
    Win32::{
        Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE, STATUS_OBJECT_NAME_COLLISION,
            STATUS_OBJECT_NAME_NOT_FOUND, UNICODE_STRING, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE},
        Security::{ACL, ACE_HEADER, DACL_SECURITY_INFORMATION, GetLengthSid, INHERITED_ACE,
            GetSecurityDescriptorControl, GetSecurityDescriptorLength, SE_DACL_PRESENT,
            SE_DACL_PROTECTED, SE_SELF_RELATIVE, TOKEN_QUERY,
            Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT}},
        Storage::FileSystem::{FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_TRAVERSE, FileAttributeTagInfo, GetFileInformationByHandleEx,
            READ_CONTROL, SYNCHRONIZE},
        System::{IO::IO_STATUS_BLOCK, SystemServices::ACCESS_ALLOWED_ACE_TYPE,
            Threading::{GetCurrentProcess, OpenProcessToken}},
    },
};

const CHILD: &str = "SoraCommanderRust";
const SYSTEM_SID: &str = "S-1-5-18";
const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
const PIN_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    InvalidLocation,
    InvalidDirectory,
    Missing,
    Identity,
    InvalidAcl,
    AclUnavailable(u32),
    System(u32),
    NtStatus(i32),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLocation => "Owner storage location invalid",
            Self::InvalidDirectory => "Owner storage is not an ordinary directory",
            Self::Missing => "Owner storage directory missing",
            Self::Identity => "Owner storage identity unavailable",
            Self::InvalidAcl => "Owner ACL invalid: the Owner storage folder",
            Self::AclUnavailable(_) => "Owner ACL unavailable: the Owner storage folder",
            Self::System(_) | Self::NtStatus(_) => "Owner storage unavailable",
        })
    }
}

impl std::error::Error for StorageError {}

/// The caller supplies the local startup environment's LOCALAPPDATA value.
pub fn ensure_owner_storage(parent: impl AsRef<Path>) -> Result<PathBuf, StorageError> {
    let parent = parent.as_ref();
    let parents = pin_parents(parent)?;
    let root = parents.last().ok_or(StorageError::InvalidLocation)?;
    let child = OsStr::new(CHILD);
    let sid = process_sid()?;
    ensure_private_child(root, child, &sid)?;
    Ok(parent.join(child))
}

pub(crate) fn ensure_private_child(root: &File, child: &OsStr, sid: &str) -> Result<File, StorageError> {
    let directory = match open_relative(root, child, READ_CONTROL | FILE_TRAVERSE, None) {
        Ok(directory) => directory,
        Err(StorageError::Missing) => {
            let descriptor = Descriptor::from_sddl(&storage_sddl(sid)).map_err(StorageError::System)?;
            match open_relative(root, child, READ_CONTROL | FILE_TRAVERSE, Some(&descriptor)) {
                Err(StorageError::NtStatus(STATUS_OBJECT_NAME_COLLISION)) => {
                    open_relative(root, child, READ_CONTROL | FILE_TRAVERSE, None)?
                }
                result => result?,
            }
        }
        Err(error) => return Err(error),
    };
    verify_directory(&directory, sid)?;
    Ok(directory)
}

pub(crate) fn open_private_child(root: &File, child: &OsStr, sid: &str) -> Result<File, StorageError> {
    let directory = open_relative(root, child, READ_CONTROL | FILE_TRAVERSE, None)?;
    verify_directory(&directory, sid)?;
    Ok(directory)
}

pub fn verify_owner_storage(path: impl AsRef<Path>) -> Result<(), StorageError> {
    pin_owner_storage(path.as_ref()).map(|_| ())
}

pub(crate) fn pin_owner_storage(path: &Path) -> Result<(Vec<File>, String), StorageError> {
    validate_location(path)?;
    let parent = path.parent().ok_or(StorageError::InvalidLocation)?;
    let name = path.file_name().ok_or(StorageError::InvalidLocation)?;
    // Only the fixed Owner storage child is ever verified, never another folder.
    if name != OsStr::new(CHILD) {
        return Err(StorageError::InvalidLocation);
    }
    let mut parents = pin_parents(parent)?;
    let root = parents.last().ok_or(StorageError::InvalidLocation)?;
    let directory = open_relative(root, name, READ_CONTROL | FILE_TRAVERSE, None)?;
    let sid = process_sid()?;
    verify_directory(&directory, &sid)?;
    parents.push(directory);
    Ok((parents, sid))
}

pub(crate) fn owner_storage_path(parent: &Path) -> PathBuf {
    parent.join(CHILD)
}

pub(super) fn validate_location(path: &Path) -> Result<(), StorageError> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
        || components.next() != Some(Component::RootDir)
    {
        return Err(StorageError::InvalidLocation);
    }
    // Components normalizes away interior dots. Inspect the raw Windows path.
    let units: Vec<_> = path.as_os_str().encode_wide().collect();
    for part in units[2..].split(|unit| matches!(*unit, 0x2f | 0x5c)) {
        if matches!(part, [0x2e] | [0x2e, 0x2e]) || part.contains(&0x3a) || part.contains(&0) {
            return Err(StorageError::InvalidLocation);
        }
    }
    Ok(())
}

pub(super) fn storage_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
}

pub(super) fn process_sid() -> Result<String, StorageError> {
    let mut handle: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle and handle is a writable output.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        // SAFETY: reads the thread-local error of the failed token open.
        return Err(StorageError::System(unsafe { GetLastError() }));
    }
    // SAFETY: successful OpenProcessToken transferred ownership of this token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let sid = token_user(token.as_raw_handle()).map_err(|_| StorageError::Identity)?;
    if matches!(sid.as_str(), SYSTEM_SID | ADMINISTRATORS_SID)
        || !sid.strip_prefix("S-1-").is_some_and(|tail| {
            tail.contains('-') && tail.split('-').all(|part| {
                !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
    {
        return Err(StorageError::Identity);
    }
    Ok(sid)
}

/// Pins every directory from the drive root to `path` under the Owner-storage
/// parent rules, for callers that keep files directly in that directory.
pub(crate) fn pin_directory_chain(path: &Path) -> Result<Vec<File>, StorageError> {
    pin_parents(path)
}

/// Pins lexically checked executable ancestors below the validated fixed-volume
/// root, including Hidden or System directories.
pub(crate) fn pin_executable_directory_chain(
    anchor: &Walk, components: &[String],
) -> Result<Vec<File>, StorageError> {
    // Reopen by GUID while the original root remains pinned. The DOS drive
    // letter can be reassigned.
    let root = anchor.child_name("");
    let mut current = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL)
        .open(&root)
        .map_err(|error| StorageError::System(error.raw_os_error().unwrap_or_default() as u32))?;
    let mut name = root.trim_end_matches('\\').to_owned();
    let mut parents = Vec::new();
    for part in components {
        let next = open_plain_directory(&current, &name, part)
            .map_err(|_| StorageError::InvalidDirectory)?
            .ok_or(StorageError::Missing)?;
        name.push('\\');
        name.push_str(part);
        parents.push(current);
        current = next;
    }
    parents.push(current);
    Ok(parents)
}

fn pin_parents(path: &Path) -> Result<Vec<File>, StorageError> {
    validate_location(path)?;
    let mut components = path.components();
    let drive = components.next().ok_or(StorageError::InvalidLocation)?;
    let root = PathBuf::from(drive.as_os_str()).join("\\");
    let _ = components.next();
    let mut current = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .share_mode(PIN_SHARE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root)
        .map_err(|error| StorageError::System(error.raw_os_error().unwrap_or_default() as u32))?;
    require_directory(&current)?;
    let mut parents = Vec::new();
    for part in components {
        let next = open_relative(&current, part.as_os_str(), FILE_TRAVERSE, None)?;
        require_directory(&next)?;
        parents.push(current);
        current = next;
    }
    parents.push(current);
    Ok(parents)
}

fn open_relative(
    parent: &File,
    component: &OsStr,
    access: u32,
    create: Option<&Descriptor>,
) -> Result<File, StorageError> {
    open_child(parent, component, access, PIN_SHARE, create.map(|value| (value, FILE_DIRECTORY_FILE)))
}

pub(super) fn open_child(
    parent: &File,
    component: &OsStr,
    access: u32,
    share: u32,
    create: Option<(&Descriptor, u32)>,
) -> Result<File, StorageError> {
    let mut wide: Vec<_> = component.encode_wide().collect();
    let len = u16::try_from(wide.len().saturating_mul(size_of::<u16>()))
        .map_err(|_| StorageError::InvalidLocation)?;
    let mut name = UNICODE_STRING { Length: len, MaximumLength: len, Buffer: wide.as_mut_ptr() };
    let (flags, descriptor, disposition, options) = match create {
        Some((descriptor, options)) => (OBJ_DONT_REPARSE, descriptor.0, FILE_CREATE, options),
        None => (0, null_mut(), FILE_OPEN, FILE_OPEN_REPARSE_POINT),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &mut name,
        Attributes: OBJ_CASE_INSENSITIVE | flags,
        SecurityDescriptor: descriptor.cast(),
        SecurityQualityOfService: null_mut(),
    };
    let mut handle = null_mut();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: the lexical validation and call sites supply one relative name,
    // and the root, descriptor, strings and out buffers live through the synchronous call.
    let status = unsafe {
        NtCreateFile(&mut handle, access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes, &mut io, null(), 0, share, disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | options, null(), 0)
    };
    match status {
        STATUS_OBJECT_NAME_NOT_FOUND => return Err(StorageError::Missing),
        0 if !handle.is_null() && handle != INVALID_HANDLE_VALUE => {},
        error => return Err(StorageError::NtStatus(error)),
    }
    // SAFETY: successful NtCreateFile transferred sole ownership of the checked handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn require_directory(directory: &File) -> Result<(), StorageError> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the live handle and correctly sized, writable attribute record are valid.
    if unsafe {
        GetFileInformationByHandleEx(directory.as_raw_handle(), FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(), size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32)
    } == 0
    {
        // SAFETY: reads thread-local error from the failed attribute query.
        return Err(StorageError::System(unsafe { GetLastError() }));
    }
    if info.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != FILE_ATTRIBUTE_DIRECTORY
    {
        return Err(StorageError::InvalidDirectory);
    }
    Ok(())
}

fn verify_directory(directory: &File, sid: &str) -> Result<(), StorageError> {
    require_directory(directory)?;
    verify_private_acl(directory, sid)
}

pub(crate) fn verify_private_acl(file: &File, sid: &str) -> Result<(), StorageError> {
    let (control, acl) = query_acl(file)?;
    if control & SE_DACL_PROTECTED == 0 {
        return Err(StorageError::InvalidAcl);
    }
    let allowed = [sid_bytes(sid)?, sid_bytes(SYSTEM_SID)?, sid_bytes(ADMINISTRATORS_SID)?];
    verify_aces(&acl, &allowed)
}

pub(super) fn query_acl(directory: &File) -> Result<(u16, Vec<u8>), StorageError> {
    let mut acl = null_mut::<ACL>();
    let mut ptr = null_mut();
    // SAFETY: the live handle has READ_CONTROL and both outputs are writable.
    let status = unsafe {
        GetSecurityInfo(directory.as_raw_handle(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
            null_mut(), null_mut(), &mut acl, null_mut(), &mut ptr)
    };
    if status != 0 {
        return Err(StorageError::AclUnavailable(status));
    }
    let descriptor = Descriptor(ptr);
    if descriptor.0.is_null() || acl.is_null() {
        return Err(StorageError::InvalidAcl);
    }
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: the descriptor is live and both outputs are writable.
    let len = unsafe {
        if GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) == 0 {
            return Err(StorageError::AclUnavailable(GetLastError()));
        }
        if control & (SE_DACL_PRESENT | SE_SELF_RELATIVE) != SE_DACL_PRESENT | SE_SELF_RELATIVE {
            return Err(StorageError::InvalidAcl);
        }
        GetSecurityDescriptorLength(descriptor.0) as usize
    };
    // SAFETY: a self-relative Windows descriptor uses one live contiguous allocation of this size.
    let bytes = unsafe { slice::from_raw_parts(descriptor.0.cast::<u8>(), len) };
    let offset = (acl as usize).checked_sub(descriptor.0 as usize).ok_or(StorageError::InvalidAcl)?;
    let bytes = bytes.get(offset..).ok_or(StorageError::InvalidAcl)?;
    let header = bytes.get(..size_of::<ACL>()).ok_or(StorageError::InvalidAcl)?;
    let len = u16::from_le_bytes([header[2], header[3]]) as usize;
    let acl = bytes.get(..len).ok_or(StorageError::InvalidAcl)?;
    Ok((control, acl.to_vec()))
}

fn sid_bytes(value: &str) -> Result<Vec<u8>, StorageError> {
    let value = super::wide_z(value);
    let mut ptr = null_mut();
    // SAFETY: value is NUL-terminated and ptr is a writable output for a LocalFree allocation.
    let status = unsafe { ConvertStringSidToSidW(value.as_ptr(), &mut ptr) };
    if status == 0 || ptr.is_null() {
        // SAFETY: reads the Win32 conversion's thread-local failure status.
        return Err(StorageError::AclUnavailable(unsafe { GetLastError() }));
    }
    let allocation = Descriptor(ptr);
    // SAFETY: successful conversion yielded a valid SID owned by the live allocation.
    let sid = unsafe { slice::from_raw_parts(allocation.0.cast::<u8>(), GetLengthSid(ptr) as usize) };
    Ok(sid.to_vec())
}

pub(super) fn verify_aces(acl: &[u8], allowed: &[Vec<u8>; 3]) -> Result<(), StorageError> {
    let header = acl.get(..size_of::<ACL>()).ok_or(StorageError::InvalidAcl)?;
    if u16::from_le_bytes([header[4], header[5]]) != 3 {
        return Err(StorageError::InvalidAcl);
    }
    let mut cursor = &acl[size_of::<ACL>()..];
    let mut seen = [false; 3];
    for _ in 0..3 {
        let header = cursor.get(..size_of::<ACE_HEADER>()).ok_or(StorageError::InvalidAcl)?;
        if u32::from(header[0]) != ACCESS_ALLOWED_ACE_TYPE || header[1] & INHERITED_ACE as u8 != 0 {
            return Err(StorageError::InvalidAcl);
        }
        let len = u16::from_le_bytes([header[2], header[3]]) as usize;
        let (ace, rest) = cursor.split_at_checked(len).ok_or(StorageError::InvalidAcl)?;
        let mask = ace.get(4..8).ok_or(StorageError::InvalidAcl)?;
        if u32::from_le_bytes([mask[0], mask[1], mask[2], mask[3]]) & FILE_ALL_ACCESS != FILE_ALL_ACCESS {
            return Err(StorageError::InvalidAcl);
        }
        let index = allowed.iter().position(|sid| sid.as_slice() == &ace[8..]).ok_or(StorageError::InvalidAcl)?;
        if seen[index] {
            return Err(StorageError::InvalidAcl);
        }
        seen[index] = true;
        cursor = rest;
    }
    Ok(())
}
