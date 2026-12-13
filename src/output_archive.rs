//! Opt-in, Owner-private output archive for manual recovery after a restart.
//!
//! Data only: never an Owner grant, an execution ledger or a replay source.
//! Saved stdout/stderr may hold secrets, so the Broker reads it back only
//! after verifying the local Owner on every request. Python reference:
//! `offline_result_archive.py` (format v1, same bounds).

use crate::{
    broker_runner::{JobSnapshot, JobStatus},
    broker_wire::lower_hex_id,
    owner_storage::{PrivateDirectory, PrivateFileError},
    session_journal::nonnegative,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};
use std::{collections::HashSet, io::Read, path::Path, time::{SystemTime, UNIX_EPOCH}};

#[cfg(test)]
mod tests;

pub(crate) const NAME: &str = "owner-output-archive.json";
pub(crate) const MAX_CAPTURE: usize = 8192;
const MAX_RECORDS: usize = 32;
const MAX_BYTES: usize = 512 * 1024;
const MAX_AGE: u64 = 7 * 86_400;
const MAX_CHUNKS: usize = 128;
const MAX_CAPTURED: u64 = 65_536;
const FUTURE_SLACK: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveError {
    Invalid,
    Conflict,
    Clock,
    File(PrivateFileError),
}

impl From<PrivateFileError> for ArchiveError {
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
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Stream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Chunk {
    #[serde(deserialize_with = "nonnegative")]
    offset: u64,
    stream: Stream,
    data_base64: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    request_id: String,
    session_id: String,
    status: Status,
    #[serde(deserialize_with = "exit_code")]
    exit_code: Option<i64>,
    #[serde(deserialize_with = "nonnegative")]
    captured_bytes: u64,
    output_incomplete: bool,
    #[serde(deserialize_with = "nonnegative")]
    saved_at: u64,
    chunks: Vec<Chunk>,
    archived_truncated: bool,
}

fn exit_code<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    Option::<i128>::deserialize(deserializer)?
        .map(|code| i64::try_from(code).map_err(|_| de::Error::custom("invalid archive exit code")))
        .transpose()
}

impl Record {
    /// A bounded prefix of a live job: adjacent same-stream pieces coalesce,
    /// and at most 128 pieces or 8 KiB are kept, as in Python.
    pub(crate) fn from_job<'a>(
        job: &JobSnapshot, pieces: impl IntoIterator<Item = (bool, &'a [u8])>, saved_at: u64,
    ) -> Self {
        let mut grouped: Vec<(Stream, Vec<u8>)> = Vec::new();
        let mut archived = 0;
        for (stdout, bytes) in pieces {
            if archived >= MAX_CAPTURE {
                break;
            }
            let data = &bytes[..bytes.len().min(MAX_CAPTURE - archived)];
            if data.is_empty() {
                continue;
            }
            let stream = if stdout { Stream::Stdout } else { Stream::Stderr };
            if let Some((_, buffer)) = grouped.last_mut().filter(|(last, _)| *last == stream) {
                buffer.extend_from_slice(data);
            } else if grouped.len() < MAX_CHUNKS {
                grouped.push((stream, data.to_vec()));
            } else {
                break;
            }
            archived += data.len();
        }
        let mut offset = 0;
        let chunks = grouped.into_iter().map(|(stream, data)| {
            let chunk = Chunk { offset, stream, data_base64: STANDARD.encode(&data) };
            offset += data.len() as u64;
            chunk
        }).collect();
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
            request_id: job.request_id.clone(), session_id: job.session.wire(), status,
            exit_code: if status == Status::Running { None } else { job.exit_code.map(i64::from) },
            captured_bytes: job.captured_bytes as u64,
            output_incomplete: job.output_incomplete || job.overflow,
            saved_at, chunks, archived_truncated: job.captured_bytes > archived,
        }
    }

    /// Validate precisely and return the decoded stream-labelled bytes.
    fn decoded(&self) -> Result<Vec<(Stream, u8)>, ArchiveError> {
        let invalid = Err(ArchiveError::Invalid);
        if !lower_hex_id(&self.request_id, 32) || !lower_hex_id(&self.session_id, 48)
            || self.exit_code.is_some_and(|code| !(-(1_i64 << 31)..=(1_i64 << 32) - 1).contains(&code))
            || self.captured_bytes > MAX_CAPTURED
            || !(1..1_u64 << 63).contains(&self.saved_at)
            || (self.status == Status::Running && self.exit_code.is_some())
            // Recorded success requires an observed zero exit, as in Python.
            || (self.status == Status::Completed && self.exit_code != Some(0))
            || self.chunks.len() > MAX_CHUNKS
        {
            return invalid;
        }
        let mut pairs = Vec::new();
        for chunk in &self.chunks {
            if chunk.offset != pairs.len() as u64 {
                return invalid;
            }
            let Ok(raw) = STANDARD.decode(&chunk.data_base64) else { return invalid };
            if raw.is_empty() || pairs.len() + raw.len() > MAX_CAPTURE {
                return invalid;
            }
            pairs.extend(raw.into_iter().map(|byte| (chunk.stream, byte)));
        }
        let total = pairs.len() as u64;
        if total > self.captured_bytes || (total < self.captured_bytes && !self.archived_truncated) {
            return invalid;
        }
        Ok(pairs)
    }

    fn terminal(&self) -> bool { self.status != Status::Running }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFile {
    version: u8,
    results: Vec<Record>,
}

#[derive(Serialize)]
struct WriteFile<'a> {
    version: u8,
    results: &'a [Record],
}

fn load(raw: &[u8]) -> Result<Vec<Record>, ArchiveError> {
    if raw.len() > MAX_BYTES {
        return Err(ArchiveError::Invalid);
    }
    let raw = std::str::from_utf8(raw).map_err(|_| ArchiveError::Invalid)?;
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let ReadFile { version, results } = ReadFile::deserialize(&mut deserializer).map_err(|_| ArchiveError::Invalid)?;
    deserializer.end().map_err(|_| ArchiveError::Invalid)?;
    if version != 1 || results.len() > MAX_RECORDS {
        return Err(ArchiveError::Invalid);
    }
    let mut sessions = HashSet::with_capacity(results.len());
    for record in &results {
        record.decoded()?;
        if !sessions.insert(record.session_id.as_str()) {
            return Err(ArchiveError::Invalid);
        }
    }
    Ok(results)
}

/// A detached read-only copy of a previous Broker's archived result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviousResult(Record);

impl PreviousResult {
    pub(crate) fn session_id(&self) -> &str { &self.0.session_id }

    pub(crate) fn request_id(&self) -> &str { &self.0.request_id }

    pub(crate) fn interrupted(&self) -> bool { self.0.status == Status::Running }

    pub(crate) fn status(&self) -> Value {
        if self.interrupted() { json!("INTERRUPTED_UNKNOWN") } else { json!(self.0.status) }
    }

    pub(crate) fn exit_code(&self) -> Option<i64> { self.0.exit_code }

    pub(crate) fn saved_at(&self) -> u64 { self.0.saved_at }

    fn metadata(&self) -> Value {
        let record = &self.0;
        json!({
            "request_id": record.request_id, "session_id": record.session_id, "status": self.status(),
            "exit_code": record.exit_code, "captured_bytes": record.captured_bytes,
            "output_incomplete": record.output_incomplete || self.interrupted(),
            "saved_at": record.saved_at, "archived_truncated": record.archived_truncated,
            // Rust stores no command identity; the archive never names a command.
            "command_identified": false,
        })
    }

    fn with_output(&self) -> Value {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        for chunk in &self.0.chunks {
            let raw = STANDARD.decode(&chunk.data_base64).unwrap_or_default();
            if chunk.stream == Stream::Stdout { stdout.extend(raw) } else { stderr.extend(raw) }
        }
        let mut reply = self.metadata();
        reply["chunks"] = json!(self.0.chunks);
        reply["stdout"] = json!(String::from_utf8_lossy(&stdout));
        reply["stderr"] = json!(String::from_utf8_lossy(&stderr));
        reply
    }
}

fn read_previous(raw: &[u8], now: u64) -> Result<Vec<PreviousResult>, ArchiveError> {
    let mut rows = Vec::new();
    for record in load(raw)? {
        // A future-dated record is no proof of completion: manual review.
        if record.saved_at > now.saturating_add(FUTURE_SLACK) {
            return Err(ArchiveError::Clock);
        }
        if now.saturating_sub(record.saved_at) <= MAX_AGE {
            rows.push(PreviousResult(record));
        }
    }
    Ok(rows)
}

/// Reply for `previous_output`. The caller has already verified the Owner.
pub(crate) fn previous_output_reply(previous: &[PreviousResult], session_id: Option<&str>) -> Value {
    match session_id {
        None => json!({"status": "OK", "sessions": previous.iter().map(PreviousResult::metadata).collect::<Vec<_>>(),
            "count": previous.len()}),
        Some(id) => previous.iter().find(|row| row.session_id() == id)
            .map_or_else(|| json!({"status": "UNKNOWN", "session_id": id}), PreviousResult::with_output),
    }
}

fn unix_now() -> Result<u64, ArchiveError> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| ArchiveError::Clock)?.as_secs();
    if now == 0 { Err(ArchiveError::Clock) } else { Ok(now) }
}

type Clock = Box<dyn Fn() -> Result<u64, ArchiveError> + Send>;

#[cfg(test)]
type SyntheticSink = Box<dyn FnMut(&[u8]) -> Result<(), ArchiveError> + Send>;

enum Sink {
    Native(PrivateDirectory),
    #[cfg(test)]
    Synthetic(SyntheticSink),
}

/// Serialized by the Broker's journal writer lock and the Owner lease.
pub(crate) struct ArchiveWriter {
    history: Vec<Record>,
    sink: Sink,
    clock: Clock,
}

impl ArchiveWriter {
    pub(crate) fn now(&self) -> Result<u64, ArchiveError> { (self.clock)() }

    /// Write one checkpoint; it must be stored, or the caller fails closed.
    pub(crate) fn checkpoint(&mut self, record: Record) -> Result<(), ArchiveError> {
        let now = self.now()?;
        let mut history = self.history.clone();
        merge(&mut history, record, now)?;
        self.store(history, now)
    }

    /// Best effort: an entry that cannot be merged keeps its previous record.
    pub(crate) fn checkpoint_all(&mut self, records: Vec<Record>) -> Result<(), ArchiveError> {
        let now = self.now()?;
        let mut history = self.history.clone();
        for record in records {
            let mut candidate = history.clone();
            if merge(&mut candidate, record, now).is_ok() {
                history = candidate;
            }
        }
        if history == self.history { Ok(()) } else { self.store(history, now) }
    }

    fn store(&mut self, mut history: Vec<Record>, now: u64) -> Result<(), ArchiveError> {
        history.retain(|old| now.saturating_sub(old.saved_at) <= MAX_AGE);
        let bytes = serde_json::to_vec(&WriteFile { version: 1, results: &history })
            .map_err(|_| ArchiveError::Invalid)?;
        if bytes.len() > MAX_BYTES || !bytes.is_ascii() {
            return Err(ArchiveError::Invalid);
        }
        match &mut self.sink {
            Sink::Native(directory) => directory.replace(NAME, &bytes)?,
            #[cfg(test)]
            Sink::Synthetic(write) => write(&bytes)?,
        }
        self.history = history;
        Ok(())
    }
}

fn merge(history: &mut Vec<Record>, item: Record, now: u64) -> Result<(), ArchiveError> {
    let pairs = item.decoded()?;
    if item.saved_at > now.saturating_add(FUTURE_SLACK) {
        return Err(ArchiveError::Clock);
    }
    if let Some(previous) = history.iter().find(|old| old.session_id == item.session_id) {
        // An unchanged record keeps its saved time: saved_at means "last changed".
        if *previous == (Record { saved_at: previous.saved_at, ..item.clone() }) {
            return Ok(());
        }
        if previous.request_id != item.request_id || previous.saved_at > item.saved_at
            || previous.captured_bytes > item.captured_bytes
            || (previous.terminal() && (item.status != previous.status || item.exit_code != previous.exit_code))
        {
            return Err(ArchiveError::Conflict);
        }
        // Saved bytes and their stream are immutable recovery evidence.
        let old = previous.decoded()?;
        if pairs.len() < old.len() || pairs[..old.len()] != old[..] {
            return Err(ArchiveError::Conflict);
        }
    }
    history.retain(|old| old.session_id != item.session_id);
    history.push(item);
    history.sort_by(|a, b| (a.saved_at, &a.session_id).cmp(&(b.saved_at, &b.session_id)));
    let excess = history.len().saturating_sub(MAX_RECORDS);
    history.drain(..excess);
    Ok(())
}

/// The previous results and the writer for this Broker.
pub(crate) struct OutputArchive {
    pub(crate) previous: Vec<PreviousResult>,
    pub(crate) writer: ArchiveWriter,
}

impl OutputArchive {
    pub(crate) fn open(storage: &Path) -> Result<Self, ArchiveError> {
        let directory = PrivateDirectory::open(storage)?;
        let raw = match directory.read(NAME)? {
            None => None,
            Some(file) => {
                let mut raw = Vec::new();
                file.take((MAX_BYTES + 1) as u64).read_to_end(&mut raw).map_err(PrivateFileError::from)?;
                Some(raw)
            }
        };
        Self::from_raw(raw.as_deref(), Sink::Native(directory), Box::new(unix_now))
    }

    fn from_raw(raw: Option<&[u8]>, sink: Sink, clock: Clock) -> Result<Self, ArchiveError> {
        let now = clock()?;
        let (history, previous) = match raw {
            None => (Vec::new(), Vec::new()),
            Some(raw) => (load(raw)?, read_previous(raw, now)?),
        };
        Ok(Self { previous, writer: ArchiveWriter { history, sink, clock } })
    }

    #[cfg(test)]
    pub(crate) fn synthetic(raw: Option<&[u8]>, clock: Clock, sink: SyntheticSink) -> Result<Self, ArchiveError> {
        Self::from_raw(raw, Sink::Synthetic(sink), clock)
    }
}
