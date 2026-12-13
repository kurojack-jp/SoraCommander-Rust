use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

use rusqlite::{Connection, MAIN_DB, OpenFlags, TransactionBehavior};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

use crate::{
    owner_storage::{StorageError, fixed_volume_name, open_plain_leaf, pin_directory_chain},
    read_files::DosPath,
};

use super::{LeafName, LedgerError, LedgerPathStep, OpenLedger, crypto};

const APPLICATION_ID: u32 = 0x53435253;
const SCHEMA_VERSION: u32 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const SHARE_IO: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

const SCHEMA: [&str; 3] = [
    "CREATE TABLE meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) WITHOUT ROWID, STRICT",
    "CREATE TABLE launches (
    request_id TEXT PRIMARY KEY NOT NULL CHECK(length(request_id)=32),
    command_key TEXT NOT NULL CHECK(length(command_key)=64),
    label TEXT NOT NULL CHECK(length(label)<=128),
    instance TEXT NOT NULL CHECK(length(instance)=32),
    status TEXT NOT NULL CHECK(status IN ('UNKNOWN','TERMINAL','NOT_STARTED','RESOLVED')),
    started_at INTEGER NOT NULL
) WITHOUT ROWID, STRICT",
    "CREATE INDEX launches_unknown ON launches(command_key, status)",
];

pub(super) fn open(path: &Path) -> Result<OpenLedger, LedgerError> {
    let text = path.to_str().ok_or(LedgerError::InvalidPath(LedgerPathStep::Text))?;
    // Lexical gate on the full path: no streams, trailing dots or spaces,
    // device names or empty parts.
    let parsed = DosPath::parse(text)
        .map_err(|reason| LedgerError::InvalidPath(LedgerPathStep::Parse(reason)))?;
    let name = parsed.parts.last().ok_or(LedgerError::InvalidPath(LedgerPathStep::NoLeaf))?;
    let parent = path.parent().ok_or(LedgerError::InvalidPath(LedgerPathStep::NoLeaf))?;
    // The ancestors follow the Owner-storage parent rules (the session journal's).
    let parents = pin_directory_chain(parent)
        .map_err(|error| LedgerError::InvalidPath(LedgerPathStep::Parent(error)))?;
    let directory = parents.last()
        .ok_or(LedgerError::InvalidPath(LedgerPathStep::Parent(StorageError::InvalidLocation)))?;
    let parent_name = fixed_volume_name(directory)
        .ok_or(LedgerError::InvalidPath(LedgerPathStep::Volume))?;

    let existing = plain_file(directory, &parent_name, name, LeafName::Ledger, SHARE_IO)?;
    for (suffix, leaf) in [("-wal", LeafName::Wal), ("-shm", LeafName::Shm)] {
        let sidecar = format!("{name}{suffix}");
        if plain_file(directory, &parent_name, &sidecar, leaf, SHARE_IO | FILE_SHARE_DELETE)?.is_some() {
            return Err(LedgerError::UnexpectedSidecar);
        }
    }
    // An existing ledger may have a hot rollback journal. SQLite recovers it.
    // Share deletion so inspecting a live journal does not stop another commit.
    let journal_exists = plain_file(
        directory, &parent_name, &format!("{name}-journal"), LeafName::Journal, SHARE_IO | FILE_SHARE_DELETE,
    )?.is_some();
    if journal_exists && existing.is_none() {
        return Err(LedgerError::UnexpectedSidecar);
    }

    let instance = crypto::hex(&crypto::random::<16>()?);
    let full_path = format!("{}\\{name}", parent_name.trim_end_matches('\\'));
    let (pin, new_salt) = match existing {
        Some(file) => {
            check_header(&file)?;
            (file, None)
        }
        None => {
            let salt = crypto::random::<32>()?;
            // Atomically claim the missing name so a competing creator cannot be opened here.
            let file = File::options().write(true).create_new(true)
                .share_mode(SHARE_IO).open(&full_path)
                .map_err(|_| LedgerError::OpenFailed)?;
            (file, Some(salt))
        }
    };

    let mut db = Connection::open_with_flags(full_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| LedgerError::OpenFailed)?;
    if db.is_readonly(MAIN_DB).map_err(|_| LedgerError::OpenFailed)? {
        return Err(LedgerError::OpenFailed);
    }
    db.busy_timeout(BUSY_TIMEOUT).map_err(|_| LedgerError::OpenFailed)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(|_| LedgerError::OpenFailed)?;
    if let Some(salt) = new_salt {
        db.pragma_update(None, "journal_mode", "DELETE").map_err(|_| LedgerError::OpenFailed)?;
        create(&mut db, &salt).map_err(|_| LedgerError::WriteFailed)?;
    }
    if !matches_format(&db).map_err(|_| LedgerError::OpenFailed)? {
        return Err(LedgerError::FormatMismatch);
    }
    let salt = read_salt(&db)?;
    drop(pin);
    Ok(OpenLedger { db, salt, instance, _parents: parents })
}

fn plain_file(
    directory: &File,
    parent_name: &str,
    name: &str,
    leaf: LeafName,
    share: u32,
) -> Result<Option<File>, LedgerError> {
    open_plain_leaf(directory, parent_name, name, share)
        .map_err(|reason| LedgerError::InvalidPath(LedgerPathStep::Leaf { name: leaf, reason }))
}

fn check_header(mut file: &File) -> Result<(), LedgerError> {
    let length = file.metadata().map_err(|_| LedgerError::OpenFailed)?.len();
    if length == 0 {
        return Err(LedgerError::EmptyFile);
    }
    if length < 20 {
        return Err(LedgerError::FormatMismatch);
    }
    // SQLite can open WAL sidecars on the first database read. Inspect the
    // on-disk read/write versions before handing a WAL file to the engine.
    let mut versions = [0; 2];
    file.seek(SeekFrom::Start(18)).and_then(|_| file.read_exact(&mut versions))
        .map_err(|_| LedgerError::OpenFailed)?;
    if versions != [1, 1] {
        return Err(LedgerError::FormatMismatch);
    }
    Ok(())
}

fn create(db: &mut Connection, salt: &[u8; 32]) -> rusqlite::Result<()> {
    let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for statement in SCHEMA {
        transaction.execute(statement, [])?;
    }
    transaction.execute("INSERT INTO meta VALUES ('salt', ?)", [crypto::hex(salt)])?;
    transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    transaction.commit()
}

fn matches_format(db: &Connection) -> rusqlite::Result<bool> {
    let application_id: u32 = db.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let user_version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let mode: String = db.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if application_id != APPLICATION_ID || user_version != SCHEMA_VERSION || mode != "delete" {
        return Ok(false);
    }

    let mut schema = db.prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid")?;
    let mut entries = schema.query([])?;
    for expected in SCHEMA {
        let Some(row) = entries.next()? else { return Ok(false) };
        if row.get::<_, String>(0)? != expected {
            return Ok(false);
        }
    }
    if entries.next()?.is_some() {
        return Ok(false);
    }

    let mut integrity = db.prepare("PRAGMA integrity_check")?;
    let mut results = integrity.query([])?;
    let Some(row) = results.next()? else { return Ok(false) };
    Ok(row.get::<_, String>(0)? == "ok" && results.next()?.is_none())
}

fn read_salt(db: &Connection) -> Result<[u8; 32], LedgerError> {
    let encoded: String = db.query_row("SELECT value FROM meta WHERE key='salt'", [], |row| row.get(0))
        .map_err(|_| LedgerError::FormatMismatch)?;
    let mut salt = [0; 32];
    if encoded.len() != salt.len() * 2 || !encoded.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(LedgerError::FormatMismatch);
    }
    for (index, byte) in salt.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&encoded[index * 2..index * 2 + 2], 16)
            .map_err(|_| LedgerError::FormatMismatch)?;
    }
    Ok(salt)
}
