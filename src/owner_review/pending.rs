use std::{
    collections::VecDeque,
    ptr::null_mut,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

use crate::{activity::ApprovalRow, broker_runner::LaunchCommand, broker_wire::lower_hex_id};

use super::{CHILD_GRACE, DIALOG_LIMIT};

const PENDING_CAPACITY: usize = 128;
const CLAIM_TTL: Duration = Duration::from_secs(60);
const CLAIMED_TTL: Duration = DIALOG_LIMIT.saturating_add(CHILD_GRACE);
const PENDING_TTL: Duration = CLAIM_TTL.saturating_add(CLAIMED_TTL);
const RECENT_CAPACITY: usize = 1024;
const RECENT_TTL: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct PendingReview(Arc<Record>);

impl PendingReview {
    pub fn pending_id(&self) -> &str { &self.0.id }
    pub fn command(&self) -> &LaunchCommand { &self.0.command }
    /// Latest retirement time advertised at offer, including time to claim and review.
    pub fn expires_at(&self) -> Instant { self.0.expires_at }
}

struct Record {
    id: String,
    command: LaunchCommand,
    expires_at: Instant,
}

struct Live {
    review: PendingReview,
    claimed_until: Option<Instant>,
}

impl Live {
    fn is_claim(&self, claimed: &PendingReview) -> bool {
        self.claimed_until.is_some() && Arc::ptr_eq(&self.review.0, &claimed.0)
    }

    fn expires_at(&self) -> Instant {
        self.claimed_until.unwrap_or_else(|| self.review.expires_at() - CLAIMED_TTL)
    }
}

#[derive(Default)]
struct Store {
    live: Vec<Live>,
    recent: VecDeque<(PendingReview, Instant)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingError { Unavailable, Conflict, Capacity, IdUnavailable }

pub(super) enum Claim { Missing, AlreadyClaimed, Live(PendingReview), Unavailable }
pub(super) enum Consume { Expired, Live(PendingReview), Unavailable }

/// Local replay memory. Durable launch deduplication remains with JobManager.
#[derive(Default)]
pub struct PendingReviews(Mutex<Store>);

impl PendingReviews {
    pub fn create(&self, command: LaunchCommand) -> Result<PendingReview, PendingError> {
        self.create_at(command, Instant::now())
    }

    pub(super) fn create_at(&self, command: LaunchCommand, now: Instant) -> Result<PendingReview, PendingError> {
        self.create_with_id(command, now, random_id)
    }

    fn create_with_id(
        &self, command: LaunchCommand, now: Instant, generate: impl FnOnce() -> Result<String, PendingError>,
    ) -> Result<PendingReview, PendingError> {
        let mut state = self.0.lock().map_err(|_| PendingError::Unavailable)?;
        // An open dialog still needs to retire its raw record when its timer wins.
        state.live.retain(|live| live.claimed_until.is_some() || now < live.expires_at());
        state.recent.retain(|(_, admitted)| now < *admitted + RECENT_TTL);
        let existing = state.live.iter().map(|live| &live.review)
            .chain(state.recent.iter().map(|(review, _)| review))
            .find(|review| review.command().request_id() == command.request_id());
        if let Some(review) = existing {
            return if review.command() == &command { Ok(review.clone()) } else { Err(PendingError::Conflict) };
        }
        if state.live.len() >= PENDING_CAPACITY {
            return Err(PendingError::Capacity);
        }
        let id = generate()?;
        if !lower_hex_id(&id, 32) || state.live.iter().any(|live| live.review.pending_id() == id)
            || state.recent.iter().any(|(review, _)| review.pending_id() == id)
        {
            return Err(PendingError::IdUnavailable);
        }
        let review = PendingReview(Arc::new(Record { id, command, expires_at: now + PENDING_TTL }));
        state.live.push(Live { review: review.clone(), claimed_until: None });
        if state.recent.len() == RECENT_CAPACITY {
            state.recent.pop_front();
        }
        state.recent.push_back((review.clone(), now));
        Ok(review)
    }

    pub fn pending(&self) -> Result<Vec<PendingReview>, PendingError> {
        self.pending_at(Instant::now())
    }

    pub(crate) fn recent(&self, matches: impl Fn(&PendingReview) -> bool) -> Result<Option<PendingReview>, PendingError> {
        let state = self.0.lock().map_err(|_| PendingError::Unavailable)?;
        let now = Instant::now();
        Ok(state.live.iter().map(|live| &live.review)
            .chain(state.recent.iter().filter(|(_, admitted)| now < *admitted + RECENT_TTL).map(|(review, _)| review))
            .find(|review| matches(review)).cloned())
    }

    pub(crate) fn activity_snapshot(&self) -> Result<Vec<ApprovalRow>, PendingError> {
        self.activity_snapshot_with(Instant::now)
    }

    fn activity_snapshot_with(&self, clock: impl FnOnce() -> Instant) -> Result<Vec<ApprovalRow>, PendingError> {
        let state = self.0.lock().map_err(|_| PendingError::Unavailable)?;
        let now = clock();
        Ok(state.recent.iter().filter(|(_, admitted)| now < *admitted + RECENT_TTL)
            .map(|(review, _)| {
                let active = state.live.iter().any(|live| now < live.expires_at() && Arc::ptr_eq(&live.review.0, &review.0));
                (review.command().request_id().to_owned(), review.pending_id().to_owned(), active)
            }).collect())
    }

    pub(crate) fn is_live(&self, id: &str) -> Result<bool, PendingError> {
        let state = self.0.lock().map_err(|_| PendingError::Unavailable)?;
        Ok(state.live.iter().any(|live| live.review.pending_id() == id && Instant::now() < live.expires_at()))
    }

    pub(super) fn pending_at(&self, now: Instant) -> Result<Vec<PendingReview>, PendingError> {
        let state = self.0.lock().map_err(|_| PendingError::Unavailable)?;
        Ok(state.live.iter().filter(|live| now < live.expires_at()).map(|live| live.review.clone()).collect())
    }

    /// Retire even if its deadline passed while the dialog was closing.
    pub fn reject(&self, id: &str) -> Result<(), PendingError> {
        self.remove(|live| live.review.pending_id() == id).map(|_| ())
    }

    pub(super) fn claim(&self, id: &str, now: Instant) -> Claim {
        let Ok(mut state) = self.0.lock() else { return Claim::Unavailable };
        let Some(live) = state.live.iter_mut().find(|live| live.review.pending_id() == id && now < live.expires_at()) else {
            return Claim::Missing;
        };
        if live.claimed_until.is_some() {
            return Claim::AlreadyClaimed;
        }
        live.claimed_until = Some(now + CLAIMED_TTL);
        Claim::Live(live.review.clone())
    }

    pub(super) fn has_claim(&self, claimed: &PendingReview) -> bool {
        self.0.lock().is_ok_and(|state| state.live.iter().any(|live| live.is_claim(claimed)))
    }

    pub(super) fn reject_claim(&self, claimed: &PendingReview) -> Result<(), PendingError> {
        self.remove(|live| live.is_claim(claimed)).map(|_| ())
    }

    pub(super) fn consume(&self, claimed: &PendingReview, now: Instant) -> Consume {
        let Ok(live) = self.remove(|live| live.is_claim(claimed)) else { return Consume::Unavailable };
        if now >= live.expires_at() { Consume::Expired } else { Consume::Live(live.review) }
    }

    fn remove(&self, matches: impl FnMut(&Live) -> bool) -> Result<Live, PendingError> {
        let mut state = self.0.lock().map_err(|_| PendingError::Unavailable)?;
        let index = state.live.iter().position(matches).ok_or(PendingError::Unavailable)?;
        Ok(state.live.remove(index))
    }
}

fn random_id() -> Result<String, PendingError> {
    let mut bytes = [0u8; 16];
    // SAFETY: the system-preferred provider needs no handle; the buffer has 16 writable bytes.
    let status = unsafe {
        BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status != 0 {
        return Err(PendingError::IdUnavailable);
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
#[path = "pending_tests.rs"]
mod tests;
