use std::{
    fs::File,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT,
            FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile},
    },
    Win32::{
        Foundation::{HANDLE, UNICODE_STRING},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ, FILE_TRAVERSE,
            FILE_TYPE_DISK, GetDriveTypeW, GetFileInformationByHandle, GetFileType,
            GetFinalPathNameByHandleW, SYNCHRONIZE, VOLUME_NAME_GUID, VOLUME_NAME_NT,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

const DRIVE_FIXED: u32 = 3;
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC0000034;
const UNSAFE_ATTRIBUTES: u32 = FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_OFFLINE
    | FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
// Fixed read_files reasons used by the launch ledger.
const UNSUPPORTED: &str = "Unsupported component attributes or link count.";
const NAME_UNQUERIED: &str = "Component normalized name could not be queried.";
const NAME_DIFFERS: &str = "Component spelling differs from its normalized name.";
const RACE: &str = "The file changed or is in use.";

/// The GUID final name of a pinned directory on a local fixed volume.
pub(crate) fn fixed_volume_name(directory: &File) -> Option<String> {
    let name = final_name(directory)?;
    let rest = name.strip_prefix(r"\\?\Volume{")?;
    let guid = rest.get(..36)?;
    if !rest[36..].starts_with("}\\") || !guid.bytes().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }
    }) {
        return None;
    }
    let root: Vec<u16> = name[..r"\\?\Volume{".len() + 38].encode_utf16().chain([0]).collect();
    // SAFETY: the validated volume root string is NUL-terminated.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    Some(name)
}

fn final_name(file: &File) -> Option<String> {
    String::from_utf16(&wide_final_name(file, VOLUME_NAME_GUID)?).ok()
}

/// Get the pinned file's normalized NT name without Unicode conversion.
pub(crate) fn native_final_name(file: &File) -> Option<Vec<u16>> {
    wide_final_name(file, VOLUME_NAME_NT)
}

fn wide_final_name(file: &File, volume_name: u32) -> Option<Vec<u16>> {
    let mut name = vec![0u16; 16384];
    // SAFETY: file owns the handle and the buffer is writable for its stated capacity.
    let length = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), name.as_mut_ptr(), name.len() as u32, volume_name)
    } as usize;
    if length == 0 || length >= name.len() {
        return None;
    }
    name.truncate(length);
    Some(name)
}

/// Opens one lexically checked file name relative to a pinned directory.
/// A missing name is `Ok(None)`.
pub(crate) fn open_plain_leaf(
    directory: &File, parent_name: &str, name: &str, share: u32,
) -> Result<Option<File>, &'static str> {
    open_plain_component(directory, parent_name, name, share, false)
}

/// Opens an executable's ancestor with the original path checks, allowing
/// Hidden and System attributes on directories.
pub(super) fn open_plain_directory(
    directory: &File, parent_name: &str, name: &str,
) -> Result<Option<File>, &'static str> {
    open_plain_component(directory, parent_name, name, FILE_SHARE_READ, true)
}

fn open_plain_component(
    directory: &File, parent_name: &str, name: &str, share: u32, is_directory: bool,
) -> Result<Option<File>, &'static str> {
    let access = if is_directory { FILE_LIST_DIRECTORY | FILE_TRAVERSE } else { FILE_READ_DATA };
    let Some(file) = open_component(directory, name, access, share)? else { return Ok(None) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: live owned handle and a writable correctly typed output buffer.
    let disk = unsafe { GetFileType(file.as_raw_handle()) } == FILE_TYPE_DISK;
    // SAFETY: as above.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
    let attrs = info.dwFileAttributes;
    if !disk || !ok || attrs & UNSAFE_ATTRIBUTES != 0
        || (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) != is_directory
        || (!is_directory && (attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
            || info.nNumberOfLinks != 1))
    {
        return Err(UNSUPPORTED);
    }
    // The normalized long name rejects aliases and distinguishes case-sensitive siblings.
    if final_name(&file).ok_or(NAME_UNQUERIED)? != format!("{}\\{name}", parent_name.trim_end_matches('\\')) {
        return Err(NAME_DIFFERS);
    }
    Ok(Some(file))
}

fn open_component(
    directory: &File, name: &str, access: u32, share: u32,
) -> Result<Option<File>, &'static str> {
    let mut wide = name.encode_utf16().collect::<Vec<_>>();
    let length = u16::try_from(wide.len() * 2).map_err(|_| "Windows rejected the component name.")?;
    let mut object = UNICODE_STRING { Length: length, MaximumLength: length, Buffer: wide.as_mut_ptr() };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: directory.as_raw_handle(),
        ObjectName: &mut object,
        Attributes: 0,
        SecurityDescriptor: null_mut(),
        SecurityQualityOfService: null_mut(),
    };
    let mut handle: HANDLE = null_mut();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: DosPath::parse admitted the name as one relative component, all
    // buffers outlive the synchronous call, and a valid handle transfers ownership once.
    let status = unsafe {
        NtCreateFile(&mut handle, access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes, &mut io, null(), 0, share, FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL,
            null(), 0)
    };
    if status < 0 {
        return match status as u32 {
            STATUS_OBJECT_NAME_NOT_FOUND => Ok(None),
            0xC0000022 => Err("Windows denied access to the requested component."),
            0xC0000043 => Err("Windows reported a component sharing violation."),
            0xC0000033 => Err("Windows rejected the component name."),
            0xC0000035 => Err("The requested component already exists."),
            _ => Err("Windows could not open the requested component."),
        };
    }
    if handle.is_null() || handle as isize == -1 {
        return Err(RACE);
    }
    // SAFETY: successful NtCreateFile returned a handle owned by this function.
    Ok(Some(unsafe { File::from_raw_handle(handle) }))
}
