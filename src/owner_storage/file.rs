use super::{Descriptor, StorageError, directory::{open_child, pin_owner_storage, verify_private_acl}};
use crate::read_files::hex_digest;
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Write},
    mem::{offset_of, size_of},
    os::windows::io::AsRawHandle,
    path::Path,
    ptr::null_mut,
};
use windows_sys::{
    Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile},
    Win32::{
        Foundation::HANDLE,
        Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_INFO, FILE_ID_INFO, FILE_READ_DATA, FILE_SHARE_READ, FILE_WRITE_DATA,
            FileDispositionInfo, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            READ_CONTROL, SetFileInformationByHandle,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivateFileError {
    Storage(StorageError),
    Io(u32),
    InvalidFile,
    Changed,
}

impl From<StorageError> for PrivateFileError {
    fn from(value: StorageError) -> Self { Self::Storage(value) }
}

impl From<io::Error> for PrivateFileError {
    fn from(value: io::Error) -> Self { Self::Io(value.raw_os_error().unwrap_or_default() as u32) }
}

type Result<T> = std::result::Result<T, PrivateFileError>;

/// Holds the verified private directory and its pinned ancestors.
pub(crate) struct PrivateDirectory {
    chain: Vec<File>,
    sid: String,
}

impl PrivateDirectory {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let (chain, sid) = pin_owner_storage(path)?;
        Ok(Self { chain, sid })
    }

    fn directory(&self) -> &File {
        self.chain.last().expect("pinned Owner directory")
    }

    pub(crate) fn read(&self, name: &str) -> Result<Option<File>> {
        Ok(self.open_target(name)?.map(|(file, _)| file))
    }

    fn open_target(&self, name: &str) -> Result<Option<(File, Identity)>> {
        validate_leaf(name)?;
        match open_child(self.directory(), OsStr::new(name), FILE_READ_DATA | READ_CONTROL, FILE_SHARE_READ, None) {
            Ok(file) => {
                let identity = identity(&file)?;
                verify_private_acl(&file, &self.sid)?;
                Ok(Some((file, identity)))
            }
            Err(StorageError::Missing) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn replace(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let before = self.open_target(name)?.map(|(_, id)| id);
        let stage = self.stage()?;
        (&stage.file).write_all(bytes)?;
        stage.file.sync_all()?;
        self.publish(stage, name, before)
    }

    fn stage(&self) -> Result<Stage> {
        let descriptor = private_leaf_descriptor(&self.sid)?;
        let name = stage_name()?;
        let file = open_child(
            self.directory(), OsStr::new(&name), FILE_WRITE_DATA | READ_CONTROL | DELETE,
            0, Some((&descriptor, FILE_NON_DIRECTORY_FILE)),
        )?;
        let id = identity(&file)?;
        let stage = Stage { file, id, unpublished: true };
        verify_private_acl(&stage.file, &self.sid)?;
        Ok(stage)
    }

    fn publish(&self, mut stage: Stage, name: &str, before: Option<Identity>) -> Result<()> {
        if identity(&stage.file)? != stage.id {
            return Err(PrivateFileError::Changed);
        }
        let current = self.open_target(name)?.map(|(_, id)| id);
        if current != before {
            return Err(PrivateFileError::Changed);
        }
        // Windows rename is atomic, but the existing target comparison and
        // rename are separate calls. The Broker lease excludes cooperating writers.
        rename(&stage.file, self.directory(), name, before.is_some())?;
        stage.unpublished = false;
        let expected = stage.id;
        drop(stage);
        match self.open_target(name)? {
            Some((_, id)) if id == expected => Ok(()),
            _ => Err(PrivateFileError::Changed),
        }
    }
}

pub(crate) fn create_private_leaf(
    directory: &File, name: &str, sid: &str, access: u32, share: u32,
) -> Result<File> {
    let descriptor = private_leaf_descriptor(sid)?;
    Ok(open_child(directory, OsStr::new(name), access, share, Some((&descriptor, FILE_NON_DIRECTORY_FILE)))?)
}

fn private_leaf_descriptor(sid: &str) -> Result<Descriptor> {
    Descriptor::from_sddl(&format!(
        "O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)",
    )).map_err(|code| StorageError::System(code).into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity(u64, [u8; 16]);

fn identity(file: &File) -> Result<Identity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut id = FILE_ID_INFO::default();
    // SAFETY: the handle is live and both output buffers have the required layouts.
    unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || info.nNumberOfLinks != 1
        {
            return Err(PrivateFileError::InvalidFile);
        }
        if GetFileInformationByHandleEx(file.as_raw_handle(), FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(Identity(id.VolumeSerialNumber, id.FileId.Identifier))
}

struct Stage {
    file: File,
    id: Identity,
    unpublished: bool,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.unpublished || identity(&self.file).ok() != Some(self.id) {
            return;
        }
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the verified, unpublished file is exclusively held with DELETE access.
        unsafe {
            SetFileInformationByHandle(self.file.as_raw_handle(), FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32);
        }
    }
}

fn stage_name() -> Result<String> {
    let mut nonce = [0u8; 16];
    // SAFETY: CNG gets a live writable buffer of the specified length and no algorithm handle.
    let status = unsafe {
        BCryptGenRandom(null_mut(), nonce.as_mut_ptr(), nonce.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status != 0 {
        return Err(StorageError::NtStatus(status).into());
    }
    Ok(format!(".sora-session-{}.tmp", hex_digest(&nonce)))
}

const MAX_LEAF: usize = 127;

fn validate_leaf(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_LEAF || name.ends_with('.')
        || !name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'.'))
    {
        return Err(StorageError::InvalidLocation.into());
    }
    Ok(())
}

#[repr(C)]
struct Rename {
    replace: u32,
    parent: HANDLE,
    name_length: u32,
    name: [u16; MAX_LEAF],
}

pub(crate) fn rename(source: &File, parent: &File, name: &str, replace: bool) -> Result<()> {
    validate_leaf(name)?;
    const OFFSET: usize = offset_of!(Rename, name);
    const { assert!(OFFSET == offset_of!(FILE_RENAME_INFORMATION, FileName)); }
    let mut request = Rename {
        replace: u32::from(replace),
        parent: parent.as_raw_handle(),
        name_length: (name.len() * size_of::<u16>()) as u32,
        name: [0; MAX_LEAF],
    };
    for (output, unit) in request.name.iter_mut().zip(name.encode_utf16()) {
        *output = unit;
    }
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: live source (DELETE) and pinned parent handles, bounded single leaf, and aligned native buffer.
    let status = unsafe {
        NtSetInformationFile(source.as_raw_handle(), &mut io, (&request as *const Rename).cast(),
            OFFSET as u32 + request.name_length, FileRenameInformation)
    };
    if status == 0 { Ok(()) } else { Err(StorageError::NtStatus(status).into()) }
}
