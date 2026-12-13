use std::{
    io,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

use crate::{
    output_archive::{ArchiveWriter, PreviousResult},
    session_journal::{JournalWriter, SessionJournal, SessionRow},
};

use super::{Job, OperationError};

pub(super) struct Journal {
    previous: Vec<SessionRow>,
    // None unless the Owner opted in to the output archive.
    previous_outputs: Option<Vec<PreviousResult>>,
    // Admission order, including a suspended child with a written checkpoint.
    // Keep the jobs available even after the service drops its own references.
    jobs: Mutex<Vec<Arc<Job>>>,
    writer: Mutex<Option<Writers>>,
    signal: Mutex<Signal>,
    changed: Condvar,
}

struct Writers {
    journal: JournalWriter,
    archive: Option<ArchiveWriter>,
}

#[derive(Default)]
struct Signal {
    pending: bool,
    draining: bool,
}

impl Journal {
    pub(super) fn new(journal: SessionJournal) -> io::Result<(Arc<Self>, JournalDrain)> {
        let (previous_outputs, archive) = journal.archive
            .map_or((None, None), |archive| (Some(archive.previous), Some(archive.writer)));
        let journal = Arc::new(Self {
            previous: journal.previous,
            previous_outputs,
            jobs: Mutex::default(),
            writer: Mutex::new(Some(Writers { journal: journal.writer, archive })),
            signal: Mutex::default(),
            changed: Condvar::new(),
        });
        let work = Arc::clone(&journal);
        let worker = thread::Builder::new().name("sora-session-journal".into()).spawn(move || work.flush_final())?;
        let drain = JournalDrain { journal: Arc::clone(&journal), worker: Some(worker) };
        Ok((journal, drain))
    }

    pub(super) fn previous(&self) -> &[SessionRow] { &self.previous }

    pub(super) fn previous_outputs(&self) -> Option<&[PreviousResult]> { self.previous_outputs.as_deref() }

    pub(super) fn archives(&self) -> bool { self.previous_outputs.is_some() }

    pub(super) fn first(self: &Arc<Self>, job: &Arc<Job>) -> Result<PendingCheckpoint, OperationError> {
        let unavailable = || OperationError::new("SessionJournalWrite");
        // Manager admission -> writer -> roster -> individual job snapshots.
        let mut writer = self.writer.lock().map_err(|_| unavailable())?;
        if self.signal.lock().map_err(|_| unavailable())?.draining {
            return Err(unavailable());
        }
        let writer = writer.as_mut().ok_or_else(unavailable)?;
        let (mut rows, _) = self.sessions().ok_or_else(unavailable)?;
        rows.push(SessionRow::from_job(&job.snapshot(), job.pid));
        writer.journal.write(&rows).map_err(|_| unavailable())?;
        if let Some(archive) = writer.archive.as_mut().filter(|_| !job.interactive()) {
            // Opt-in archive starts with a zero-byte RUNNING checkpoint. If it
            // cannot be stored, the suspended child never runs. The journal row
            // just written stays on disk until the next journal write; after a
            // restart before then it reads as INTERRUPTED_UNKNOWN (fail-closed:
            // manual inspection), although the child was discarded unresumed.
            let now = archive.now().map_err(|_| OperationError::new("OutputArchiveWrite"))?;
            archive.checkpoint(job.archive_record(now)).map_err(|_| OperationError::new("OutputArchiveWrite"))?;
        }
        self.jobs.lock().map_err(|_| unavailable())?.push(Arc::clone(job));
        Ok(PendingCheckpoint { journal: Arc::clone(self), job: Arc::clone(job), started: false })
    }

    pub(super) fn notify(&self) {
        // The supervisor never waits for file I/O or reacquires the manager.
        if let Ok(mut signal) = self.signal.lock() {
            if !signal.draining {
                signal.pending = true;
                self.changed.notify_one();
            }
        }
    }

    fn flush_final(&self) {
        loop {
            {
                let Ok(signal) = self.signal.lock() else { return };
                let Ok(mut signal) = self.changed.wait_while(signal, |signal| !signal.pending && !signal.draining)
                    else { return };
                if !signal.pending {
                    return;
                }
                signal.pending = false;
            }
            // Share the writer with admission and sample the roster after
            // acquiring it so an older snapshot cannot overwrite newer work.
            let Ok(mut writer) = self.writer.lock() else { return };
            let Some(writer) = writer.as_mut() else { return };
            if let Some((rows, jobs)) = self.sessions() {
                let _ = writer.journal.write(&rows);
                if let Some(archive) = writer.archive.as_mut() {
                    // Best effort: a failed checkpoint keeps the last stored one,
                    // and a stored RUNNING record later reads as INTERRUPTED_UNKNOWN.
                    if let Ok(now) = archive.now() {
                        let records = jobs.iter().filter(|job| !job.interactive())
                            .map(|job| job.archive_record(now)).collect();
                        let _ = archive.checkpoint_all(records);
                    }
                }
            }
        }
    }

    fn sessions(&self) -> Option<(Vec<SessionRow>, Vec<Arc<Job>>)> {
        let mut rows = Vec::new();
        let mut jobs = self.jobs.lock().ok()?;
        jobs.retain(|job| {
            if job.can_prune() {
                return false;
            }
            rows.push(SessionRow::from_job(&job.snapshot(), job.pid));
            true
        });
        Some((rows, jobs.clone()))
    }
}

#[must_use = "keep the drain guard with the Broker lease"]
pub(crate) struct JournalDrain {
    journal: Arc<Journal>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for JournalDrain {
    fn drop(&mut self) {
        {
            let mut signal = self.journal.signal.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            signal.draining = true;
            self.journal.changed.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // Also wait for any admission already inside a first write, then
        // retire the writer so future writes cannot outlive the Broker lease.
        let mut writer = self.journal.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        writer.take();
    }
}

pub(super) struct PendingCheckpoint {
    journal: Arc<Journal>,
    job: Arc<Job>,
    started: bool,
}

impl PendingCheckpoint {
    pub(super) fn started(mut self) { self.started = true; }
}

impl Drop for PendingCheckpoint {
    fn drop(&mut self) {
        if !self.started {
            if let Ok(mut jobs) = self.journal.jobs.lock() {
                jobs.retain(|job| !Arc::ptr_eq(job, &self.job));
            }
        }
    }
}
