// Test-only sidecar. Nothing here can address a native file, pipe or clock.
use super::*;

pub(crate) mod unified { include!("command_receipt_unified_synthetic.rs"); }
use crate::broker_runner::JobStatus;
use std::{
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}},
    thread,
    time::Duration,
};

pub(crate) const STOP_WAIT: Duration = Duration::from_millis(500);
pub(crate) const TEST_NOW: u64 = 1_797_321_600;

#[derive(Clone, Default)]
pub(crate) enum Origin {
    #[default]
    Unverified,
    Local,
    Tunnel,
    VerifiedTunnel(unified::Proof),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arming { Off, ExplicitLocal, Tunnel, Unverified }

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OfferStatus { Queued, Full, Unavailable }

/// Serialize only handoff and closure, not writing, time reads or joins.
/// Contending producers wait for this short in-memory critical section;
/// capacity is still bounded and no sender waits for queue space or disk I/O.
#[derive(Clone)]
pub(crate) struct Ingress {
    sender:Arc<Mutex<Option<SyncSender<Receipt>>>>,
    unconfirmed:Arc<AtomicUsize>,
}

impl Ingress {
    fn rejected(&self,status:OfferStatus) -> OfferStatus {
        self.unconfirmed.fetch_add(1,Ordering::Relaxed);
        status
    }

    fn try_offer(&self, receipt: Receipt) -> OfferStatus {
        let Ok(guard)=self.sender.lock() else {return self.rejected(OfferStatus::Unavailable);};
        let Some(tx)=guard.as_ref() else {return self.rejected(OfferStatus::Unavailable);};
        match offer(tx,receipt) {
            Offer::Queued=>OfferStatus::Queued,
            Offer::Full=>self.rejected(OfferStatus::Full),
            Offer::Closed=>self.rejected(OfferStatus::Unavailable),
        }
    }

    fn close(&self) {
        self.sender.lock().unwrap_or_else(|err|err.into_inner()).take();
    }

    fn unconfirmed_count(&self) -> usize {self.unconfirmed.load(Ordering::Relaxed)}
}

pub(crate) fn observe(status: JobStatus, finished: bool,
    terminal_confirmed: bool, ledger_clean: bool,
) -> Option<Outcome> {
    if !finished || !ledger_clean { return None; }
    if status==JobStatus::OutcomeUnknown { return Some(Outcome::OutcomeUnknown); }
    if !terminal_confirmed { return None; }
    match status {
        JobStatus::Completed=>Some(Outcome::Completed),
        JobStatus::Failed=>Some(Outcome::Failed),
        JobStatus::OutputLimit=>Some(Outcome::OutputLimit),
        JobStatus::Timeout=>Some(Outcome::Timeout),
        JobStatus::Cancelled=>Some(Outcome::Cancelled),
        JobStatus::OutputIncomplete=>Some(Outcome::OutputIncomplete),
        JobStatus::Running|JobStatus::Cancelling|JobStatus::OutcomeUnknown|JobStatus::Error=>None,
    }
}

#[derive(Clone)]
pub(crate) struct Capture {
    ingress: Ingress,
    now: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    gate: Option<Arc<unified::Gate>>,
}
impl Capture {
    pub(crate) fn handoff<R>(&self, origin: Origin, send: impl FnOnce(Option<Self>) -> R) -> R {
        match (origin, &self.gate) {
            (Origin::Local, None) => send(Some(self.clone())),
            (Origin::VerifiedTunnel(proof), Some(gate)) =>
                proof.while_valid(gate, |ok| send(ok.then(|| self.clone()))),
            _ => send(None),
        }
    }
    pub(crate) fn terminal(&self,id:&str,outcome:Outcome) -> OfferStatus {
        let Some(now)=(self.now)() else { return self.ingress.rejected(OfferStatus::Unavailable); };
        let Ok(receipt)=Receipt::new(id,outcome,now) else {
            return self.ingress.rejected(OfferStatus::Unavailable);
        };
        self.ingress.try_offer(receipt)
    }

    pub(crate) fn unconfirmed_count(&self) -> usize {self.ingress.unconfirmed_count()}
}

#[derive(Default)]
pub(crate) struct FakeDisk {
    pub(crate) bytes: Option<Vec<u8>>,
    pub(crate) reads: usize,
    pub(crate) writes: usize,
    pub(crate) fail_before_replace: bool,
    fail_next_write: bool,
    pub(crate) staged: bool,
    quarantined: bool,
}

pub(crate) struct Store {
    pub(crate) disk: Arc<Mutex<FakeDisk>>,
    pub(crate) pause_publish: Option<(mpsc::Sender<()>,mpsc::Receiver<()>)>,
    unified_ingress: Option<Ingress>,
    pause_before_unified_rename: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}
impl Store {
    pub(crate) fn new(disk: Arc<Mutex<FakeDisk>>) -> Self { Self { disk,pause_publish:None,unified_ingress:None,pause_before_unified_rename:None } }
    pub(crate) fn lookup(&self,id:&str,now:u64) -> Result<Lookup,Hold> {
        recover(self,id,now).map_err(|e|match e {StoreError::Format(h)=>h,_=>Hold::InvalidFormat})
    }
}
impl Store {
    fn offline<R>(&self, broker_stopped: bool, tunnel_stopped: bool, lease: Arc<AtomicBool>,
        f: impl FnOnce(&mut FakeDisk) -> Result<R, Hold>,
    ) -> Result<R, Hold> {
        if !broker_stopped || !tunnel_stopped
            || lease.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return Err(Hold::InvalidFormat);
        }
        let _lease = FakeLease(lease);
        let mut disk = self.disk.lock().map_err(|_| Hold::InvalidFormat)?;
        f(&mut disk)
    }

    fn offline_lookup(&self, id: &str, now: u64, broker_stopped: bool,
        tunnel_stopped: bool, lease: Arc<AtomicBool>,
    ) -> Result<Lookup, Hold> {
        self.offline(broker_stopped, tunnel_stopped, lease, |disk| {
            if disk.staged { return Err(Hold::InvalidFormat); }
            disk.reads += 1;
            match &disk.bytes {
                Some(bytes) => Receipts::from_bytes(bytes, now)?.lookup(id, now),
                None => Receipts::default().lookup(id, now),
            }
        })
    }

    fn quarantine(&self, consent: bool, broker_stopped: bool, tunnel_stopped: bool,
        lease: Arc<AtomicBool>,
    ) -> Result<(), Hold> {
        self.offline(broker_stopped, tunnel_stopped, lease, |disk| {
            if !consent || !disk.staged || disk.quarantined { return Err(Hold::InvalidFormat); }
            // Only a fake marker. Native path checks, I/O quiescence and the
            // exact-file move are not implemented by this model.
            disk.quarantined = true;
            disk.staged = false;
            Ok(())
        })
    }
}

impl Snapshot for Store {
    fn read_published(&self) -> Result<Option<Vec<u8>>,StoreError> {
        let mut disk=self.disk.lock().unwrap();
        disk.reads+=1;
        Ok(disk.bytes.clone())
    }
    fn publish(&mut self,bytes:&[u8]) -> Result<(),StoreError> {
        {
            // Admission to a fake write is atomic with closure. Pauses
            // never hold the admission lock.
            let _guard = match &self.unified_ingress {
                Some(ingress) => {
                    let guard = ingress.sender.lock().map_err(|_| PrivateFileError::Changed)?;
                    if guard.is_none() { return Err(PrivateFileError::Changed.into()); }
                    Some(guard)
                }
                None => None,
            };
            let mut disk=self.disk.lock().unwrap();
            if disk.staged { return Err(PrivateFileError::Changed.into()); }
            disk.staged=true;
            disk.writes+=1;
        }
        if let Some((entered, release)) = self.pause_before_unified_rename.take() {
            let _ = entered.send(());
            release.recv_timeout(Duration::from_secs(15)).map_err(|_| PrivateFileError::Changed)?;
        }
        if let Some(ingress) = &self.unified_ingress {
            // This critical section marks issuance of the rename, not I/O
            // completion. Closure before issuance leaves the fake stage alone.
            let guard = ingress.sender.lock().map_err(|_| PrivateFileError::Changed)?;
            if guard.is_none() { return Err(PrivateFileError::Changed.into()); }
        }
        if let Some((entered,release))=self.pause_publish.take() {
            // In the unified fixture this waits for an already-issued rename.
            let _=entered.send(());
            // This is a bounded test gate, not production cancellation.
            release.recv_timeout(Duration::from_secs(15))
                .map_err(|_|PrivateFileError::Changed)?;
        }
        let mut disk=self.disk.lock().unwrap();
        if disk.fail_before_replace { return Err(PrivateFileError::Changed.into()); }
        if std::mem::take(&mut disk.fail_next_write) {
            // Recoverable failure: only this attempt's fake stage is cleared.
            disk.staged=false;
            return Err(PrivateFileError::Changed.into());
        }
        disk.bytes=Some(bytes.to_vec());
        disk.staged=false;
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StopResult { Drained, SaveUnconfirmed }
pub(crate) struct Worker {
    ingress: Ingress,
    stopped: mpsc::Receiver<StopResult>,
    join: Option<thread::JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn stop(&mut self) -> StopResult { self.stop_for(STOP_WAIT) }

    fn stop_for(&mut self, wait:Duration) -> StopResult {
        self.ingress.close();
        let Some(worker)=self.join.as_ref() else { return StopResult::SaveUnconfirmed; };
        let started=std::time::Instant::now();
        if !wait_for_worker(wait,||started.elapsed(),||worker.is_finished(),thread::park_timeout) {
            return StopResult::SaveUnconfirmed;
        }
        let joined=self.join.take().unwrap().join().is_ok();
        if !joined { return StopResult::SaveUnconfirmed; }
        match self.stopped.try_recv() {
            Ok(StopResult::Drained) if self.ingress.unconfirmed_count()==0 => StopResult::Drained,
            _=>StopResult::SaveUnconfirmed,
        }
    }
}

// The injected monotonic clock tests the actual wait loop, not a second model.
fn wait_for_worker(wait:Duration, elapsed:impl Fn()->Duration, finished:impl Fn()->bool,
    pause:impl Fn(Duration),
) -> bool {
    while !finished() {
        let remaining=wait.saturating_sub(elapsed());
        if remaining.is_zero() {return false;}
        pause(remaining.min(Duration::from_millis(1)));
    }
    true
}

impl Drop for Worker {
    fn drop(&mut self) { self.ingress.close(); }
}

struct FakeLease(Arc<AtomicBool>);
impl Drop for FakeLease {
    fn drop(&mut self) { self.0.store(false,Ordering::Release); }
}

fn prepare_queue() -> (Ingress,Receiver<Receipt>) {
    let (tx,rx)=queue();
    (Ingress{sender:Arc::new(Mutex::new(Some(tx))),unconfirmed:Arc::default()},rx)
}

pub(crate) fn arm(arming:Arming, store:Store, lease:Arc<AtomicBool>,
    now:impl Fn()->Option<u64> + Send + Sync + 'static,
) -> Option<(Capture,Worker)> {
    if arming!=Arming::ExplicitLocal { return None; }
    let (ingress,rx)=prepare_queue();
    let now:Arc<dyn Fn()->Option<u64> + Send + Sync>=Arc::new(now);
    let worker=spawn(ingress.clone(),rx,store,lease,now.clone())?;
    Some((Capture{ingress,now,gate:None},worker))
}

pub(crate) fn arm_unified(gate: Option<Arc<unified::Gate>>, mut store: Store,
    lease: Arc<AtomicBool>, now: impl Fn() -> Option<u64> + Send + Sync + 'static,
) -> Option<(Capture, Worker)> {
    let gate = gate?;
    let (ingress, rx) = prepare_queue();
    store.unified_ingress = Some(ingress.clone());
    let now: Arc<dyn Fn() -> Option<u64> + Send + Sync> = Arc::new(now);
    let worker = spawn(ingress.clone(), rx, store, lease, now.clone())?;
    Some((Capture { ingress, now, gate:Some(gate) }, worker))
}

fn spawn(ingress:Ingress,rx:Receiver<Receipt>,mut store:Store,lease:Arc<AtomicBool>,
    now:Arc<dyn Fn()->Option<u64> + Send + Sync>,
) -> Option<Worker> {
    if lease.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err() {return None;}
    let lease=FakeLease(lease);
    let (completion,stopped)=mpsc::channel();
    let losses=ingress.unconfirmed.clone();
    let join=thread::Builder::new().name("synthetic-receipts".into()).spawn(move|| {
        while let Ok(row)=rx.recv() {
            // One immutable snapshot transaction per receipt, no replay. If
            // storage remains unsafe later rows fail individually as well;
            // never remove an abandoned stage or repair corrupt data here.
            if now().and_then(|now| save_one(&mut store,row,now).ok())!=Some(true) {
                losses.fetch_add(1,Ordering::Relaxed);
            }
        }
        drop(store);
        drop(rx);
        drop(lease);
        let _=completion.send(StopResult::Drained);
    }).ok()?;
    Some(Worker{ingress,stopped,join:Some(join)})
}

fn append_without_age_pruning(receipts: &mut Receipts, row: Receipt, now: u64) -> Result<RecordResult, Hold> {
    receipts.validate_at(now)?;
    row.validate_at(now)?;
    if let Some(old) = receipts.records.iter().find(|old| old.request_id == row.request_id) {
        return if old.outcome == row.outcome { Ok(RecordResult::AlreadyRecorded) }
            else { Err(Hold::ConflictingOutcome) };
    }
    let mut next = receipts.clone();
    let id = row.request_id.clone();
    next.records.push(row);
    next.records.sort_unstable_by(|a,b| a.observed_at_utc.cmp(&b.observed_at_utc)
        .then_with(|| a.request_id.cmp(&b.request_id)));
    if next.records.len() > MAX_RECORDS { next.records.remove(0); }
    while next.to_bytes(now) == Err(Hold::TooLarge) { next.records.remove(0); }
    next.to_bytes(now)?;
    if !next.records.iter().any(|row| row.request_id == id) { return Ok(RecordResult::NotRetained); }
    *receipts = next;
    Ok(RecordResult::Inserted)
}

fn save_one(store:&mut Store,row:Receipt,now:u64) -> Result<bool,StoreError> {
    if store.unified_ingress.is_some() && store.disk.lock().unwrap().staged {
        return Err(PrivateFileError::Changed.into());
    }
    let mut receipts=load(store,now)?;
    let result = if store.unified_ingress.is_some() {
        append_without_age_pruning(&mut receipts, row, now)?
    } else { receipts.record(row, now)? };
    match result {
        RecordResult::AlreadyRecorded=>Ok(true),
        RecordResult::NotRetained=>Ok(false),
        RecordResult::Inserted=>{
            store.publish(&receipts.to_bytes(now)?)?;
            Ok(true)
        }
    }
}

#[test]
fn command_receipts_synthetic_gate_off_tunnel_unknown_and_lease_collision() {
    let disk=Arc::new(Mutex::new(FakeDisk::default()));
    let lease=Arc::new(AtomicBool::new(false));
    for arming in [Arming::Off,Arming::Tunnel,Arming::Unverified] {
        assert!(arm(arming,Store::new(disk.clone()),lease.clone(),||panic!("OFF touches clock")).is_none());
        assert!(!lease.load(Ordering::Acquire));
    }
    let (_,mut worker)=arm(Arming::ExplicitLocal,Store::new(disk.clone()),lease.clone(),||Some(TEST_NOW)).unwrap();
    assert!(arm(Arming::ExplicitLocal,Store::new(disk.clone()),lease.clone(),||Some(TEST_NOW)).is_none());
    assert_eq!(worker.stop(),StopResult::Drained);
    let f=disk.lock().unwrap();
    assert_eq!((f.reads,f.writes),(0,0));
}
#[test]
fn command_receipts_synthetic_mappings_require_exact_final_evidence() {
    use JobStatus::*;
    for (state,expected) in [(Completed,Outcome::Completed),(Failed,Outcome::Failed),
        (OutputLimit,Outcome::OutputLimit),(Timeout,Outcome::Timeout),
        (Cancelled,Outcome::Cancelled),(OutputIncomplete,Outcome::OutputIncomplete)] {
        assert_eq!(observe(state,true,true,true),Some(expected));
        assert_eq!(observe(state,true,false,true),None);
        assert_eq!(observe(state,true,true,false),None);
        assert_eq!(observe(state,false,true,true),None);
    }
    for state in [Running,Cancelling,Error] { assert_eq!(observe(state,true,true,true),None); }
    assert_eq!(observe(OutcomeUnknown,true,false,true),Some(Outcome::OutcomeUnknown));
    assert_eq!(observe(OutcomeUnknown,false,false,true),None);
}
#[test]
fn command_receipts_synthetic_full_closed_and_unknown_clock() {
    let (ingress,rx)=prepare_queue();
    let mk=|n|Receipt::new(&format!("{n:032x}"),Outcome::Completed,TEST_NOW).unwrap();
    let disabled=Capture{ingress:ingress.clone(),now:Arc::new(||None),gate:None};
    assert_eq!(disabled.terminal("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",Outcome::Completed),OfferStatus::Unavailable);
    for n in 0..QUEUE {assert_eq!(ingress.try_offer(mk(n)),OfferStatus::Queued);}
    assert_eq!(ingress.try_offer(mk(QUEUE)),OfferStatus::Full);
    ingress.close();
    assert_eq!(ingress.try_offer(mk(QUEUE+1)),OfferStatus::Unavailable);
    assert_eq!(rx.try_iter().count(),QUEUE);
    assert_eq!(disabled.unconfirmed_count(),3); // clock, full, closed
}
#[test]
fn command_receipts_synthetic_conflict_only_refuses_that_receipt_and_continues() {
    let (ingress,rx)=prepare_queue();
    let first="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let conflicting="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut previous=Receipts::default();
    previous.record(Receipt::new(conflicting,Outcome::Failed,TEST_NOW).unwrap(),TEST_NOW).unwrap();
    let original=previous.to_bytes(TEST_NOW).unwrap();
    let disk=Arc::new(Mutex::new(FakeDisk{bytes:Some(original.clone()),..Default::default()}));
    let after="cccccccccccccccccccccccccccccccc";
    for id in [first,conflicting,after] {
        assert_eq!(ingress.try_offer(Receipt::new(id,Outcome::Completed,TEST_NOW).unwrap()),OfferStatus::Queued);
    }
    let mut worker=spawn(ingress.clone(),rx,Store::new(disk.clone()),Arc::default(),Arc::new(||Some(TEST_NOW))).unwrap();
    assert_eq!(worker.stop(),StopResult::SaveUnconfirmed);
    assert_eq!(ingress.unconfirmed_count(),1);
    {
        let f=disk.lock().unwrap();
        assert_eq!((f.reads,f.writes),(3,2));
    }
    let store=Store::new(disk);
    assert_eq!(store.lookup(conflicting,TEST_NOW),Ok(Lookup::Found{outcome:Outcome::Failed,observed_at_utc:TEST_NOW}));
    for id in [first,after] {
        assert_eq!(store.lookup(id,TEST_NOW),Ok(Lookup::Found{outcome:Outcome::Completed,observed_at_utc:TEST_NOW}));
    }
}
#[test]
fn command_receipts_synthetic_failed_write_does_not_close_the_worker() {
    let disk=Arc::new(Mutex::new(FakeDisk{fail_next_write:true,..Default::default()}));
    let (capture,mut worker)=arm(Arming::ExplicitLocal,Store::new(disk.clone()),Arc::default(),||Some(TEST_NOW)).unwrap();
    let lost="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let next="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    assert_eq!(capture.terminal(lost,Outcome::Completed),OfferStatus::Queued);
    // Submit the second receipt only AFTER the first has already failed.
    let start=std::time::Instant::now();
    while capture.unconfirmed_count()==0 {
        assert!(start.elapsed()<Duration::from_secs(15));
        thread::yield_now();
    }
    assert_eq!(capture.terminal(next,Outcome::Completed),OfferStatus::Queued);
    assert_eq!(worker.stop(),StopResult::SaveUnconfirmed);
    assert_eq!(capture.unconfirmed_count(),1);
    assert_eq!(disk.lock().unwrap().writes,2);
    let store=Store::new(disk);
    assert_eq!(store.lookup(lost,TEST_NOW),Ok(Lookup::NotFound));
    assert_eq!(store.lookup(next,TEST_NOW),Ok(Lookup::Found{outcome:Outcome::Completed,observed_at_utc:TEST_NOW}));
}

#[test]
fn command_receipts_synthetic_stop_wait_uses_the_five_hundred_ms_budget() {
    use std::cell::Cell;
    let elapsed=Cell::new(Duration::ZERO);
    let advance=|duration|elapsed.set(elapsed.get()+duration);
    assert!(!wait_for_worker(STOP_WAIT,||elapsed.get(),||false,advance));
    assert_eq!(elapsed.get(),Duration::from_millis(500));
    elapsed.set(Duration::ZERO);
    let complete=Duration::from_millis(37);
    assert!(wait_for_worker(STOP_WAIT,||elapsed.get(),||elapsed.get()>=complete,advance));
    assert_eq!(elapsed.get(),complete);
}

#[test]
fn command_receipts_synthetic_timeout_keeps_lease_and_never_retries_stage() {
    let old_id="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut prior=Receipts::default();
    prior.record(Receipt::new(old_id,Outcome::Failed,TEST_NOW).unwrap(),TEST_NOW).unwrap();
    let previous=prior.to_bytes(TEST_NOW).unwrap();
    let disk=Arc::new(Mutex::new(FakeDisk{
        bytes:Some(previous.clone()),fail_before_replace:true,..Default::default()
    }));
    let lease=Arc::new(AtomicBool::new(false));
    let (entered_tx,entered)=mpsc::channel();
    let (release,gate)=mpsc::channel();
    let mut store=Store::new(disk.clone());
    store.pause_publish=Some((entered_tx,gate));
    let (capture,mut worker)=arm(Arming::ExplicitLocal,store,lease.clone(),||Some(TEST_NOW)).unwrap();
    let id="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    assert_eq!(capture.terminal(id,Outcome::Completed),OfferStatus::Queued);
    entered.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(worker.stop(),StopResult::SaveUnconfirmed);
    assert!(lease.load(Ordering::Acquire));
    assert!(arm(Arming::ExplicitLocal,Store::new(disk.clone()),lease.clone(),||Some(TEST_NOW)).is_none());
    assert_eq!(capture.terminal(id,Outcome::Completed),OfferStatus::Unavailable);
    release.send(()).unwrap();
    assert_eq!(worker.stop_for(Duration::from_secs(15)),StopResult::SaveUnconfirmed);
    assert!(!lease.load(Ordering::Acquire));
    // A fresh fake writer refuses to overwrite an abandoned stage and
    // recovers neither the failed row nor an earlier in-flight attempt.
    let (capture,mut next)=arm(Arming::ExplicitLocal,Store::new(disk.clone()),lease,||Some(TEST_NOW)).unwrap();
    assert_eq!(capture.terminal(id,Outcome::Completed),OfferStatus::Queued);
    assert_eq!(next.stop_for(Duration::from_secs(15)),StopResult::SaveUnconfirmed);
    let f=disk.lock().unwrap();
    assert!(f.staged && f.bytes.as_deref()==Some(previous.as_slice()));
    assert_eq!(f.writes,1);
    drop(f);
    assert_eq!(Store::new(disk).lookup(id,TEST_NOW),Ok(Lookup::NotFound));
}

#[test]
fn command_receipts_synthetic_contending_producers_both_enter_the_queue() {
    let (ingress,rx)=prepare_queue();
    let ids=["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"];
    let (ready_tx,ready)=mpsc::channel();
    let (results_tx,results)=mpsc::channel();
    // Hold the actual intake mutex across both producers' entry attempts.
    let held=ingress.sender.lock().unwrap();
    let handles:Vec<_>=ids.into_iter().map(|id|{
        let ingress=ingress.clone();
        let ready=ready_tx.clone();
        let results=results_tx.clone();
        thread::spawn(move|| {
            ready.send(()).unwrap();
            let row=Receipt::new(id,Outcome::Completed,TEST_NOW).unwrap();
            results.send(ingress.try_offer(row)).unwrap();
        })
    }).collect();
    for _ in 0..2 {ready.recv_timeout(Duration::from_secs(15)).unwrap();}
    let premature=results.recv_timeout(Duration::from_millis(25));
    drop(held);
    for handle in handles {handle.join().unwrap();}
    assert!(matches!(premature,Err(mpsc::RecvTimeoutError::Timeout)));
    for _ in 0..2 {assert_eq!(results.try_recv().unwrap(),OfferStatus::Queued);}
    assert_eq!(ingress.unconfirmed_count(),0);
    let mut queued:Vec<_>=rx.try_iter().map(|row|row.request_id).collect();
    queued.sort();
    assert_eq!(queued,ids);
}
