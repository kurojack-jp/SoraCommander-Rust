// Bounded side channel, independent of command, window and approval results.
use super::*;
use crate::{broker_link::OwnerEvidence, window_action_receipts::{Reason, Status, WindowReceipt}};
use std::{panic::{catch_unwind, AssertUnwindSafe}, path::PathBuf,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}}, thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

const STOP: Duration = Duration::from_millis(500);

enum LeaseSource {
    Owner(OwnerEvidence),
    #[cfg(test)]
    Fixture(String),
}

trait StoredRow: ReceiptRow + Send + 'static {
    const WINDOW: bool;
    const LEAF: &'static str;
    const THREAD: &'static str;
    fn owner_lease(owner: &OwnerEvidence) -> Result<OwnerLease, ()>;
}
impl StoredRow for Receipt {
    const WINDOW: bool = false;
    const LEAF: &'static str = LEAF;
    const THREAD: &'static str = "command-receipts";
    fn owner_lease(owner: &OwnerEvidence) -> Result<OwnerLease, ()> {
        OwnerLease::acquire_command_receipts(owner).map_err(|_| ())
    }
}
impl StoredRow for WindowReceipt {
    const WINDOW: bool = true;
    const LEAF: &'static str = "window-action-receipts-v1.json";
    const THREAD: &'static str = "window-action-receipts";
    fn owner_lease(owner: &OwnerEvidence) -> Result<OwnerLease, ()> {
        OwnerLease::acquire_window_action_receipts(owner).map_err(|_| ())
    }
}

struct Location {
    path: PathBuf,
    lease: LeaseSource,
}
impl Location {
    fn acquire<R: StoredRow>(&self) -> Result<OwnerLease, ()> {
        match &self.lease {
            LeaseSource::Owner(owner) => R::owner_lease(owner),
            #[cfg(test)]
            LeaseSource::Fixture(name) => OwnerLease::acquire_synthetic(name).map_err(|_| ()),
        }
    }
}

struct State<R> {
    tx: Option<SyncSender<R>>,
    pending: usize,
    failed: usize,
    window_submissions: Option<Arc<AtomicUsize>>,
    window_saved: usize,
    deadline: Option<Instant>,
    frozen: Option<usize>,
    #[cfg(test)]
    published: usize,
}
impl<R> State<R> {
    fn count(&self) -> usize {
        match &self.window_submissions {
            Some(submissions) => submissions.load(Ordering::Relaxed).saturating_sub(self.window_saved),
            None => self.failed.saturating_add(self.pending),
        }
    }
    fn freeze_if_expired(&mut self) -> bool {
        if self.deadline.is_some_and(|at| Instant::now() >= at) {
            if self.frozen.is_none() { self.frozen = Some(self.count()); }
            true
        } else { false }
    }

    fn submit(&mut self, row: Option<R>) {
        self.freeze_if_expired();
        let queued = match (self.tx.as_ref(), row) {
            (Some(tx), Some(row)) => tx.try_send(row).is_ok(),
            _ => false,
        };
        if queued { self.pending += 1; }
        else { self.failed = self.failed.saturating_add(1); }
    }
}

struct WindowAdmission<R> {
    // Only submit and close take this lock. The disk writer never takes it.
    tx: Mutex<Option<SyncSender<R>>>,
    submissions: Arc<AtomicUsize>,
}

#[derive(Clone)]
pub(crate) struct Ingress<R = Receipt> {
    state: Arc<Mutex<State<R>>>,
    window: Option<Arc<WindowAdmission<R>>>,
    location: Option<Arc<Location>>,
}

fn now() -> Result<u64, ()> { Ok(SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| ())?.as_secs()) }

impl<R> Ingress<R> {
    fn new(location: Option<Arc<Location>>, window_channel: bool) -> (Self, Receiver<R>) {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let (command, window) = if window_channel {
            (None, Some(Arc::new(WindowAdmission {
                tx: Mutex::new(Some(tx)), submissions: Arc::new(AtomicUsize::new(0)),
            })))
        } else { (Some(tx), None) };
        let window_submissions = window.as_ref().map(|w| Arc::clone(&w.submissions));
        (Self { state: Arc::new(Mutex::new(State { tx: command, pending: 0, failed: 0, window_submissions,
            window_saved: 0, deadline: None, frozen: None, #[cfg(test)] published: 0 })), window, location }, rx)
    }

    fn close_at(&self, deadline: Instant) -> Instant {
        if let Some(window) = &self.window {
            let mut tx = window.tx.lock().unwrap_or_else(|p| p.into_inner());
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            tx.take();
            return *state.deadline.get_or_insert(deadline);
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.tx.take();
        *state.deadline.get_or_insert(deadline)
    }
}

impl Ingress {
    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, Receiver<Receipt>) { Self::new(None, false) }

    pub(crate) fn submit(&self, id: &str, outcome: Outcome) {
        let row = now().ok().and_then(|n| Receipt::new(id, outcome, n).ok());
        self.state.lock().unwrap_or_else(|p| p.into_inner()).submit(row);
    }
}

impl Ingress<WindowReceipt> {
    #[cfg(test)]
    pub(crate) fn window_for_test() -> (Self, Receiver<WindowReceipt>) { Self::new(None, true) }

    pub(crate) fn submit_window(&self, id: &str, status: Status, reason: Option<Reason>) {
        let Some(window) = &self.window else { return; };
        let row = now().ok().and_then(|n| WindowReceipt::new(id, status, reason, n).ok());
        // Every submission is counted once, including rejected/full/closed sends.
        // Only a successful disk result later subtracts it; no writer lock here.
        let _ = window.submissions.try_update(Ordering::Relaxed, Ordering::Relaxed,
            |n| Some(n.saturating_add(1)));
        if let (Some(row), Ok(gate)) = (row, window.tx.try_lock()) {
            if let Some(tx) = gate.as_ref() { let _ = tx.try_send(row); }
        }
    }
}

#[allow(private_bounds)] // StoredRow binds the leaf and lease; callers see concrete row types.
impl<R: StoredRow> Ingress<R> {
    pub(crate) fn lookup(&self, id: &str) -> Result<Option<R>, ()> {
        let location = self.location.as_deref().ok_or(())?;
        let lease = location.acquire::<R>()?;
        let store = NativeSnapshot::open_leaf(&location.path, &lease, R::LEAF).map_err(|_| ())?;
        let now = now()?;
        let rows = load_rows::<R>(&store, now).map_err(|_| ())?;
        Ok(rows.find_row(id, now).map_err(|_| ())?.cloned())
    }
}

fn load_rows<R: ReceiptRow>(store: &impl Snapshot, now: u64) -> Result<Receipts<R>, StoreError> {
    match store.read_published()? {
        Some(bytes) => Ok(Receipts::decode_rows(&bytes, now)?),
        None => Ok(Receipts::default()),
    }
}

fn save_one<R: ReceiptRow>(store: &mut impl Snapshot, row: R, now: u64) -> Result<(), StoreError> {
    let mut rows = load_rows(store, now)?;
    match rows.insert_row(row, now)? {
        RecordResult::Inserted => store.publish(&rows.encode_rows(now)?),
        RecordResult::AlreadyRecorded => Ok(()),
        RecordResult::NotRetained => Err(Hold::InvalidClock.into()),
    }
}

pub(crate) struct Worker<R = Receipt> { ingress: Ingress<R>, done: Receiver<()> }

impl Worker {
    pub(crate) fn start(storage: PathBuf, owner: OwnerEvidence) -> (Self, Ingress) {
        Self::start_at(storage, LeaseSource::Owner(owner))
    }
    #[cfg(test)]
    pub(crate) fn start_native_fixture(storage: PathBuf, lease_name: String) -> (Self, Ingress) {
        Self::start_at(storage, LeaseSource::Fixture(lease_name))
    }
    #[cfg(test)]
    fn spawn(location: Option<Arc<Location>>, save: impl FnMut(Receipt) -> Result<(), ()> + Send + 'static)
        -> (Self, Ingress)
    {
        Self::spawn_for(location, save)
    }
    pub(crate) fn close(&self) { self.ingress.close_at(Instant::now() + STOP); }
}
impl Worker<WindowReceipt> {
    pub(crate) fn close_window(&self) { self.ingress.close_at(Instant::now() + STOP); }

    pub(crate) fn start_window(storage: PathBuf, owner: OwnerEvidence) -> (Self, Ingress<WindowReceipt>) {
        Self::start_at(storage, LeaseSource::Owner(owner))
    }
    #[cfg(test)]
    pub(crate) fn start_window_fixture(storage: PathBuf, lease_name: String) -> (Self, Ingress<WindowReceipt>) {
        Self::start_at(storage, LeaseSource::Fixture(lease_name))
    }
}

#[allow(private_bounds)] // Concrete start methods are the only public constructors.
impl<R: StoredRow> Worker<R> {
    fn start_at(storage: PathBuf, lease: LeaseSource) -> (Self, Ingress<R>) {
        let location = Arc::new(Location { path: storage, lease });
        Self::spawn_for(Some(location.clone()), move |row| {
            let lease = location.acquire::<R>()?;
            let mut store = NativeSnapshot::open_leaf(&location.path, &lease, R::LEAF).map_err(|_| ())?;
            save_one(&mut store, row, now()?).map_err(|_| ())
        })
    }

    fn spawn_for(location: Option<Arc<Location>>, mut save: impl FnMut(R) -> Result<(), ()> + Send + 'static)
        -> (Self, Ingress<R>)
    {
        let (ingress, rx) = Ingress::new(location, R::WINDOW);
        let state = ingress.state.clone();
        let (tx, done) = mpsc::sync_channel(1);
        let _ = thread::Builder::new().name(R::THREAD.into()).spawn(move || {
            while let Ok(row) = rx.recv() {
                if state.lock().unwrap_or_else(|p| p.into_inner()).freeze_if_expired() { break; }
                // In-flight native I/O may outlive the deadline. The owning thread keeps its lease.
                let saved = catch_unwind(AssertUnwindSafe(|| save(row))).is_ok_and(|result| result.is_ok());
                let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
                state.freeze_if_expired();
                if state.window_submissions.is_some() {
                    if saved { state.window_saved = state.window_saved.saturating_add(1); }
                } else {
                    state.pending -= 1;
                    if !saved { state.failed = state.failed.saturating_add(1); }
                }
                #[cfg(test)]
                if saved { state.published += 1; }
            }
            let _ = tx.try_send(());
        });
        (Self { ingress: ingress.clone(), done }, ingress)
    }
}

impl<R> Worker<R> {
    #[cfg(test)]
    pub(crate) fn published_count(&self) -> usize { self.ingress.state.lock().unwrap().published }
    pub(crate) fn stop(self) -> usize { self.stop_for(STOP) }
    fn stop_for(&self, wait: Duration) -> usize {
        let deadline = self.ingress.close_at(Instant::now() + wait);
        let _ = self.done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut state = self.ingress.state.lock().unwrap_or_else(|p| p.into_inner());
        state.freeze_if_expired();
        state.frozen.unwrap_or_else(|| state.count())
    }
}

impl<R> Drop for Worker<R> {
    fn drop(&mut self) { self.ingress.close_at(Instant::now()); }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID:&str="1234567890abcdef1234567890abcdef";
    const ID2:&str="2234567890abcdef1234567890abcdef";

    #[test]
    fn command_receipts_live_continues_after_write_failure_and_counts_closed() {
        let (tx,rx)=mpsc::channel();
        let (worker,ingress)=Worker::spawn(None,move |row| {
            tx.send(row.outcome()).unwrap();
            if row.outcome()==Outcome::Denied { Err(()) } else { Ok(()) }
        });
        ingress.submit(ID,Outcome::Denied);
        ingress.submit(ID2,Outcome::Completed);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),Outcome::Denied);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),Outcome::Completed);
        worker.close();
        ingress.submit(ID,Outcome::Denied);
        assert_eq!(worker.stop(),2);
    }

    #[test]
    fn window_action_receipt_worker_keeps_admission_separate_and_proceeds_after_failure() {
        let (started, seen) = mpsc::channel();
        let (worker, ingress) = Worker::<WindowReceipt>::spawn_for(None, move |row| {
            started.send(row.id().to_owned()).unwrap();
            if row.id() == ID { Err(()) } else { Ok(()) }
        });
        let busy = ingress.state.lock().unwrap();
        // The writer's accounting lock cannot cause a spurious dropped receipt.
        ingress.submit_window(ID, Status::Sent, None);
        ingress.submit_window(ID2, Status::Denied, None);
        drop(busy);
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), ID);
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), ID2);
        assert_eq!(worker.stop(), 1);
    }

    #[test]
    fn window_action_receipt_worker_counts_full_closed_and_frozen_without_a_second_write() {
        let (started, seen) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        let (worker, ingress) = Worker::<WindowReceipt>::spawn_for(None, move |row| {
            started.send(row.id().to_owned()).unwrap();
            paused.recv_timeout(Duration::from_secs(2)).map_err(|_| ())
        });
        ingress.submit_window(ID, Status::Sent, None);
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), ID);
        for i in 0..=QUEUE { ingress.submit_window(&format!("{i:032x}"), Status::Denied, None); }
        ingress.close_at(Instant::now());
        ingress.submit_window(ID2, Status::Denied, None);
        assert_eq!(worker.stop_for(Duration::from_secs(5)), QUEUE+3);
        release.send(()).unwrap();
        assert!(seen.recv_timeout(Duration::from_secs(2)).is_err());
    }

    #[test]
    fn command_receipts_live_timeout_keeps_inflight_and_does_not_start_next() {
        let (started,seen)=mpsc::channel();
        let (release,paused)=mpsc::channel();
        let (worker,ingress)=Worker::spawn(None,move |row| {
            started.send(row.outcome()).unwrap();
            paused.recv_timeout(Duration::from_secs(2)).map_err(|_|())
        });
        ingress.submit(ID,Outcome::Denied);
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(),Outcome::Denied);
        ingress.submit(ID2,Outcome::Completed);
        assert_eq!(worker.stop_for(Duration::ZERO),2);
        release.send(()).unwrap();
        assert!(seen.recv_timeout(Duration::from_secs(2)).is_err());
    }
}

