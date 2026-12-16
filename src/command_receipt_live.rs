// Bounded side channel, independent of command and approval results.
use super::*;
use crate::broker_link::OwnerEvidence;
use std::{panic::{catch_unwind, AssertUnwindSafe}, path::PathBuf, sync::{Arc,Mutex}, thread,
    time::{Duration,Instant,SystemTime,UNIX_EPOCH}};

const STOP: Duration=Duration::from_millis(500);
enum LeaseSource {
    Owner(OwnerEvidence),
    #[cfg(test)]
    Fixture(String),
}
impl LeaseSource {
    fn acquire(&self)->Result<OwnerLease,()> {
        match self {
            Self::Owner(owner)=>OwnerLease::acquire_command_receipts(owner).map_err(|_|()),
            #[cfg(test)]
            Self::Fixture(name)=>OwnerLease::acquire_synthetic(name).map_err(|_|()),
        }
    }
}
struct State { tx:Option<SyncSender<Receipt>>, pending:usize, failed:usize, deadline:Option<Instant>, frozen:Option<usize>, #[cfg(test)] published:usize }
impl State {
    fn count(&self)->usize { self.failed.saturating_add(self.pending) }
    fn freeze_if_expired(&mut self)->bool {
        if self.deadline.is_some_and(|at| Instant::now()>=at) {
            if self.frozen.is_none() { self.frozen=Some(self.count()); }
            true
        } else { false }
    }
}
#[derive(Clone)]
pub(crate) struct Ingress {
    state:Arc<Mutex<State>>,
    location:Option<Arc<(PathBuf,LeaseSource)>>,
}
fn now()->Result<u64,()> { Ok(SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_|())?.as_secs()) }

impl Ingress {
    fn new(location:Option<Arc<(PathBuf,LeaseSource)>>)->(Self,Receiver<Receipt>) {
        let (tx,rx)=queue();
        (Self { state:Arc::new(Mutex::new(State { tx:Some(tx), pending:0, failed:0, deadline:None, frozen:None, #[cfg(test)] published:0 })),location },rx)
    }
    #[cfg(test)]
    pub(crate) fn for_test()->(Self,Receiver<Receipt>) { Self::new(None) }

    pub(crate) fn submit(&self,id:&str,outcome:Outcome) {
        let row=now().ok().and_then(|n|Receipt::new(id,outcome,n).ok());
        let mut state=self.state.lock().unwrap_or_else(|p|p.into_inner());
        state.freeze_if_expired();
        let queued=match (state.tx.as_ref(),row) {
            (Some(tx),Some(row))=>matches!(offer(tx,row),Offer::Queued),
            _=>false,
        };
        if queued { state.pending+=1; }
        else { state.failed=state.failed.saturating_add(1); }
    }

    pub(crate) fn lookup(&self,id:&str)->Result<Option<Receipt>,()> {
        let (storage,owner)=self.location.as_deref().ok_or(())?;
        let lease=owner.acquire()?;
        let store=NativeSnapshot::open(storage,&lease).map_err(|_|())?;
        match recover(&store,id,now()?).map_err(|_|())? {
            Lookup::Found {outcome,observed_at_utc} => Receipt::new(id,outcome,observed_at_utc).map(Some).map_err(|_|()),
            Lookup::NotFound=>Ok(None),
        }
    }

    fn close_at(&self,deadline:Instant)->Instant {
        let mut state=self.state.lock().unwrap_or_else(|p|p.into_inner());
        state.tx.take();
        *state.deadline.get_or_insert(deadline)
    }
}

fn save_one(store:&mut impl Snapshot,row:Receipt,now:u64)->Result<(),StoreError> {
    let mut rows=load(store,now)?;
    match rows.record(row,now)? {
        RecordResult::Inserted=>store.publish(&rows.to_bytes(now)?),
        RecordResult::AlreadyRecorded=>Ok(()),
        RecordResult::NotRetained=>Err(Hold::InvalidClock.into()),
    }
}

pub(crate) struct Worker { ingress:Ingress, done:Receiver<()> }
impl Worker {
    pub(crate) fn start(storage:PathBuf,owner:OwnerEvidence)->(Self,Ingress) {
        Self::start_at(storage,LeaseSource::Owner(owner))
    }

    #[cfg(test)]
    pub(crate) fn start_native_fixture(storage:PathBuf,lease_name:String)->(Self,Ingress) {
        Self::start_at(storage,LeaseSource::Fixture(lease_name))
    }
    fn start_at(storage:PathBuf,owner:LeaseSource)->(Self,Ingress) {
        let location=Arc::new((storage,owner));
        Self::spawn(Some(location.clone()),move |row| {
            let lease=location.1.acquire()?;
            let mut store=NativeSnapshot::open(&location.0,&lease).map_err(|_|())?;
            save_one(&mut store,row,now()?).map_err(|_|())
        })
    }

    fn spawn(location:Option<Arc<(PathBuf,LeaseSource)>>, mut save:impl FnMut(Receipt)->Result<(),()>+Send+'static)->(Self,Ingress) {
        let (ingress,rx)=Ingress::new(location);
        let state=ingress.state.clone();
        let (tx,done)=mpsc::sync_channel(1);
        let _=thread::Builder::new().name("command-receipts".into()).spawn(move || {
            while let Ok(row)=rx.recv() {
                if state.lock().unwrap_or_else(|p|p.into_inner()).freeze_if_expired() { break; }
                // In-flight native I/O may outlive the deadline. The owning thread keeps its lease.
                let saved=catch_unwind(AssertUnwindSafe(||save(row))).is_ok_and(|result|result.is_ok());
                let mut state=state.lock().unwrap_or_else(|p|p.into_inner());
                state.freeze_if_expired();
                state.pending-=1;
                #[cfg(test)]
                if saved { state.published+=1; }
                if !saved { state.failed=state.failed.saturating_add(1); }
            }
            let _=tx.try_send(());
        });
        (Self {ingress:ingress.clone(),done},ingress)
    }

    #[cfg(test)]
    pub(crate) fn published_count(&self)->usize { self.ingress.state.lock().unwrap().published }
    pub(crate) fn close(&self) { self.ingress.close_at(Instant::now()+STOP); }
    pub(crate) fn stop(self)->usize { self.stop_for(STOP) }
    fn stop_for(&self,wait:Duration)->usize {
        let deadline=self.ingress.close_at(Instant::now()+wait);
        let _=self.done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut state=self.ingress.state.lock().unwrap_or_else(|p|p.into_inner());
        state.freeze_if_expired();
        state.frozen.unwrap_or_else(||state.count())
    }
}

impl Drop for Worker {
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

