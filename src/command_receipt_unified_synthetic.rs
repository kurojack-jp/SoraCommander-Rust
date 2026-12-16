// Model only. This module is included by the test-only receipt sidecar.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Process(pub(crate) u32, pub(crate) u64);

#[derive(Clone, Copy)]
pub(crate) struct Peer {
    pub(crate) process: Process,
    pub(crate) parent: Process,
    pub(crate) same_owner: bool,
    pub(crate) in_exact_job: bool,
    pub(crate) pinned_image: bool,
    pub(crate) live: bool,
}

#[derive(Default)]
struct State {
    pinned: Option<Process>,
    closed: bool,
    last_challenge: Option<u64>,
}

pub(crate) struct Gate {
    broker: Process,
    client: Process,
    state: Mutex<State>,
}

pub(crate) fn arm(physical_consent: bool, broker: Process, client: Process) -> Option<Arc<Gate>> {
    physical_consent.then(|| Arc::new(Gate { broker, client, state: Mutex::default() }))
}

#[derive(Clone)]
pub(crate) struct Proof {
    gate: Arc<Gate>,
    process: Process,
}

pub(crate) struct Answer {
    pub(crate) broker: Process,
    pub(crate) challenge: u64,
    pub(crate) process: Process,
    pub(crate) elapsed_ms: u64,
}

impl Gate {
    pub(crate) fn attest(self: &Arc<Self>, peer: Peer, challenge: u64, answer: Answer) -> Origin {
        let Ok(mut state) = self.state.try_lock() else { return Origin::Unverified; };
        if state.closed || state.last_challenge.is_some_and(|last| last >= challenge) {
            return Origin::Unverified;
        }
        // A reply to this challenge can never be consumed twice, even on error.
        state.last_challenge = Some(challenge);
        if !peer.same_owner || !peer.in_exact_job || !peer.pinned_image || !peer.live
            || peer.parent != self.client || peer.process == self.client
            || answer.broker != self.broker || answer.challenge != challenge
            || answer.process != peer.process || answer.elapsed_ms >= 100
            || state.pinned.is_some_and(|first| first != peer.process) {
            return Origin::Unverified;
        }
        state.pinned = Some(peer.process);
        Origin::VerifiedTunnel(Proof { gate: self.clone(), process: peer.process })
    }

    // This models definitive invalidation of the private control route or of
    // the original Host. Neither a one-call disconnect nor the shutdown
    // sentinel uses this lock. No successor can reopen an invalidated gate.
    pub(crate) fn invalidate(&self) {
        self.state.lock().unwrap().closed = true;
    }
}

impl Proof {
    pub(super) fn while_valid<R>(&self, expected: &Arc<Gate>, f: impl FnOnce(bool) -> R) -> R {
        if !Arc::ptr_eq(&self.gate, expected) { return f(false); }
        let Ok(state) = self.gate.state.try_lock() else { return f(false); };
        f(!state.closed && state.pinned == Some(self.process))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Handle { StopInput, ReadyOutput, ProofIn, ProofOut, Null, CommandOutput, ClientJob }

fn explicit_handles(role: usize, list: &[Handle]) -> bool {
    use Handle::*;
    let required: &[Handle] = match role {
        0 => &[StopInput, ReadyOutput, ProofIn, ProofOut],
        1 => &[Null],
        2 => &[Null, CommandOutput],
        _ => return false,
    };
    list.len() == required.len() && required.iter().all(|h| list.contains(h))
}

#[test]
fn command_receipts_unified_explicit_handle_contract() {
    use Handle::*;
    assert!(explicit_handles(0, &[StopInput, ReadyOutput, ProofIn, ProofOut]));
    assert!(!explicit_handles(0, &[StopInput, ReadyOutput, ProofIn, ClientJob]));
    assert!(!explicit_handles(0, &[StopInput, ReadyOutput, ProofIn, ProofIn]));
    assert!(explicit_handles(1, &[Null]));
    assert!(!explicit_handles(1, &[Null, ProofIn]));
    assert!(explicit_handles(2, &[Null, CommandOutput]));
    assert!(!explicit_handles(2, &[Null, ProofOut]));
}

#[test]
fn command_receipts_unified_proof_pins_only_first_strong_identity() {
    let broker = Process(1, 1);
    let client = Process(2, 2);
    let host = Process(3, 3);
    assert!(arm(false, broker, client).is_none());
    let gate = arm(true, broker, client).unwrap();
    let peer = Peer { process: host, parent: client, same_owner: true, in_exact_job: true,
        pinned_image: true, live: true };
    let answer = |challenge, process| Answer { broker, challenge, process, elapsed_ms: 99 };
    for (i, fake) in [
        Peer { same_owner: false, ..peer },
        Peer { in_exact_job: false, ..peer },
        Peer { pinned_image: false, ..peer },
        Peer { live: false, ..peer },
        Peer { parent: host, ..peer },
    ].into_iter().enumerate() {
        let c = i as u64 + 1;
        assert!(matches!(gate.attest(fake, c, answer(c, host)), Origin::Unverified));
    }
    assert!(matches!(gate.attest(peer, 6, Answer { elapsed_ms: 100, ..answer(6, host) }), Origin::Unverified));
    assert!(matches!(gate.attest(peer, 7, Answer { broker: Process(1, 2), ..answer(7, host) }), Origin::Unverified));
    assert!(matches!(gate.attest(peer, 8, answer(7, host)), Origin::Unverified));
    assert!(matches!(gate.attest(peer, 9, answer(9, client)), Origin::Unverified));
    let Origin::VerifiedTunnel(proof) = gate.attest(peer, 10, answer(10, host)) else { panic!("no proof"); };
    assert!(proof.while_valid(&gate, |ok| ok));
    assert!(!proof.while_valid(&arm(true, broker, client).unwrap(), |ok| ok));
    assert!(matches!(gate.attest(peer, 10, answer(10, host)), Origin::Unverified));
    let recycled = Process(3, 99);
    assert!(matches!(gate.attest(Peer { process: recycled, ..peer }, 11, answer(11, recycled)), Origin::Unverified));
    // A new call from the same live Host is separate from a Host restart.
    assert!(matches!(gate.attest(peer, 12, answer(12, host)), Origin::VerifiedTunnel(_)));
    gate.invalidate();
    assert!(!proof.while_valid(&gate, |ok| ok));
    assert!(matches!(gate.attest(peer, 13, answer(13, host)), Origin::Unverified));
}

#[cfg(test)]
pub(crate) fn with_blocked_query<R>(f: impl FnOnce() -> R) -> R {
    let gate = arm(true, Process(7, 7), Process(8, 8)).unwrap();
    let _guard = gate.state.lock().unwrap();
    f()
}

#[test]
fn command_receipts_unified_offline_expiry_and_one_manual_quarantine() {
    let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let next = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut snapshot = Receipts::default();
    assert_eq!(append_without_age_pruning(&mut snapshot, Receipt::new(id, Outcome::Completed, TEST_NOW).unwrap(), TEST_NOW),
        Ok(RecordResult::Inserted));
    let expired = TEST_NOW + RETENTION_SECONDS;
    assert_eq!(append_without_age_pruning(&mut snapshot, Receipt::new(next, Outcome::Failed, expired).unwrap(), expired),
        Ok(RecordResult::Inserted));
    let bytes = snapshot.to_bytes(expired).unwrap();
    assert_eq!(Receipts::from_bytes(&bytes, expired).unwrap().records.len(), 2);
    let disk = Arc::new(Mutex::new(FakeDisk { bytes: Some(bytes.clone()), staged: true, ..Default::default() }));
    let lease = Arc::new(AtomicBool::new(false));
    let store = Store::new(disk.clone());
    assert!(store.offline_lookup(id, expired, true, true, lease.clone()).is_err());
    assert!(store.quarantine(false, true, true, lease.clone()).is_err());
    assert!(store.quarantine(true, true, false, lease.clone()).is_err());
    lease.store(true, Ordering::Release);
    assert!(store.quarantine(true, true, true, lease.clone()).is_err());
    lease.store(false, Ordering::Release);
    assert_eq!(store.quarantine(true, true, true, lease.clone()), Ok(()));
    assert!(store.offline_lookup(id, expired, false, true, lease.clone()).is_err());
    assert_eq!(store.offline_lookup(id, expired - 1, true, true, lease.clone()), Err(Hold::InvalidClock));
    assert_eq!(store.offline_lookup(id, expired, true, true, lease.clone()), Ok(Lookup::NotFound));
    assert_eq!(store.offline_lookup(next, expired, true, true, lease.clone()),
        Ok(Lookup::Found { outcome: Outcome::Failed, observed_at_utc: expired }));
    disk.lock().unwrap().staged = true;
    assert!(store.quarantine(true, true, true, lease.clone()).is_err());
    assert!(store.offline_lookup(next, expired, true, true, lease).is_err());
    let disk = disk.lock().unwrap();
    assert_eq!(disk.bytes.as_ref(), Some(&bytes));
    assert!(disk.staged && disk.quarantined);
}

#[test]
fn command_receipts_unified_stalled_write_stops_new_writes_and_keeps_lease() {
    let disk = Arc::new(Mutex::new(FakeDisk::default()));
    let lease = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let mut store = Store::new(disk.clone());
    store.pause_publish = Some((entered_tx, resume));
    let (capture, mut worker) = arm_unified(arm(true, Process(1, 1), Process(2, 2)), store,
        lease.clone(), || Some(TEST_NOW)).unwrap();
    let ids = ["00000000000000000000000000000001", "00000000000000000000000000000002",
        "00000000000000000000000000000003"];
    assert_eq!(capture.terminal(ids[0], Outcome::Completed), OfferStatus::Queued);
    entered.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(capture.terminal(ids[1], Outcome::Completed), OfferStatus::Queued);
    assert_eq!(worker.stop(), StopResult::SaveUnconfirmed);
    assert!(lease.load(Ordering::Acquire));
    assert_eq!(capture.terminal(ids[2], Outcome::Completed), OfferStatus::Unavailable);
    let reader = Store::new(disk.clone());
    assert!(reader.offline_lookup(ids[0], TEST_NOW, true, true, lease.clone()).is_err());
    release.send(()).unwrap();
    assert_eq!(worker.stop_for(Duration::from_secs(15)), StopResult::SaveUnconfirmed);
    assert_eq!(capture.unconfirmed_count(), 2);
    assert!(!lease.load(Ordering::Acquire));
    assert_eq!(disk.lock().unwrap().writes, 1);
    assert_eq!(reader.offline_lookup(ids[1], TEST_NOW, true, true, lease), Ok(Lookup::NotFound));
}



#[test]
fn command_receipts_unified_stop_between_stage_and_rename_leaves_stage() {
    let id = "00000000000000000000000000000001";
    let disk = Arc::new(Mutex::new(FakeDisk::default()));
    let lease = Arc::new(AtomicBool::new(false));
    let (stage_tx, stage_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let mut store = Store::new(disk.clone());
    store.pause_before_unified_rename = Some((stage_tx, resume_rx));
    let (capture, mut worker) = arm_unified(arm(true, Process(1, 1), Process(2, 2)), store,
        lease.clone(), || Some(TEST_NOW)).unwrap();
    assert_eq!(capture.terminal(id, Outcome::Completed), OfferStatus::Queued);
    stage_rx.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(worker.stop_for(Duration::ZERO), StopResult::SaveUnconfirmed);
    assert!(lease.load(Ordering::Acquire));
    resume_tx.send(()).unwrap();
    assert_eq!(worker.stop_for(Duration::from_secs(15)), StopResult::SaveUnconfirmed);
    let fake_disk = disk.lock().unwrap();
    assert!(fake_disk.staged);
    assert!(fake_disk.bytes.is_none());
    drop(fake_disk);
    assert!(Store::new(disk).offline_lookup(id, TEST_NOW, true, true, lease).is_err());
}
