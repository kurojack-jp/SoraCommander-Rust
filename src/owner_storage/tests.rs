use super::{
    LeaseError, OwnerLease, StorageError, ensure_owner_storage, verify_owner_storage,
    directory::{query_acl, storage_sddl, validate_location, verify_aces},
    lease::{lease_name, lease_sddl},
};
use crate::broker_link::OwnerEvidence;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
    time::{SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::{GENERIC_WRITE, STATUS_ACCESS_DENIED},
    Security::{INHERITED_ACE, SE_DACL_PROTECTED},
    Storage::FileSystem::{FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL},
    System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT,
        SystemServices::IO_REPARSE_TAG_MOUNT_POINT},
};

const OWNER: &str = "S-1-5-21-1-2-3-1001";
const CHILD: &str = "SoraCommanderRust";

#[test]
fn lease_name_matches_python_vector() {
    let owner = OwnerEvidence {
        sid: OWNER.into(), session: 17, authentication_id: (u32::MAX, -42),
        active: true, unlocked: true,
    };
    assert_eq!(lease_name(&owner).unwrap(),
        r"Local\SoraCommanderNext.BrokerOwnerLease.v1.1df3147d59d6cfffaa52af40c0b6a763476d7335f0c70c94ccc03e15559803e2");
}

#[test]
fn validates_raw_localappdata_value() {
    for path in [r"C:\", r"C:\Users\Fixture\AppData\Local", "D:/fixture//nested/"] {
        assert_eq!(validate_location(Path::new(path)), Ok(()));
    }
    for path in ["", "relative/local", r"\relative-to-drive", r"C:drive-relative",
        r"\\server\share\local", "//server/share/local", r"\\?\C:\local",
        r"C:\parent\.\local", "C:/parent/./local", r"C:\parent\..\local",
        "C:/parent/../local", r"C:\parent\leaf:stream", "C:/parent/child:stream/nested",
    ] {
        assert_eq!(validate_location(Path::new(path)), Err(StorageError::InvalidLocation));
    }
}

#[test]
fn sddl_is_pinned() {
    assert_eq!(lease_sddl(OWNER), "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;S-1-5-21-1-2-3-1001)");
    assert_eq!(storage_sddl(OWNER),
        "O:S-1-5-21-1-2-3-1001D:P(A;OICI;FA;;;S-1-5-21-1-2-3-1001)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
}

#[test]
fn acl_requires_three_distinct_complete_allow_aces() {
    let allowed: [Vec<u8>; 3] = [18, 19, 20].map(|subauthority| {
        vec![1, 1, 0, 0, 0, 0, 0, 5, subauthority, 0, 0, 0]
    });
    let mut acl = vec![2, 0, 68, 0, 3, 0, 0, 0];
    for sid in &allowed {
        acl.extend([0, 3, 20, 0]);
        acl.extend(FILE_ALL_ACCESS.to_le_bytes());
        acl.extend(sid);
    }
    assert_eq!(verify_aces(&acl, &allowed), Ok(()));
    for (offset, bad) in [(4, 2), (8, 1), (9, 0x13), (10, 6), (12, 0), (24, 19), (24, 21)] {
        let mut rejected = acl.clone();
        rejected[offset] = bad;
        assert_eq!(verify_aces(&rejected, &allowed), Err(StorageError::InvalidAcl));
    }
}

#[test]
#[ignore = "Windows native synthetic mutex"]
fn native_lease_is_exclusive_and_thread_owned() {
    let name = format!(r"Local\SoraCommanderRust.Test.B7a.{}", fixture_id());
    let acquire = || OwnerLease::acquire_synthetic(&name).unwrap_or_else(|error| match error {
        LeaseError::System(code) => panic!("{error}: {}", io::Error::from_raw_os_error(code as i32)),
        _ => panic!("{error}"),
    });
    let lease = acquire();
    assert_eq!(OwnerLease::acquire_synthetic(&name).err(), Some(LeaseError::Held));
    std::thread::scope(|scope| {
        assert_eq!(scope.spawn(|| lease.release()).join().unwrap(), Err(LeaseError::WrongThread));
    });
    assert_eq!(OwnerLease::acquire_synthetic(&name).err(), Some(LeaseError::Held));
    lease.release().unwrap();
    let replacement = acquire();
    replacement.release().unwrap();
}

#[test]
#[ignore = "Windows native synthetic directories and ACLs"]
fn native_storage_creates_private_child_and_refuses_invalid_paths() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(fixture_id());
    create_fixture_dir(&fixture);

    let expected = fixture.join(CHILD);
    assert_eq!(storage_result(ensure_owner_storage(&fixture)), expected);
    assert_eq!(storage_result(ensure_owner_storage(&fixture)), expected);
    storage_result(verify_owner_storage(&expected));

    let inherited = expected.join(CHILD);
    create_fixture_dir(&inherited);
    let before = storage_result(query_acl(&open_acl(&inherited)));
    assert_eq!(before.0 & SE_DACL_PROTECTED, 0, "fixture must permit ACL inheritance");
    assert_ne!(before.1[9] & INHERITED_ACE as u8, 0, "fixture must have an inherited ACE");
    assert_eq!(ensure_owner_storage(&expected), Err(StorageError::InvalidAcl));
    assert_eq!(verify_owner_storage(&inherited), Err(StorageError::InvalidAcl));
    assert_eq!(storage_result(query_acl(&open_acl(&inherited))), before);

    // The junction carries the fixed child name so verify reaches the reparse check.
    let link_parent = fixture.join("link");
    create_fixture_dir(&link_parent);
    let junction = link_parent.join(CHILD);
    create_fixture_dir(&junction);
    make_junction(&junction, &expected).unwrap_or_else(|error| panic!("set synthetic junction: {error}"));
    assert_eq!(ensure_owner_storage(&junction), Err(StorageError::InvalidDirectory));
    assert_eq!(verify_owner_storage(&junction), Err(StorageError::InvalidDirectory));
    assert_eq!(verify_owner_storage(fixture.join("other")), Err(StorageError::InvalidLocation));

    let missing = fixture.join("missing");
    assert_eq!(ensure_owner_storage(&missing), Err(StorageError::Missing));
    assert!(!missing.try_exists().unwrap_or_else(|error| panic!("query missing synthetic parent: {error}")));

    // Remove the junction itself first (never its target), then this run's fixture.
    fs::remove_dir(&junction).unwrap_or_else(|error| panic!("remove synthetic junction: {error}"));
    fs::remove_dir_all(&fixture).unwrap_or_else(|error| panic!("remove synthetic fixture: {error}"));
}

fn fixture_id() -> String {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("b7a-owner-storage-{}-{nonce}", std::process::id())
}

fn storage_result<T>(result: Result<T, StorageError>) -> T {
    result.unwrap_or_else(|error| match error {
        StorageError::System(code) | StorageError::AclUnavailable(code) => {
            panic!("{error}: {}", io::Error::from_raw_os_error(code as i32));
        }
        StorageError::NtStatus(STATUS_ACCESS_DENIED) => panic!("{error}: STATUS_ACCESS_DENIED (0xC0000022)"),
        StorageError::NtStatus(status) => panic!("{error}: NTSTATUS 0x{:08X}", status as u32),
        _ => panic!("{error}"),
    })
}

fn create_fixture_dir(path: &Path) {
    fs::create_dir(path).unwrap_or_else(|error| panic!("create synthetic directory: {error}"));
}

fn open_acl(path: &Path) -> File {
    OpenOptions::new().access_mode(READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path).unwrap_or_else(|error| panic!("open synthetic ACL: {error}"))
}

fn make_junction(junction: &Path, target: &Path) -> io::Result<()> {
    let directory = OpenOptions::new().access_mode(GENERIC_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(junction)?;
    let print: Vec<_> = target.as_os_str().encode_wide().collect();
    let substitute: Vec<_> = r"\??\".encode_utf16().chain(print.iter().copied()).collect();
    let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let print_offset = substitute_len + 2;
    let data_len = 8 + print_offset + print_len + 2;
    let mut buffer = Vec::new();
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for field in [data_len, 0, 0, substitute_len, print_offset, print_len] {
        buffer.extend(field.to_le_bytes());
    }
    for unit in substitute.into_iter().chain(Some(0)).chain(print).chain(Some(0)) {
        buffer.extend(unit.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: the open handle, complete mount-point record and count output are live for synchronous I/O.
    if unsafe {
        DeviceIoControl(directory.as_raw_handle(), FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(), buffer.len() as u32, null_mut(), 0, &mut returned, null_mut())
    } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
