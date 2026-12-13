//! Owner-private metadata checkpoint for manual session recovery.

use crate::{
    broker_runner::{JobSnapshot, JobStatus},
    broker_wire::lower_hex_id,
    output_archive::{ArchiveError, OutputArchive, PreviousResult},
    owner_storage::{PrivateDirectory, PrivateFileError},
};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Number, Value, json};
use std::{collections::HashSet, fmt, io::Read, marker::PhantomData, path::Path};

#[cfg(test)]
mod tests;

const NAME: &str = "owner-session-journal.json";
const MAX_SESSIONS: usize = 256;
const MAX_BYTES: usize = 65_536;
const MAX_CAPTURE: usize = 16_777_216;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalError {
    InvalidSnapshot,
    File(PrivateFileError),
    Archive(ArchiveError),
}

impl From<PrivateFileError> for JournalError {
    fn from(value: PrivateFileError) -> Self { Self::File(value) }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Status {
    Running,
    Completed,
    Failed,
    Cancelled,
    Timeout,
    OutputLimit,
    OutputIncomplete,
    Error,
    OutcomeUnknown,
    InterruptedUnknown,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionRow {
    session_id: String,
    status: Status,
    #[serde(deserialize_with = "nonnegative")]
    pid: u64,
    #[serde(deserialize_with = "exit_code")]
    exit_code: Option<Number>,
    #[serde(deserialize_with = "nonnegative")]
    captured_bytes: usize,
    output_incomplete: bool,
}

pub(crate) fn nonnegative<'de, D: Deserializer<'de>, T: TryFrom<i128>>(deserializer: D) -> Result<T, D::Error> {
    T::try_from(i128::deserialize(deserializer)?).map_err(|_| de::Error::custom("invalid journal integer"))
}

fn exit_code<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Number>, D::Error> {
    Option::<i128>::deserialize(deserializer)?.map(|code| {
        if let Ok(code) = u64::try_from(code) {
            Ok(Number::from(code))
        } else {
            i64::try_from(code).map(Number::from).map_err(|_| de::Error::custom("invalid journal exit code"))
        }
    }).transpose()
}

impl SessionRow {
    pub(crate) fn from_job(job: &JobSnapshot, pid: u32) -> Self {
        let status = match job.status {
            JobStatus::Running | JobStatus::Cancelling => Status::Running,
            JobStatus::Completed => Status::Completed,
            JobStatus::Failed => Status::Failed,
            JobStatus::Cancelled => Status::Cancelled,
            JobStatus::Timeout => Status::Timeout,
            JobStatus::OutputLimit => Status::OutputLimit,
            JobStatus::OutputIncomplete => Status::OutputIncomplete,
            JobStatus::Error => Status::Error,
            JobStatus::OutcomeUnknown => Status::OutcomeUnknown,
        };
        Self {
            session_id: job.session.wire(), status, pid: u64::from(pid),
            exit_code: job.exit_code.map(Number::from), captured_bytes: job.captured_bytes,
            output_incomplete: job.output_incomplete,
        }
    }

    fn recovery(&self, request_id: Option<&str>, archived: Option<&PreviousResult>) -> Value {
        let (origin, live) = if request_id.is_some() {
            ("CURRENT_PROCESS", true)
        } else {
            ("PREVIOUS_PROCESS", false)
        };
        let next_step = match self.status {
            Status::Running => "OBSERVE_EXISTING_SESSION",
            Status::Completed if self.exit_code.as_ref().and_then(Number::as_u64) == Some(0)
                && !self.output_incomplete => "VERIFY_EFFECTS_THEN_CONTINUE",
            Status::Completed | Status::Failed | Status::Cancelled | Status::Timeout
            | Status::OutputLimit | Status::OutputIncomplete | Status::Error => "INSPECT_RESULT_AND_EFFECTS",
            Status::OutcomeUnknown | Status::InterruptedUnknown => "INSPECT_EFFECTS_MANUALLY",
        };
        let mut row = json!({
            "session_id": self.session_id, "origin": origin, "status": self.status,
            "exit_code": self.exit_code, "output_incomplete": self.output_incomplete,
            "next_step": next_step, "auto_retry": false, "command_identified": false,
            "task_acceptance_verified": false, "live_supervision_available": live,
        });
        if let Some(id) = request_id {
            row["request_id"] = json!(id);
        }
        if let Some(archived) = archived {
            // The private archive records the original request and session.
            correlate(&mut row, archived);
            // A stale partial archive is not contradictory; differing final
            // records need manual inspection.
            let settled = |status: &Value| !matches!(status.as_str(), Some("RUNNING" | "INTERRUPTED_UNKNOWN"));
            if settled(&row["status"]) && settled(&archived.status())
                && (row["status"] != archived.status() || row["exit_code"] != json!(archived.exit_code()))
            {
                row["evidence_conflict"] = json!(true);
                row["next_step"] = json!("INSPECT_EFFECTS_MANUALLY");
            }
        }
        row
    }
}

fn correlate(row: &mut Value, archived: &PreviousResult) {
    row["request_id"] = json!(archived.request_id());
    row["archive_status"] = archived.status();
    row["archive_exit_code"] = json!(archived.exit_code());
    row["archive_saved_at"] = json!(archived.saved_at());
    row["correlation"] = json!("EXISTING_ARCHIVE_REQUEST_ID");
}

/// What `recovery_overview` may say about the output archive.
pub(crate) enum ArchiveView<'a> {
    NotEnabled,
    OwnerAuthorizationRequired,
    Available(&'a [PreviousResult]),
}

pub(crate) fn previous_reply(previous: &[SessionRow]) -> Value {
    json!({"sessions": previous, "count": previous.len()})
}

pub(crate) fn recovery_reply(
    previous: &[SessionRow], current: impl IntoIterator<Item = (SessionRow, String)>, archive: ArchiveView<'_>,
) -> Value {
    let (output_archive, correlation, archived) = match archive {
        ArchiveView::NotEnabled => ("DISABLED", "NOT_ENABLED", &[][..]),
        ArchiveView::OwnerAuthorizationRequired => ("ENABLED", "OWNER_AUTHORIZATION_REQUIRED", &[][..]),
        ArchiveView::Available(rows) => ("ENABLED", "AVAILABLE", rows),
    };
    let find = |id: &str| archived.iter().find(|item| item.session_id() == id);
    let mut rows: Vec<_> = previous.iter().map(|row| row.recovery(None, find(&row.session_id))).chain(
        current.into_iter().map(|(row, request)| row.recovery(Some(&request), None)),
    ).collect();
    for item in archived.iter().filter(|item| previous.iter().all(|row| row.session_id != item.session_id())) {
        // An archived checkpoint without a journal row shows a request ID,
        // not completion or the absence of side effects.
        let mut row = json!({
            "session_id": item.session_id(), "origin": "ARCHIVE_ONLY", "status": "OUTCOME_UNKNOWN",
            "exit_code": null, "output_incomplete": true, "next_step": "INSPECT_EFFECTS_MANUALLY",
            "auto_retry": false, "command_identified": false, "task_acceptance_verified": false,
            "live_supervision_available": false,
        });
        correlate(&mut row, item);
        rows.push(row);
    }
    json!({
        "status": "OK", "mode": "READ_ONLY_MANUAL_RECOVERY",
        "journal": "ENABLED", "output_archive": output_archive, "archive_correlation": correlation,
        "auto_retry": false,
        "after_host_restart": "CURRENT_MANAGER_IDS_UNAVAILABLE_UNLESS_INDEPENDENTLY_ANCHORED",
        "historical_end": "ADVISORY_NOT_LIVE_SUPERVISION_OR_TASK_ACCEPTANCE",
        "sessions": rows, "count": rows.len(), "identification_limit": "PREVIOUS_SESSION_ID_ONLY",
        "note": concat!("Missing END or missing session does not prove a command did ",
            "not execute. Inspect logs, command context and side effects ",
            "before submitting a distinct new Owner-approved operation."),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSnapshot {
    version: u8,
    sessions: Vec<ObjectRow>,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct ObjectRow(#[serde(deserialize_with = "object")] SessionRow);

fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    struct Object<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a journal JSON object")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(Object(PhantomData))
}

#[derive(Serialize)]
struct WriteSnapshot<'a> {
    version: u8,
    sessions: &'a [SessionRow],
}

fn validate(rows: &[SessionRow]) -> Result<(), JournalError> {
    if rows.len() > MAX_SESSIONS {
        return Err(JournalError::InvalidSnapshot);
    }
    let mut ids = HashSet::with_capacity(rows.len());
    for row in rows {
        if !lower_hex_id(&row.session_id, 48)
            || matches!(row.status, Status::InterruptedUnknown)
            || row.captured_bytes > MAX_CAPTURE
            || !ids.insert(&row.session_id)
        {
            return Err(JournalError::InvalidSnapshot);
        }
    }
    Ok(())
}

fn read_previous(raw: &[u8]) -> Result<Vec<SessionRow>, JournalError> {
    if raw.len() > MAX_BYTES {
        return Err(JournalError::InvalidSnapshot);
    }
    let raw = std::str::from_utf8(raw).map_err(|_| JournalError::InvalidSnapshot)?;
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let ReadSnapshot { version, sessions } =
        object(&mut deserializer).map_err(|_| JournalError::InvalidSnapshot)?;
    deserializer.end().map_err(|_| JournalError::InvalidSnapshot)?;
    if version != 1 {
        return Err(JournalError::InvalidSnapshot);
    }
    let mut sessions: Vec<_> = sessions.into_iter().map(|row| row.0).collect();
    validate(&sessions)?;
    for row in &mut sessions {
        if row.status == Status::Running {
            row.status = Status::InterruptedUnknown;
            row.exit_code = None;
        }
    }
    Ok(sessions)
}

fn encode(rows: &[SessionRow]) -> Result<Vec<u8>, JournalError> {
    validate(rows)?;
    let bytes = serde_json::to_vec(&WriteSnapshot { version: 1, sessions: rows })
        .map_err(|_| JournalError::InvalidSnapshot)?;
    if bytes.len() > MAX_BYTES {
        return Err(JournalError::InvalidSnapshot);
    }
    Ok(bytes)
}

#[cfg(test)]
type SyntheticWriter = Box<dyn FnMut(&[u8]) -> Result<(), JournalError> + Send>;

pub(crate) enum JournalWriter {
    Native(PrivateDirectory),
    #[cfg(test)]
    Synthetic(SyntheticWriter),
}

impl JournalWriter {
    pub(crate) fn write(&mut self, rows: &[SessionRow]) -> Result<(), JournalError> {
        let bytes = encode(rows)?;
        match self {
            Self::Native(directory) => Ok(directory.replace(NAME, &bytes)?),
            #[cfg(test)]
            Self::Synthetic(write) => write(&bytes),
        }
    }
}

pub(crate) struct SessionJournal {
    pub(crate) previous: Vec<SessionRow>,
    pub(crate) writer: JournalWriter,
    /// Present only when the Owner opted in to saving command output.
    pub(crate) archive: Option<OutputArchive>,
}

impl SessionJournal {
    pub(crate) fn open(storage: &Path, archive: bool) -> Result<Self, JournalError> {
        let directory = PrivateDirectory::open(storage)?;
        let previous = match directory.read(NAME)? {
            None => Vec::new(),
            Some(file) => {
                let mut raw = Vec::new();
                file.take((MAX_BYTES + 1) as u64).read_to_end(&mut raw).map_err(PrivateFileError::from)?;
                read_previous(&raw)?
            }
        };
        let archive = archive.then(|| OutputArchive::open(storage)).transpose().map_err(JournalError::Archive)?;
        Ok(Self { previous, writer: JournalWriter::Native(directory), archive })
    }

    #[cfg(test)]
    pub(crate) fn synthetic(raw: &[u8], write: SyntheticWriter) -> Result<Self, JournalError> {
        Ok(Self { previous: read_previous(raw)?, writer: JournalWriter::Synthetic(write), archive: None })
    }
}
