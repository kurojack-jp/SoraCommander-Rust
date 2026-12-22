//! One admitted window effect, with the global review reservation held throughout.
use crate::{
    broker_link::OwnerEvidence,
    broker_server::ReviewBinding,
    broker_wire::{InvalidCall, window_action as wire},
    owner_review::{DialogSlot, FileApproval, FileReview, OwnerReview, WindowActionProposal, write_diagnostic},
    window_action::{self, Delivery, Inspection, Operation, Preview, Reason, ReviewEvidence, StopNote, StopProgress, Target},
    window_action_receipts::{self as receipts, WindowIngress},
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
use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::{GetProcessId, WaitForSingleObject}};

const RECORDS: usize = 1024;
const WORK: Duration = Duration::from_secs(10);
const REVIEW: Duration = Duration::from_secs(45);
const LATE: Duration = Duration::from_secs(5);
const STOP_WAIT: Duration = Duration::from_secs(15);
const RECHECK_LIFETIME: Duration = Duration::from_secs(120);

pub(super) struct Host(HostHandle);
enum HostHandle {
    Native(OwnedHandle),
    #[cfg(test)]
    Fake(Arc<std::sync::atomic::AtomicBool>),
}
impl Host {
    pub(super) fn new(handle: OwnedHandle) -> Self { Self(HostHandle::Native(handle)) }
    fn same_live(&self,other:&Self) -> bool {
        if !self.alive() || !other.alive() {return false;}
        match (&self.0,&other.0) {
            // Both original and new process handles are still live.
            (HostHandle::Native(a),HostHandle::Native(b)) => {
                let pid=unsafe {GetProcessId(a.as_raw_handle())};
                pid!=0 && pid==unsafe {GetProcessId(b.as_raw_handle())}
            }
            #[cfg(test)]
            (HostHandle::Fake(a),HostHandle::Fake(b))=>Arc::ptr_eq(a,b),
            #[cfg(test)]
            _=>false,
        }
    }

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
        if let Some(status) = reply["status"].as_str() {
            driver.terminal(id,status,reply["reason"].as_str(),stop.site,stop.log_metrics(elapsed));
        }
        match reply["status"].as_str() {
            Some("NOT_STARTED") => {
                if let Some(reason) = reply["reason"].as_str() {
                    driver.diagnostic(stop.line(reason,id,elapsed));
                }
            }
            Some("OUTCOME_UNKNOWN") if self.phase==Phase::Issued && stop.site.starts_with("deliver_") =>
                driver.diagnostic(stop.line("OUTCOME_UNKNOWN",id,elapsed)),
            _ => {}
        }
    }
}

#[derive(Default)]
struct State {
    records: HashMap<String,Record>,
    worker: Option<JoinHandle<()>>,
    stopping: bool,
    recheck: Option<Recheck>,
}

struct Recheck {
    evidence: ReviewEvidence,
    host: Arc<Host>,
    binding: ReviewBinding,
    until: Instant,
}

// Only Rust's unit tests supply another driver. Production always constructs Native.
trait Driver: Send + Sync + 'static {
    type Inspected;
    fn now(&self) -> Instant { Instant::now() }
    fn diagnostic(&self,line:impl std::fmt::Display) { write_diagnostic(line); }
    fn receipt_ingress(&self) -> Option<&WindowIngress> { None }
    fn terminal(&self,_:&str,_:&str,_:Option<&str>,_:&'static str,_:crate::window_action_log::DebugTiming) {}
    fn inspect(&self, app:&str, target:&Target, op:Operation,end:Instant,stop:&mut StopNote) -> Result<Self::Inspected,Reason>;
    fn review_evidence(&self,_:&Self::Inspected)->Option<ReviewEvidence> {None}
    fn review(&self, review:&OwnerReview, slot:Arc<DialogSlot>, binding:ReviewBinding,
        app:&str, item:&Self::Inspected, before:Option<&Preview>, end:Instant, active:impl Fn()->bool+Send+Sync+'static)
        -> Result<FileReview,()>;
    fn deliver(&self, item:Self::Inspected, end:Instant, issue:impl FnOnce()->bool,stop:&mut StopNote)->Delivery;
}

fn submit_receipt(ingress: Option<&WindowIngress>, id: &str, status: &str, reason: Option<&str>) {
    if let Some(ingress) = ingress {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let Some(status) = receipts::Status::parse(status) else { return; };
            let reason = match reason {
                Some(raw) => match receipts::Reason::parse(raw) {
                    Some(reason) => Some(reason),
                    None => return,
                },
                None => None,
            };
            ingress.submit_window(id, status, reason);
        }));
    }
}

struct Native {
    log: Option<crate::window_action_log::Sink>,
    receipts: Option<WindowIngress>,
}
impl Driver for Native {
    type Inspected=Inspection<OwnedHandle>;
    fn receipt_ingress(&self) -> Option<&WindowIngress> { self.receipts.as_ref() }
    fn terminal(&self,id:&str,status:&str,reason:Option<&str>,site:&'static str,
        timing:crate::window_action_log::DebugTiming,
    ) {
        if let Some(log) = &self.log { log.terminal(id,status,reason,site,timing); }
        submit_receipt(self.receipt_ingress(), id, status, reason);
    }
    fn inspect(&self,app:&str,target:&Target,op:Operation,end:Instant,stop:&mut StopNote)->Result<Self::Inspected,Reason> {
        window_action::inspect_target(app,target,op,end,stop)
    }
    fn review_evidence(&self,item:&Self::Inspected)->Option<ReviewEvidence> {item.review_evidence()}
    fn review(&self, review:&OwnerReview, slot:Arc<DialogSlot>, binding:ReviewBinding,
        app:&str, item:&Self::Inspected, before:Option<&Preview>, end:Instant, active:impl Fn()->bool+Send+Sync+'static)
        -> Result<FileReview,()> {
        let proposal=match before {
            Some(previous)=>WindowActionProposal::comparison(app,item.operation(),previous,item.preview()),
            None=>WindowActionProposal::new(app,item.operation(),item.preview()),
        }.ok_or(())?;
        review.review_window_action(slot,proposal,binding,end,active).map_err(|_|())
    }
    fn deliver(&self,item:Self::Inspected,end:Instant,issue:impl FnOnce()->bool,stop:&mut StopNote)->Delivery {
        window_action::deliver(item,end,issue,stop)
    }
}

pub(super) struct Pilot(Arc<Actions<Native>>);
impl Pilot {
    pub(super) fn new(app:String,owner:OwnerEvidence,review:Arc<OwnerReview>,
        log:Option<crate::window_action_log::Sink>, receipts:Option<WindowIngress>,
    )->Self {
        Self(Arc::new(Actions {app,owner,review, state:Mutex::default(),wake:Condvar::new(),driver:Native{log,receipts}}))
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

fn bind_app<'a>(shared:&'a str, picture:Option<&str>) -> Option<&'a str> {
    let apps=crate::tunnel_launch::unified_screen_apps(shared)?;
    match picture {
        Some(app)=>apps.into_iter().find(|candidate| *candidate==app),
        None if apps.len()==1=>apps.first().copied(),
        None=>None,
    }
}

#[test]
fn window_action_requires_the_picture_app_when_more_than_one_is_shared() {
    let a="Synthetic.App_0123456789abc";
    let b="Synthetic.Editor_0123456789abc";
    let shared=format!("{a}+{b}");
    assert_eq!(bind_app(a,None),Some(a));
    assert_eq!(bind_app(&shared,None),None);
    assert_eq!(bind_app(&shared,Some(b)),Some(b));
    assert_eq!(bind_app(&shared,Some("Synthetic.Other_0123456789abc")),None);
    assert_eq!(bind_app(a,Some(b)),None);
}

impl<D:Driver> Actions<D> {
    fn request(self:&Arc<Self>,args:&Map<String,Value>,host:Option<Host>)->Result<Value,()> {
        let Some(sub)=wire::Submission::parse(args) else { return Ok(wire::refused(wire::action_id(args),"InvalidArguments")); };
        let id=sub.id.clone();
        let Some(app)=bind_app(&self.app,sub.app.as_deref()).map(str::to_owned) else {
            return Ok(wire::refused(Some(&id),"InvalidArguments"));
        };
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
        let now=self.driver.now();
        // One candidate only, spent by the next admitted request.
        let recheck=state.recheck.take().filter(|previous| {
            now<previous.until && previous.host.same_live(&host) &&
                self.review.window_action_binding_current(&previous.binding) &&
                previous.evidence.for_request(&app,&sub.operation)
        });
        let end=now+WORK;
        state.records.insert(id.clone(),Record {digest:hash,phase:Phase::Inspect,deadline:end,
            final_reply:None,delivery_progress:None});
        let sv=Arc::clone(self);
        let action=id.clone();
        let spawn=thread::Builder::new().name("sora-window-action".into()).spawn(move||{
            // Keep the original slot until return, including on error or panic.
            let mut stop=StopNote::at("inspect");
            let mut delivery_start=None;
            let mut eligible_recheck=None;
            let reply=catch_unwind(AssertUnwindSafe(||sv.run(sub,&app,&host,&slot,binding,end,&mut stop,&mut delivery_start,recheck,&mut eligible_recheck)))
                .unwrap_or_else(|_| {
                    // Keep recorded counters but never use panic payloads as diagnostic text.
                    stop.worker_panicked();
                    sv.panic_reply(&action)
                });
            sv.finish(&action,reply,&stop,delivery_start,eligible_recheck);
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
        let mut recovered = None;
        let mut state=self.state.lock().map_err(|_|())?;
        loop {
            let stopping=state.stopping;
            let now=self.driver.now();
            if state.recheck.as_ref().is_some_and(|recheck| now>=recheck.until) {state.recheck=None;}
            let Some(r)=state.records.get_mut(id) else {
                if let Some(reply) = recovered { return Ok(reply); }
                let mut reply = wire::final_reply(id, "UNKNOWN");
                let Some(ingress) = self.driver.receipt_ingress() else { return Ok(reply); };
                // A status-only read must not hold up admission or finalization.
                drop(state);
                match ingress.lookup(id) {
                    Ok(Some(receipt)) => reply = receipt.reply(),
                    Ok(None) => reply["receipt"] = serde_json::json!("NOT_FOUND"),
                    Err(()) => reply["receipt"] = serde_json::json!("UNAVAILABLE"),
                }
                recovered = Some(reply);
                // If the ID was admitted while reading, the live record wins.
                state = self.state.lock().map_err(|_| ())?;
                continue;
            };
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
        if let Ok(mut s)=self.state.lock() {s.stopping=true;s.recheck=None;}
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

    fn finish(&self,id:&str,v:Value,stop:&StopNote,delivery_start:Option<Instant>,recheck:Option<Recheck>) {
        if let Ok(mut s)=self.state.lock() {
            let mut keep=false;
            if let Some(r)=s.records.get_mut(id) {
                let now=self.driver.now();
                r.expire(id,now,&self.driver);
                keep=r.final_reply.is_none() && r.phase==Phase::BeforeIssue
                    && v["status"]=="NOT_STARTED" && v["reason"]=="TARGET_CHANGED";
                let elapsed=delivery_start.map_or(Duration::ZERO,|start|now.saturating_duration_since(start));
                r.finish(id,v,stop,elapsed,&self.driver);
            }
            if keep && !s.stopping {s.recheck=recheck;}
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

    fn run(self:&Arc<Self>,sub:wire::Submission,app:&str,host:&Arc<Host>,slot:&Arc<DialogSlot>,
        binding:Option<ReviewBinding>,end:Instant,stop:&mut StopNote,delivery_start:&mut Option<Instant>,
        recheck:Option<Recheck>, eligible_recheck:&mut Option<Recheck>,
    )->Value {
        let id=sub.id.clone();
        let not=|reason|wire::not_started(&id,reason);
        stop.site="review_binding";
        let Some(binding)=binding else{return not("REVIEW_UNAVAILABLE");};
        if !host.alive() || !self.review.window_action_binding_current(&binding) {return not("REVIEW_UNAVAILABLE");}
        stop.site="submission_target";
        let (t,op)=match sub.into_target(self.owner.clone()) {Ok(p)=>p,Err(e)=>return not(e.code())};
        stop.site="inspect";
        let text_field=matches!(op,Operation::FocusOnly | Operation::SetText(_));
        let inspected=match self.driver.inspect(app,&t,op,end,stop) {Ok(p)=>p,Err(e)=>return not(e.code())};
        let evidence=self.driver.review_evidence(&inspected);
        if let Some(old)=recheck.as_ref() {
            stop.site="inspect_recheck_same_field";
            if !evidence.as_ref().is_some_and(|new|old.evidence.same_target(new)) {
                return not("TARGET_CHANGED");
            }
        }
        let before=recheck.as_ref().map(|old|&old.evidence.preview);
        let original_binding=binding.clone();
        *stop=StopNote::at("review_transition");
        let review_end=self.driver.now()+REVIEW;
        if !self.transition(&id,Phase::Inspect,Phase::Review,review_end,None) {return not("STOPPED");}
        let active={let sv=Arc::clone(self);let host=Arc::clone(host);let id=id.clone(); move||sv.active(&id,&host)};
        stop.site="review";
        let approved=match self.driver.review(&self.review,Arc::clone(slot),binding,app,&inspected,before,review_end,active) {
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
                if committed {
                    wire::final_reply(&id,"OUTCOME_UNKNOWN")
                } else {
                    if reason==Reason::TargetChanged && stop.is_delivery_patch_change() && recheck.is_none() {
                        if let Some(evidence)=evidence {
                            *eligible_recheck=Some(Recheck{evidence,host:Arc::clone(host),binding:original_binding,
                                until:self.driver.now()+RECHECK_LIFETIME});
                        }
                    }
                    if text_field && reason==Reason::TargetChanged && stop.site=="deliver_patch_after_raise" {
                        wire::foreground_picture_needed(&id)
                    } else { not(reason.code()) }
                }
            }
        }
    }
}

#[cfg(test)]
#[path="window_action_tests.rs"]
mod tests;
