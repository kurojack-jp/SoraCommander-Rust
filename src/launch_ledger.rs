//! Local Phase B launch records. The Broker lease and Owner console belong to cutover.

mod crypto;
mod storage;
#[cfg(test)]
mod tests;

use std::{fmt, path::Path};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::owner_storage::StorageError;

pub const LEDGER_NAME: &str = "rust-launch-ledger.sqlite";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerError {
    InvalidPath(LedgerPathStep),
    EmptyFile,
    UnexpectedSidecar,
    FormatMismatch,
    OpenFailed,
    CryptoFailed,
    InvalidRequestId,
    ReadFailed,
    WriteFailed,
    Closed,
}

impl fmt::Display for LedgerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "launch ledger: {self:?}")
    }
}

impl std::error::Error for LedgerError {}

/// The ledger path step that failed. Reasons are fixed texts or path-free
/// codes; no path, component name, SID or user name is kept here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerPathStep {
    /// The path is not UTF-8.
    Text,
    /// `DosPath::parse` rejected the path.
    Parse(&'static str),
    /// The path has no file name component.
    NoLeaf,
    /// The parent directory chain failed the Owner-storage parent rules.
    Parent(StorageError),
    /// The pinned parent is not on a local fixed volume with a GUID name.
    Volume,
    /// The ledger file or one of its SQLite sidecars could not be opened.
    Leaf { name: LeafName, reason: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafName {
    Ledger,
    Wal,
    Shm,
    Journal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveOutcome {
    New,
    SameRun,
    Used,
    Conflict,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishStatus {
    Terminal,
    NotStarted,
}

pub struct UnresolvedLaunch {
    pub request_id: String,
    pub label: String,
    pub started_at: i64,
}

pub struct LaunchLedger {
    opened: Option<OpenLedger>,
}

struct OpenLedger {
    db: Connection,
    salt: [u8; 32],
    instance: String,
    // Keep SQLite's directory names stable while it opens sidecars by name:
    // the pinned ancestors are held without delete sharing for the ledger's life.
    _parents: Vec<std::fs::File>,
}

impl fmt::Debug for LaunchLedger {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("LaunchLedger").finish_non_exhaustive()
    }
}

impl LaunchLedger {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LedgerError> {
        Ok(Self { opened: Some(storage::open(path.as_ref())?) })
    }

    pub fn blocked(&self, command: &[u8]) -> Result<bool, LedgerError> {
        let ledger = self.ledger()?;
        let key = crypto::command_key(&ledger.salt, command)?;
        has_prior_unknown(&ledger.db, &key, &ledger.instance).map_err(|_| LedgerError::ReadFailed)
    }

    /// A `New` reservation is committed as `UNKNOWN` before this returns.
    pub fn reserve(
        &mut self,
        request_id: &str,
        command: &[u8],
        label: &str,
    ) -> Result<ReserveOutcome, LedgerError> {
        let ledger = self.ledger()?;
        validate_request_id(request_id)?;
        let key = crypto::command_key(&ledger.salt, command)?;
        let label: String = label.chars().take(128).collect();

        self.write(|ledger| {
            let transaction = ledger.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = transaction.query_row(
                "SELECT command_key,instance FROM launches WHERE request_id=?",
                [request_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            ).optional()?;
            let outcome = match existing {
                Some((previous_key, _)) if previous_key != key => ReserveOutcome::Conflict,
                Some((_, instance)) if instance == ledger.instance => ReserveOutcome::SameRun,
                Some(_) => ReserveOutcome::Used,
                None if has_prior_unknown(&transaction, &key, &ledger.instance)? => ReserveOutcome::Blocked,
                None => {
                    transaction.execute(
                        "INSERT INTO launches VALUES (?,?,?,?,'UNKNOWN',unixepoch())",
                        params![request_id, key, label, ledger.instance],
                    )?;
                    ReserveOutcome::New
                }
            };
            transaction.commit()?;
            Ok(outcome)
        })
    }

    /// Reports a successful durable statement, including a no-op for a valid ID.
    pub fn finish(&mut self, request_id: &str, status: FinishStatus) -> Result<bool, LedgerError> {
        self.ledger()?;
        validate_request_id(request_id)?;
        let status = match status {
            FinishStatus::Terminal => "TERMINAL",
            FinishStatus::NotStarted => "NOT_STARTED",
        };
        self.write(|ledger| {
            ledger.db.execute(
                "UPDATE launches SET status=? WHERE request_id=? AND status='UNKNOWN'",
                params![status, request_id],
            )?;
            Ok(true)
        })
    }

    pub fn unresolved(&self) -> Result<Vec<UnresolvedLaunch>, LedgerError> {
        let ledger = self.ledger()?;
        let read = || {
            let mut statement = ledger.db.prepare(
                "SELECT request_id,label,started_at FROM launches \
                 WHERE status='UNKNOWN' AND instance<>? ORDER BY started_at",
            )?;
            statement.query_map([&ledger.instance], |row| {
                Ok(UnresolvedLaunch {
                    request_id: row.get(0)?,
                    label: row.get(1)?,
                    started_at: row.get(2)?,
                })
            })?.collect::<rusqlite::Result<Vec<_>>>()
        };
        read().map_err(|_| LedgerError::ReadFailed)
    }

    /// Clears an earlier instance's `UNKNOWN` row after the caller's local review.
    pub fn resolve_local(&mut self, request_id: &str) -> Result<bool, LedgerError> {
        self.ledger()?;
        validate_request_id(request_id)?;
        self.write(|ledger| {
            let changed = ledger.db.execute(
                "UPDATE launches SET status='RESOLVED' WHERE request_id=? \
                 AND status='UNKNOWN' AND instance<>?",
                params![request_id, ledger.instance],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn close(&mut self) {
        self.opened = None;
    }

    fn ledger(&self) -> Result<&OpenLedger, LedgerError> {
        self.opened.as_ref().ok_or(LedgerError::Closed)
    }

    fn write<T>(
        &mut self,
        operation: impl FnOnce(&mut OpenLedger) -> rusqlite::Result<T>,
    ) -> Result<T, LedgerError> {
        let ledger = self.opened.as_mut().ok_or(LedgerError::Closed)?;
        match operation(ledger) {
            Ok(value) => Ok(value),
            Err(_) => {
                self.close();
                Err(LedgerError::WriteFailed)
            }
        }
    }
}

fn validate_request_id(request_id: &str) -> Result<(), LedgerError> {
    if request_id.len() == 32 && request_id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(LedgerError::InvalidRequestId)
    }
}

fn has_prior_unknown(db: &Connection, key: &str, instance: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT 1 FROM launches WHERE command_key=? AND status='UNKNOWN' AND instance<>? LIMIT 1",
        [key, instance],
        |_| Ok(()),
    ).optional().map(|row| row.is_some())
}
