//! One admitted window effect, with the global review reservation held throughout.
use crate::{
    broker_link::OwnerEvidence,
    broker_server::ReviewBinding,
    broker_wire::{InvalidCall, window_action as wire},
    owner_review::{DialogSlot, FileApproval, FileReview, OwnerReview, WindowActionProposal, write_diagnostic},
    window_action::{self, Delivery, Inspection, Operation, Reason, StopNote, StopProgress, Target},
};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    os::windows::io::{AsRawHandle, OwnedHandle},
    panic::{AssertUnwindSafe,catch_unwind},
    sync::{Arc,Condvar,Mutex},
    thread::{self,JoinHandle},
    time::{Duration,Instant},
};
use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject};

const RECORDS: usize = 1024;
const WORK: Duration = Duration::from_secs(10);
const REVIEW: Duration = Duration::from_secs(45);
const LATE: Duration = Duration::from_secs(5);
const STOP_WAIT: Duration = Duration::from_secs(15);

pub(super) struct Host(HostHandle);
enum HostHandle {
    Native(OwnedHandle),
    #[cfg(test)]
    Fake(Arc<std::sync::atomic::AtomicBool>),
}
impl Host {
    pub(super) fn new(handle: OwnedHandle) -> Self { Self(HostHandle::Native(handle)) }
    pub(super) fn alive(&self) -> bool {
        match &self.0 {
            // Only timeout proves a still-live process. Errors are not live.
            HostHandle::Native(h) => unsafe { WaitForSingleObject(h.as_raw_handle(),0) == WAIT_TIMEOUT },
            #[cfg(test)]
            HostHandle::Fake(live) => live.load(std::sync::atomic::Ordering::Acquire),
        }
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Phase { Inspect, Review, BeforeIssue, Issued }

struct Record {
    digest: [u8;32], phase: Phase, deadline: Instant, final_reply: Option<Value>,
    delivery_progress: Option<Arc<StopProgress>>,
}

impl Record {
    fn reply(&self,id:&str) -> Value { self.final_reply.clone().unwrap_or_else(||wire::pending(id)) }
    fn expire(&mut self,id:&str,now:Instant,driver:&impl Driver) {
        if self.final_reply.is_none() && now >= self.deadline + LATE {
            let (reply,site) = match self.phase {
                Phase::Inspect => (wire::not_started(id,"TIMEOUT"),"inspect_expired"),
                Phase::Review => (wire::not_started(id,"TIMEOUT"),"review_expired"),
                Phase::BeforeIssue => (wire::not_started(id,"TIMEOUT"),"deliver_expired"),
                Phase::Issued => (wire::final_reply(id,"OUTCOME_UNKNOWN"),"issued_expired"),
            };
            let elapsed = if self.phase==Phase::BeforeIssue {
                now.saturating_duration_since(self.deadline-WORK)
            } else {Duration::ZERO};
            let stop=self.delivery_progress.as_ref().map_or_else(
                ||StopNote::at(site), |progress|progress.snapshot(site));
            self.finish(id,reply,&stop,elapsed,driver);
        }
    }
    fn finish(&mut self,id:&str,reply:Value,stop:&StopNote,elapsed:Duration,driver:&impl Driver) {
        if self.final_reply.is_some() { return; }
        self.delivery_progress=None;
        let reply = self.final_reply.insert(reply);
        // Log only the winning terminal outcome, not a late worker.
        if reply["status"].as_str()==Some("NOT_STARTED") {
            if let Some(reason) = reply["reason"].as_str() {
                driver.diagnostic(stop.line(reason,id,elapsed));
            }
        }
    }
}

#[derive(Default)]
struct State {
    records: HashMap<String,Record>,
    worker: Option<JoinHandle<()>>,
    stopping: bool,
}

// Only Rust's unit tests supply another driver. Production always constructs Native.
trait Driver: Send + Sync + 'static {
    type Inspected;
    fn now(&self) -> Instant { Instant::now() }
    fn diagnostic(&self,line:impl std::fmt::Display) { write_diagnostic(line); }
    fn inspect(&self, app:&str, target:&Target, op:Operation,end:Instant,stop:&mut StopNote) -> Result<Self::Inspected,Reason>;
    fn review(&self, review:&OwnerReview, slot:Arc<DialogSlot>, binding:ReviewBinding,
        app:&str, item:&Self::Inspected, end:Instant, active:impl Fn()->bool+Send+Sync+'static)
        -> Result<FileReview,()>;
    fn deliver(&self, item:Self::Inspected, end:Instant, issue:impl FnOnce()->bool,stop:&mut StopNote)->Delivery;
}

struct Native;
impl Driver for Native {
    type Inspected=Inspection<OwnedHandle>;
    fn inspect(&self,app:&str,target:&Target,op:Operation,end:Instant,stop:&mut StopNote)->Result<Self::Inspected,Reason> {
        window_action::inspect_target(app,target,op,end,stop)
    }
    fn review(&self, review:&OwnerReview, slot:Arc<DialogSlot>, binding:ReviewBinding,
        app:&str, item:&Self::Inspected, end:Instant, active:impl Fn()->bool+Send+Sync+'static)
        -> Result<FileReview,()> {
        let proposal=WindowActionProposal::new(app,item.operation(),item.preview()).ok_or(())?;
        review.review_window_action(slot,proposal,binding,end,active).map_err(|_|())
    }
    fn deliver(&self,item:Self::Inspected,end:Instant,issue:impl FnOnce()->bool,stop:&mut StopNote)->Delivery {
        window_action::deliver(item,end,issue,stop)
    }
}

pub(super) struct Pilot(Arc<Actions<Native>>);
impl Pilot {
    pub(super) fn new(app:String,owner:OwnerEvidence,review:Arc<OwnerReview>)->Self {
        Self(Arc::new(Actions {app,owner,review, state:Mutex::default(),wake:Condvar::new(),driver:Native}))
    }
    pub(super) fn request(&self,args:&Map<String,Value>,host:Option<Host>)->Result<Value,()> {
        self.0.request(args,host)
    }
    pub(super) fn status(&self,id:&str,wait:Duration)->Result<Value,()> { self.0.status(id,wait) }
    pub(super) fn retire(&self) { self.0.retire() }
    pub(super) fn shutdown(&self)->Result<(),()> { self.0.shutdown() }
}

struct Actions<D> {
    app:String,
    owner:OwnerEvidence,
    review:Arc<OwnerReview>,
    state:Mutex<State>,
    wake:Condvar,
    driver:D,
}

impl<D:Driver> Actions<D> {
    fn request(self:&Arc<Self>,args:&Map<String,Value>,host:Option<Host>)->Result<Value,()> {
        let Some(sub)=wire::Submission::parse(args) else { return Ok(wire::refused(wire::action_id(args),"InvalidArguments")); };
        let id=sub.id.clone();
        let hash=match wire::digest(args) {
            Ok(hash)=>hash,
            Err(InvalidCall::InvalidFrame|InvalidCall::InvalidIdentifier)=>return Ok(wire::refused(Some(&id),"InvalidArguments")),
        };
        let mut state=self.state.lock().map_err(|_|())?;
        if let Some(record)=state.records.get_mut(&id) {
            if record.digest!=hash {return Ok(wire::refused(Some(&id),"ActionIdConflict"));}
            record.expire(&id,self.driver.now(),&self.driver);
            self.wake.notify_all();
            return Ok(record.reply(&id));
        }
        if state.stopping { return Ok(wire::refused(Some(&id),"BrokerStopping")); }
        if state.records.len()>=RECORDS { return Ok(wire::refused(Some(&id),"ActionLimit")); }
        let Some(host)=host.filter(Host::alive).map(Arc::new) else {
            return Ok(wire::refused(Some(&id),"HostUnavailable"));
        };
        if state.worker.as_ref().is_some_and(|w|!w.is_finished()) {return Ok(wire::refused(Some(&id),"Busy"));}
        let Ok(slot)=self.review.reserve_dialog().map(Arc::new) else {return Ok(wire::refused(Some(&id),"Busy"));};
        let binding=self.review.offer_binding();
        let end=self.driver.now()+WORK;
        state.records.insert(id.clone(),Record {digest:hash,phase:Phase::Inspect,deadline:end,
            final_reply:None,delivery_progress:None});
        let sv=Arc::clone(self);
        let action=id.clone();
        let spawn=thread::Builder::new().name("sora-window-action".into()).spawn(move||{
            // Keep the original slot until return, including on error or panic.
            let mut stop=StopNote::at("inspect");
            let mut delivery_start=None;
            let reply=catch_unwind(AssertUnwindSafe(||sv.run(sub,&host,&slot,binding,end,&mut stop,&mut delivery_start)))
                .unwrap_or_else(|_| {
                    // Keep recorded counters but never use panic payloads as diagnostic text.
                    stop.worker_panicked();
                    sv.panic_reply(&action)
                });
            sv.finish(&action,reply,&stop,delivery_start);
            drop(slot);
            sv.wake.notify_all();
        });
        match spawn {
            Ok(handle)=>state.worker=Some(handle),
            Err(_)=> {
                let result=wire::not_started(&id,"UNAVAILABLE");
                if let Some(r)=state.records.get_mut(&id) {
                    r.finish(&id,result.clone(),&StopNote::at("worker_spawn"),Duration::ZERO,&self.driver);
                }
                return Ok(result);
            }
        }
        Ok(wire::pending(&id))
    }

    fn status(&self,id:&str,wait:Duration)->Result<Value,()> {
        let until=Instant::now()+wait;
        let mut state=self.state.lock().map_err(|_|())?;
        loop {
            let stopping=state.stopping;
            let Some(r)=state.records.get_mut(id) else {return Ok(wire::final_reply(id,"UNKNOWN"));};
            let now=self.driver.now();
            r.expire(id,now,&self.driver);
            let real_left=until.saturating_duration_since(Instant::now());
            if r.final_reply.is_some() || stopping || real_left.is_zero() {
                self.wake.notify_all();
                return Ok(r.reply(id));
            }
            let left=(r.deadline+LATE).saturating_duration_since(now).min(real_left);
            state=self.wake.wait_timeout(state,left).map_err(|_|())?.0;
        }
    }

    fn retire(&self) {
        if let Ok(mut s)=self.state.lock() {s.stopping=true;}
        self.wake.notify_all();
    }

    fn shutdown(&self)->Result<(),()> {
        self.retire();
        let until=Instant::now()+STOP_WAIT;
        let mut state=self.state.lock().map_err(|_|())?;
        while state.worker.as_ref().is_some_and(|h|!h.is_finished()) {
            let left=until.saturating_duration_since(Instant::now());
            if left.is_zero() {return Err(());}
            // JoinHandle can become finished just after the worker's last notification.
            state=self.wake.wait_timeout(state,left.min(Duration::from_millis(25))).map_err(|_|())?.0;
        }
        if let Some(h)=state.worker.take() {h.join().map_err(|_|())?;}
        Ok(())
    }

    fn finish(&self,id:&str,v:Value,stop:&StopNote,delivery_start:Option<Instant>) {
        if let Ok(mut s)=self.state.lock() {
            if let Some(r)=s.records.get_mut(id) {
                let now=self.driver.now();
                r.expire(id,now,&self.driver);
                let elapsed=delivery_start.map_or(Duration::ZERO,|start|now.saturating_duration_since(start));
                r.finish(id,v,stop,elapsed,&self.driver);
            }
        }
        self.wake.notify_all();
    }

    fn panic_reply(&self,id:&str)->Value {
        let issued=self.state.lock().ok().and_then(|s|s.records.get(id).map(|r|r.phase==Phase::Issued));
        if issued==Some(false) { wire::not_started(id,"UNAVAILABLE") } else {wire::final_reply(id,"OUTCOME_UNKNOWN")}
    }

    fn transition(&self,id:&str,old:Phase,new:Phase,due:Instant,progress:Option<Arc<StopProgress>>)->bool {
        let Ok(mut s)=self.state.lock() else{return false;};
        if s.stopping {return false;}
        let Some(r)=s.records.get_mut(id) else{return false;};
        r.expire(id,self.driver.now(),&self.driver);
        if r.final_reply.is_some() || r.phase!=old {self.wake.notify_all();return false;}
        r.phase=new;
        r.deadline=due;
        r.delivery_progress=progress;
        self.wake.notify_all();
        true
    }

    fn active(&self,id:&str,host:&Host)->bool {
        self.state.lock().is_ok_and(|s|!s.stopping &&
            s.records.get(id).is_some_and(|r|r.phase==Phase::Review && r.final_reply.is_none())) && host.alive()
    }

    fn issue(&self,id:&str,approval:&FileApproval,host:&Host)->bool {
        let Ok(mut s)=self.state.lock() else{return false;};
        if s.stopping {return false;}
        let Some(r)=s.records.get_mut(id) else{return false;};
        r.expire(id,self.driver.now(),&self.driver);
        if r.phase!=Phase::BeforeIssue || r.final_reply.is_some() ||
            !self.review.window_action_approval_current(approval) || !host.alive() {return false;}
        if self.driver.now()>=r.deadline { return false; }
        r.phase=Phase::Issued;
        self.wake.notify_all();
        true
    }

    fn run(self:&Arc<Self>,sub:wire::Submission,host:&Arc<Host>,slot:&Arc<DialogSlot>,
        binding:Option<ReviewBinding>,end:Instant,stop:&mut StopNote,delivery_start:&mut Option<Instant>)->Value {
        let id=sub.id.clone();
        let not=|reason|wire::not_started(&id,reason);
        stop.site="review_binding";
        let Some(binding)=binding else{return not("REVIEW_UNAVAILABLE");};
        if !host.alive() || !self.review.window_action_binding_current(&binding) {return not("REVIEW_UNAVAILABLE");}
        stop.site="submission_target";
        let (t,op)=match sub.into_target(self.owner.clone()) {Ok(p)=>p,Err(e)=>return not(e.code())};
        stop.site="inspect";
        let inspected=match self.driver.inspect(&self.app,&t,op,end,stop) {Ok(p)=>p,Err(e)=>return not(e.code())};
        *stop=StopNote::at("review_transition");
        let review_end=self.driver.now()+REVIEW;
        if !self.transition(&id,Phase::Inspect,Phase::Review,review_end,None) {return not("STOPPED");}
        let active={let sv=Arc::clone(self);let host=Arc::clone(host);let id=id.clone(); move||sv.active(&id,&host)};
        stop.site="review";
        let approved=match self.driver.review(&self.review,Arc::clone(slot),binding,&self.app,&inspected,review_end,active) {
            Ok(FileReview::Approved(a)) if self.driver.now()<review_end => a,
            Ok(FileReview::Approved(_)|FileReview::Expired) => return wire::timed_out(&id,"EXPIRED"),
            Ok(FileReview::Closed) => return wire::timed_out(&id,"CLOSED"),
            Ok(FileReview::Denied) => return wire::final_reply(&id,"DENIED"),
            Err(())=>return not("REVIEW_UNAVAILABLE"),
        };
        stop.site="deliver_transition";
        let issue_end=self.driver.now()+WORK;
        let progress=Arc::new(StopProgress::default());
        if !self.transition(&id,Phase::Review,Phase::BeforeIssue,issue_end,Some(Arc::clone(&progress))) {return not("STOPPED");}
        *delivery_start=Some(self.driver.now());
        *stop=StopNote::tracking("deliver",progress);
        let result=self.driver.deliver(inspected,issue_end,||self.issue(&id,&approved,host),stop);
        match result {
            Delivery::Sent=>wire::final_reply(&id,"SENT"),
            Delivery::Unknown=>wire::final_reply(&id,"OUTCOME_UNKNOWN"),
            Delivery::NotStarted(reason)=> {
                // A driver that got past issue must never claim known non-delivery.
                let committed=self.state.lock().ok().is_none_or(|s|s.records.get(&id).is_none_or(|r|r.phase==Phase::Issued));
                if committed {wire::final_reply(&id,"OUTCOME_UNKNOWN")} else {not(reason.code())}
            }
        }
    }
}

#[cfg(test)]
#[path="window_action_tests.rs"]
mod tests;
