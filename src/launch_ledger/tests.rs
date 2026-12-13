use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
};

use super::*;

const ID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ID_C: &str = "cccccccccccccccccccccccccccccccc";
const COMMAND: &[u8] = b"synthetic\0command\xff";
const OTHER: &[u8] = b"different synthetic command";

fn fixture() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = target.join(format!("launch-ledger-{}-{id}", std::process::id()));
        match fs::create_dir(&folder) {
            Ok(()) => return folder,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("ledger fixture creation failed: {error}"),
        }
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn test_connection(path: &Path) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap_or_else(|_| panic!("synthetic SQLite connection failed"))
}

fn status(ledger: &LaunchLedger, request_id: &str) -> String {
    ledger.ledger().unwrap().db.query_row(
        "SELECT status FROM launches WHERE request_id=?", [request_id], |row| row.get(0),
    ).unwrap()
}

#[test]
fn create_and_reopen_with_all_reservation_outcomes() {
    let path = fixture().join(LEDGER_NAME);
    let mut first = LaunchLedger::open(&path).unwrap();
    let mut second = LaunchLedger::open(&path).unwrap();
    let native = first.ledger().unwrap();
    assert!(native.instance != second.ledger().unwrap().instance);
    assert_eq!(native.instance.len(), 32);
    for (name, expected) in [("trusted_schema", 0), ("synchronous", 2), ("busy_timeout", 2000)] {
        let value: i64 = native.db.pragma_query_value(None, name, |row| row.get(0)).unwrap();
        assert_eq!(value, expected);
    }

    let long_label = "あ".repeat(129);
    // Use the same clock and precision as INSERT, not a second Windows clock.
    let sqlite_now = |ledger: &LaunchLedger| -> i64 {
        ledger.ledger().unwrap().db.query_row("SELECT unixepoch()", [], |r| r.get(0)).unwrap()
    };
    let before = sqlite_now(&first);
    assert_eq!(first.reserve(ID_A, COMMAND, &long_label).unwrap(), ReserveOutcome::New);
    let after = sqlite_now(&first);
    assert!(!first.blocked(COMMAND).unwrap());
    assert!(first.unresolved().unwrap().is_empty());
    assert_eq!(first.reserve(ID_A, COMMAND, "replacement").unwrap(), ReserveOutcome::SameRun);
    assert_eq!(first.reserve(ID_A, OTHER, "other").unwrap(), ReserveOutcome::Conflict);
    assert_eq!(second.reserve(ID_A, COMMAND, "retry").unwrap(), ReserveOutcome::Used);
    assert_eq!(second.reserve(ID_A, OTHER, "other").unwrap(), ReserveOutcome::Conflict);
    assert_eq!(second.reserve(ID_B, COMMAND, "retry").unwrap(), ReserveOutcome::Blocked);
    assert!(second.blocked(COMMAND).unwrap());
    assert!(!second.blocked(OTHER).unwrap());

    let unresolved = second.unresolved().unwrap();
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].request_id, ID_A);
    assert_eq!(unresolved[0].label, "あ".repeat(128));
    let started = unresolved[0].started_at;
    assert!((before.min(after)..=before.max(after)).contains(&started),
        "SQLite clock bracket: before={before}, started={started}, after={after}");
    drop(first);
    drop(second);
    let reopened = LaunchLedger::open(&path).unwrap();
    assert_eq!(status(&reopened, ID_A), "UNKNOWN");
    assert!(reopened.blocked(COMMAND).unwrap());
}

#[test]
fn transitions_preserve_request_id_and_only_move_unknown() {
    let path = fixture().join(LEDGER_NAME);
    let mut first = LaunchLedger::open(&path).unwrap();
    assert_eq!(first.reserve(&"A".repeat(32), COMMAND, "bad ID"), Err(LedgerError::InvalidRequestId));
    assert_eq!(first.reserve(ID_A, COMMAND, "program").unwrap(), ReserveOutcome::New);
    assert!(!first.resolve_local(ID_A).unwrap());
    assert_eq!(first.resolve_local("bad"), Err(LedgerError::InvalidRequestId));
    assert_eq!(first.finish("bad", FinishStatus::Terminal), Err(LedgerError::InvalidRequestId));
    assert_eq!(status(&first, ID_A), "UNKNOWN");

    let mut second = LaunchLedger::open(&path).unwrap();
    assert!(second.resolve_local(ID_A).unwrap());
    assert!(!second.resolve_local(ID_A).unwrap());
    assert!(!second.blocked(COMMAND).unwrap());
    assert_eq!(second.reserve(ID_A, COMMAND, "program").unwrap(), ReserveOutcome::Used);
    assert_eq!(second.reserve(ID_A, OTHER, "program").unwrap(), ReserveOutcome::Conflict);
    assert!(second.finish(ID_A, FinishStatus::Terminal).unwrap());
    assert_eq!(status(&second, ID_A), "RESOLVED");

    assert_eq!(second.reserve(ID_B, COMMAND, "program").unwrap(), ReserveOutcome::New);
    assert!(second.finish(ID_B, FinishStatus::Terminal).unwrap());
    assert!(second.finish(ID_B, FinishStatus::NotStarted).unwrap());
    assert_eq!(status(&second, ID_B), "TERMINAL");
    assert!(!first.resolve_local(ID_B).unwrap());

    assert_eq!(second.reserve(ID_C, COMMAND, "program").unwrap(), ReserveOutcome::New);
    assert!(second.finish(ID_C, FinishStatus::NotStarted).unwrap());
    assert_eq!(status(&second, ID_C), "NOT_STARTED");
    assert!(!first.resolve_local(ID_C).unwrap());
    assert!(first.unresolved().unwrap().is_empty());
}

#[test]
fn refuses_wrong_identity_and_changed_schema_without_repair() {
    let folder = fixture();
    for (name, change) in [
        ("wrong-app.sqlite", "PRAGMA application_id=42"),
        ("wrong-version.sqlite", "PRAGMA user_version=2"),
        ("python-id.sqlite", "PRAGMA application_id=0x53434C4C"),
        ("changed-schema.sqlite", "DROP INDEX launches_unknown; \
         CREATE INDEX launches_unknown ON launches(command_key,status)"),
        ("invalid-salt.sqlite", "UPDATE meta SET value='00' WHERE key='salt'"),
    ] {
        let path = folder.join(name);
        drop(LaunchLedger::open(&path).unwrap());
        test_connection(&path).execute_batch(change).unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(LaunchLedger::open(&path).unwrap_err(), LedgerError::FormatMismatch);
        assert!(fs::read(&path).unwrap() == before);
    }
}

#[test]
fn refuses_wal_without_sidecars_and_keeps_its_mode() {
    let path = fixture().join(LEDGER_NAME);
    drop(LaunchLedger::open(&path).unwrap());
    let db = test_connection(&path);
    let mode: String = db.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
    drop(db);
    for suffix in ["-wal", "-shm"] {
        assert!(!sidecar(&path, suffix).try_exists().unwrap());
    }

    let bytes = fs::read(&path).unwrap();
    assert_eq!(LaunchLedger::open(&path).unwrap_err(), LedgerError::FormatMismatch);
    assert!(fs::read(&path).unwrap() == bytes);
    for suffix in ["-wal", "-shm"] {
        assert!(!sidecar(&path, suffix).try_exists().unwrap());
    }
}

#[test]
fn refuses_sidecars_empty_corrupt_and_nonlocal_paths() {
    let folder = fixture();
    let empty = folder.join("empty.sqlite");
    fs::write(&empty, []).unwrap();
    assert_eq!(LaunchLedger::open(&empty).unwrap_err(), LedgerError::EmptyFile);
    assert_eq!(fs::metadata(&empty).unwrap().len(), 0);
    let corrupt = folder.join("corrupt.sqlite");
    fs::write(&corrupt, [b'x'; 512]).unwrap();
    assert!(LaunchLedger::open(&corrupt).is_err());
    assert!(fs::read(&corrupt).unwrap() == [b'x'; 512]);

    let corrupt_index = folder.join("corrupt-index.sqlite");
    drop(LaunchLedger::open(&corrupt_index).unwrap());
    let db = test_connection(&corrupt_index);
    let page_size: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0)).unwrap();
    let index_page: i64 = db.query_row(
        "SELECT rootpage FROM sqlite_schema WHERE name='launches_unknown'", [], |row| row.get(0),
    ).unwrap();
    drop(db);
    let mut bytes = fs::read(&corrupt_index).unwrap();
    bytes[usize::try_from(page_size * (index_page - 1)).unwrap()] = 0xff;
    fs::write(&corrupt_index, &bytes).unwrap();
    assert!(LaunchLedger::open(&corrupt_index).is_err());
    assert!(fs::read(&corrupt_index).unwrap() == bytes);

    for (name, suffix) in [
        ("with-wal.sqlite", "-wal"),
        ("with-shm.sqlite", "-shm"),
        ("orphan-journal.sqlite", "-journal"),
    ] {
        let path = folder.join(name);
        if suffix != "-journal" {
            drop(LaunchLedger::open(&path).unwrap());
        }
        fs::write(sidecar(&path, suffix), b"synthetic sidecar").unwrap();
        assert_eq!(LaunchLedger::open(&path).unwrap_err(), LedgerError::UnexpectedSidecar);
        assert!(fs::read(sidecar(&path, suffix)).unwrap() == b"synthetic sidecar");
    }
    for path in [Path::new(LEDGER_NAME), Path::new(r"\\synthetic\share\ledger.sqlite")] {
        assert_eq!(LaunchLedger::open(path).unwrap_err(), LedgerError::InvalidPath(LedgerPathStep::Parse(BAD_PATH)));
    }
    assert_eq!(LaunchLedger::open(&folder).unwrap_err(), LedgerError::InvalidPath(LedgerPathStep::Leaf {
        name: LeafName::Ledger, reason: UNSUPPORTED,
    }));
}

const BAD_PATH: &str = "Use an exact, absolute local drive path.";
const UNSUPPORTED: &str = "Unsupported component attributes or link count.";

fn assert_no_path_text(error: LedgerError, folder: &Path) {
    let folder_name = folder.file_name().unwrap().to_str().unwrap();
    for text in [format!("{error:?}"), error.to_string()] {
        for forbidden in [folder_name, "zz-missing-ancestor", "target", "SoraCommander", "\\", "\n"] {
            assert!(!text.contains(forbidden), "ledger error text leaks {forbidden:?}");
        }
    }
}

#[test]
fn invalid_path_names_the_failed_step_without_path_text() {
    use std::os::windows::ffi::OsStringExt;

    let folder = fixture();
    let mut errors = Vec::new();
    let mut check = |path: &Path, expected: LedgerPathStep| {
        let error = LaunchLedger::open(path).unwrap_err();
        assert_eq!(error, LedgerError::InvalidPath(expected));
        errors.push(error);
    };

    check(Path::new(LEDGER_NAME), LedgerPathStep::Parse(BAD_PATH));
    check(Path::new(r"\\synthetic\share\ledger.sqlite"), LedgerPathStep::Parse(BAD_PATH));
    check(Path::new(r"C:\"), LedgerPathStep::NoLeaf);
    let wide = PathBuf::from(std::ffi::OsString::from_wide(&[0xD800]));
    check(&wide, LedgerPathStep::Text);
    check(&folder, LedgerPathStep::Leaf { name: LeafName::Ledger, reason: UNSUPPORTED });

    // A directory where a sidecar should be. No ledger exists, so the earlier
    // sidecar checks see nothing and each named sidecar check is reached.
    for (name, suffix, leaf) in [
        ("dir-wal.sqlite", "-wal", LeafName::Wal),
        ("dir-shm.sqlite", "-shm", LeafName::Shm),
        ("dir-journal.sqlite", "-journal", LeafName::Journal),
    ] {
        let path = folder.join(name);
        fs::create_dir(sidecar(&path, suffix)).unwrap();
        check(&path, LedgerPathStep::Leaf { name: leaf, reason: UNSUPPORTED });
        assert!(!path.try_exists().unwrap());
    }

    check(&folder.join("zz-missing-ancestor").join(LEDGER_NAME), LedgerPathStep::Parent(StorageError::Missing));
    assert!(!folder.join("zz-missing-ancestor").try_exists().unwrap());

    // The lexical gate on the full path runs before the parent rules.
    let dotted = PathBuf::from(format!(r"{}\zz-parent\..\{LEDGER_NAME}", folder.to_str().unwrap()));
    check(&dotted, LedgerPathStep::Parse(BAD_PATH));
    let stream = folder.join("stream.sqlite:alternate");
    check(&stream, LedgerPathStep::Parse(BAD_PATH));
    assert_eq!(fs::read_dir(&folder).unwrap().filter(|entry| {
        entry.as_ref().unwrap().file_name().to_string_lossy().starts_with("stream")
    }).count(), 0);

    // A hidden ledger file keeps today's leaf refusal.
    let hidden = folder.join("hidden-file.sqlite");
    drop(LaunchLedger::open(&hidden).unwrap());
    set_attributes(&hidden, FILE_ATTRIBUTE_HIDDEN);
    check(&hidden, LedgerPathStep::Leaf { name: LeafName::Ledger, reason: UNSUPPORTED });

    for error in errors {
        assert_no_path_text(error, &folder);
    }
}

#[test]
fn different_salts_yield_different_keys_and_reopen_preserves_key() {
    let folder = fixture();
    let path = folder.join(LEDGER_NAME);
    let first = LaunchLedger::open(&path).unwrap();
    let second = LaunchLedger::open(folder.join("other.sqlite")).unwrap();
    let salt = first.ledger().unwrap().salt;
    let second_salt = second.ledger().unwrap().salt;
    assert!(salt != second_salt);
    let key = crypto::command_key(&salt, COMMAND).unwrap();
    assert!(key != crypto::command_key(&second_salt, COMMAND).unwrap());
    drop(first);
    let reopened = LaunchLedger::open(&path).unwrap();
    assert!(salt == reopened.ledger().unwrap().salt);
    assert!(key == crypto::command_key(&reopened.ledger().unwrap().salt, COMMAND).unwrap());
}

#[test]
fn cng_hmac_matches_python_stdlib_on_opaque_and_empty_bytes() {
    let salt = std::array::from_fn(|index| index as u8);
    assert!(crypto::command_key(&salt, &[0, 255, 128, 1, 65]).unwrap()
        == "bd45c65191f9ddeb20bb67701791e0ac6dc0e85f36a43dd68eeb8245dcb23402");
    assert!(crypto::command_key(&salt, b"").unwrap()
        == "d38b42096d80f45f826b44a9d5607de72496a415d3f4a1a8c88e3bb9da8dc1cb");
}

#[test]
fn opening_a_hot_copy_rolls_back_uncommitted_pages() {
    const MARKER: &str = "uncommitted-rollback-fixture-label";
    const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

    let folder = fixture();
    let source = folder.join("source.sqlite");
    let copy = folder.join(LEDGER_NAME);
    let mut ledger = LaunchLedger::open(&source).unwrap();
    assert_eq!(ledger.reserve(ID_A, COMMAND, "committed unknown").unwrap(), ReserveOutcome::New);
    assert_eq!(ledger.reserve(ID_B, OTHER, "committed terminal").unwrap(), ReserveOutcome::New);
    assert!(ledger.finish(ID_B, FinishStatus::Terminal).unwrap());
    let key = crypto::command_key(&ledger.ledger().unwrap().salt, COMMAND).unwrap();
    drop(ledger);

    let mut writer = test_connection(&source);
    writer.pragma_update(None, "synchronous", "FULL").unwrap();
    let transaction = writer.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    transaction.execute("UPDATE launches SET status='TERMINAL' WHERE request_id=?", [ID_A]).unwrap();
    transaction.execute(
        "INSERT INTO launches VALUES (?,?,?,?,'UNKNOWN',unixepoch())",
        params![ID_C, key, MARKER, ID_C],
    ).unwrap();
    transaction.cache_flush().unwrap();
    let pages = fs::read(&source).unwrap();
    let journal = fs::read(sidecar(&source, "-journal")).unwrap();
    assert!(pages.windows(MARKER.len()).any(|bytes| bytes == MARKER.as_bytes()));
    assert!(journal.len() > 512 && journal.starts_with(&JOURNAL_MAGIC));
    fs::write(&copy, pages).unwrap();
    let copy_journal = sidecar(&copy, "-journal");
    fs::write(&copy_journal, journal).unwrap();
    transaction.rollback().unwrap();

    let recovered = LaunchLedger::open(&copy).unwrap();
    assert!(!copy_journal.try_exists().unwrap());
    assert_eq!(status(&recovered, ID_A), "UNKNOWN");
    assert_eq!(status(&recovered, ID_B), "TERMINAL");
    let unresolved = recovered.unresolved().unwrap();
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].request_id, ID_A);
    assert_eq!(unresolved[0].label, "committed unknown");
    assert!(recovered.blocked(COMMAND).unwrap());
    let rows: i64 = recovered.ledger().unwrap().db.query_row("SELECT count(*) FROM launches", [], |row| row.get(0)).unwrap();
    assert_eq!(rows, 2);
}

#[test]
fn any_failed_write_closes_the_ledger_and_preserves_unknown() {
    let path = fixture().join(LEDGER_NAME);
    let mut writer = LaunchLedger::open(&path).unwrap();
    assert_eq!(writer.reserve(ID_A, COMMAND, "program").unwrap(), ReserveOutcome::New);
    drop(writer);

    // query_only forces SQLITE_READONLY for actual writes without changing OS permissions.
    let writes: [fn(&mut LaunchLedger) -> Result<(), LedgerError>; 3] = [
        |ledger| ledger.finish(ID_A, FinishStatus::Terminal).map(drop),
        |ledger| ledger.resolve_local(ID_A).map(drop),
        |ledger| ledger.reserve(ID_B, OTHER, "program").map(drop),
    ];
    for write in writes {
        let mut ledger = LaunchLedger::open(&path).unwrap();
        ledger.ledger().unwrap().db.pragma_update(None, "query_only", true).unwrap();
        assert_eq!(write(&mut ledger), Err(LedgerError::WriteFailed));
        assert_eq!(ledger.blocked(COMMAND), Err(LedgerError::Closed));
        assert_eq!(ledger.reserve(ID_B, OTHER, "program"), Err(LedgerError::Closed));
        assert_eq!(ledger.finish(ID_A, FinishStatus::Terminal), Err(LedgerError::Closed));
        assert_eq!(ledger.resolve_local(ID_A), Err(LedgerError::Closed));
        assert_eq!(ledger.unresolved().err(), Some(LedgerError::Closed));
    }

    let ledger = LaunchLedger::open(&path).unwrap();
    assert_eq!(status(&ledger, ID_A), "UNKNOWN");
    assert!(ledger.blocked(COMMAND).unwrap());
    assert_eq!(ledger.unresolved().unwrap().len(), 1);
}

#[test]
fn debug_and_errors_omit_paths_salts_keys_and_commands() {
    let path = fixture().join(LEDGER_NAME);
    let mut ledger = LaunchLedger::open(&path).unwrap();
    let command = "fixture-command-do-not-display";
    let salt = ledger.ledger().unwrap().salt;
    let key = crypto::command_key(&salt, command.as_bytes()).unwrap();
    let open_debug = format!("{ledger:?}");
    let invalid = ledger.reserve("bad", command.as_bytes(), "program").unwrap_err();
    ledger.ledger().unwrap().db.pragma_update(None, "query_only", true).unwrap();
    let failed = ledger.reserve(ID_A, command.as_bytes(), "program").unwrap_err();
    let output = format!("{open_debug} {invalid} {invalid:?} {failed} {failed:?} {ledger:?}");
    for secret in [path.to_str().unwrap(), &crypto::hex(&salt), &key, command] {
        assert!(!output.contains(secret));
    }
}

fn set_attributes(path: &Path, attributes: u32) {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the synthetic fixture path is NUL-terminated and lives through the call.
    assert!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) } != 0, "set synthetic attributes failed");
}

#[test]
fn hidden_and_system_ancestors_follow_the_owner_storage_rules() {
    let folder = fixture();
    for (name, attributes) in [("hidden-parent", FILE_ATTRIBUTE_HIDDEN), ("system-parent", FILE_ATTRIBUTE_SYSTEM)] {
        let parent = folder.join(name);
        fs::create_dir(&parent).unwrap();
        set_attributes(&parent, attributes);
        let path = parent.join(LEDGER_NAME);
        let mut ledger = LaunchLedger::open(&path).unwrap();
        assert_eq!(ledger.reserve(ID_A, COMMAND, "program").unwrap(), ReserveOutcome::New);
        drop(ledger);
        let reopened = LaunchLedger::open(&path).unwrap();
        assert_eq!(status(&reopened, ID_A), "UNKNOWN");
        assert!(reopened.blocked(COMMAND).unwrap());
    }
}

#[test]
fn relative_parent_is_refused_by_the_parent_rules() {
    for path in [Path::new("relative-parent"), Path::new(r"\synthetic\share")] {
        assert_eq!(crate::owner_storage::pin_directory_chain(path).err(), Some(StorageError::InvalidLocation));
    }
}

#[test]
fn ancestors_stay_pinned_while_the_ledger_is_open() {
    let folder = fixture();
    let grandparent = folder.join("grandparent");
    let parent = grandparent.join("parent");
    fs::create_dir_all(&parent).unwrap();
    let ledger = LaunchLedger::open(parent.join(LEDGER_NAME)).unwrap();
    assert!(fs::rename(&parent, grandparent.join("parent-moved")).is_err());
    assert!(fs::rename(&grandparent, folder.join("grandparent-moved")).is_err());
    assert!(parent.join(LEDGER_NAME).try_exists().unwrap());
    drop(ledger);
    fs::rename(&parent, grandparent.join("parent-moved")).unwrap();
    fs::rename(&grandparent, folder.join("grandparent-moved")).unwrap();
}

#[test]
fn system_and_hard_linked_ledger_files_are_refused() {
    let folder = fixture();
    let leaf = LedgerError::InvalidPath(LedgerPathStep::Leaf { name: LeafName::Ledger, reason: UNSUPPORTED });

    let system = folder.join("system-file.sqlite");
    drop(LaunchLedger::open(&system).unwrap());
    set_attributes(&system, FILE_ATTRIBUTE_SYSTEM);
    let error = LaunchLedger::open(&system).unwrap_err();
    assert_eq!(error, leaf);
    assert_no_path_text(error, &folder);

    let linked = folder.join("linked.sqlite");
    drop(LaunchLedger::open(&linked).unwrap());
    fs::hard_link(&linked, folder.join("second-link.sqlite")).unwrap();
    let error = LaunchLedger::open(&linked).unwrap_err();
    assert_eq!(error, leaf);
    assert_no_path_text(error, &folder);
}

#[test]
#[ignore = "Windows native synthetic junction"]
fn native_junction_ancestor_is_refused_without_creating_behind_it() {
    let folder = fixture();
    let behind = folder.join("junction-target");
    fs::create_dir(&behind).unwrap();
    let junction = folder.join("junction");
    fs::create_dir(&junction).unwrap();
    make_junction(&junction, &behind).unwrap_or_else(|error| panic!("set synthetic junction: {error}"));

    let error = LaunchLedger::open(junction.join(LEDGER_NAME)).unwrap_err();
    assert_eq!(error, LedgerError::InvalidPath(LedgerPathStep::Parent(StorageError::InvalidDirectory)));
    assert_no_path_text(error, &folder);
    assert_eq!(fs::read_dir(&behind).unwrap().count(), 0);

    // Remove the junction itself first (never its target), then the empty target.
    fs::remove_dir(&junction).unwrap_or_else(|error| panic!("remove synthetic junction: {error}"));
    fs::remove_dir(&behind).unwrap_or_else(|error| panic!("remove synthetic junction target: {error}"));
}

// Copied from `src/owner_storage/tests.rs` (not an allowed file for this change).
fn make_junction(junction: &Path, target: &Path) -> std::io::Result<()> {
    use std::{
        fs::OpenOptions,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT},
        System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT,
            SystemServices::IO_REPARSE_TAG_MOUNT_POINT},
    };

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
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
