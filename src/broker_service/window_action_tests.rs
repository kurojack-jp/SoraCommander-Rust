use super::*;
use crate::{
    broker_runner::tests::review_test_manager,
    broker_server::SessionWatch,
    owner_review::{DialogDecision,DialogError,DialogInput,FileDialogInput,OwnerDialog,PendingReviews},
    window_action::Preview,
};
use std::sync::{atomic::{AtomicBool,AtomicU64,Ordering},mpsc};

const ID:&str="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER:&str="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Clone,Copy,PartialEq,Eq,Debug)]
enum Stage { Inspect,Review,Deliver,Issued }

struct Script {
    clock:Instant, elapsed:AtomicU64, answer_at:u64,
    hold:Option<Stage>, release:Mutex<bool>, cv:Condvar,
    event:mpsc::Sender<Stage>, answer:DialogDecision, fail_inspect:bool, fail_send:bool,
    extra_dialog: Mutex<Option<Arc<DialogSlot>>>,
    keep_dialog:bool,
    diagnostics: Mutex<Vec<String>>,
}
impl Script {
    fn step(&self, stage:Stage) {
        self.event.send(stage).unwrap();
        if self.hold==Some(stage) {
            let (gate,_)=self.cv.wait_timeout_while(self.release.lock().unwrap(),Duration::from_secs(8),|b|!*b).unwrap();
            assert!(*gate,"fake worker was not released");
        }
    }
    fn advance(&self, ms:u64) {self.elapsed.store(ms,Ordering::SeqCst);}
    fn now(&self)->Instant {self.clock+Duration::from_millis(self.elapsed.load(Ordering::SeqCst))}
    fn release(&self) { *self.release.lock().unwrap()=true;self.cv.notify_all(); }
}

struct Dialog(Arc<Script>);
impl OwnerDialog for Dialog {
    fn show(&self,_:DialogInput<'_>,_:&mut(dyn FnMut()->bool+Send))->Result<DialogDecision,DialogError> {
        panic!("wrong test dialog")
    }
    fn show_file(&self,_:FileDialogInput<'_>,active:&mut(dyn FnMut()->bool+Send))->Result<DialogDecision,DialogError> {
        assert!(active());
        self.0.step(Stage::Review);
        if !active(){return Err(DialogError::Invalidated);}
        if self.0.answer_at!=0 {self.0.advance(self.0.answer_at);}
        Ok(self.0.answer)
    }
}

struct Fake(Arc<Script>);
impl Driver for Fake {
    type Inspected=Operation;
    fn now(&self)->Instant {self.0.now()}
    fn diagnostic(&self,line:impl std::fmt::Display) {
        self.0.diagnostics.lock().unwrap().push(line.to_string());
    }
    fn inspect(&self,_:&str,_:&Target,op:Operation,_:Instant,_:&mut StopNote)->Result<Operation,Reason> {
        self.0.step(Stage::Inspect);
        if self.0.fail_inspect {return Err(Reason::TargetChanged);}
        if let Operation::SetText(s)=&op {
            if !window_action::valid_text(s) {return Err(Reason::TextRefused);}
        }
        Ok(op)
    }
    fn review(&self,rev:&OwnerReview,slot:Arc<DialogSlot>,b:ReviewBinding,app:&str,p:&Operation,
        end:Instant,active:impl Fn()->bool+Send+Sync+'static)->Result<FileReview,()> {
        if self.0.keep_dialog {self.0.extra_dialog.lock().unwrap().replace(Arc::clone(&slot));}
        let proposal=WindowActionProposal::new(app,p,&Preview{rgb:vec![0;3],width:1,height:1,point:[0,0]}).unwrap();
        rev.review_window_action(slot,proposal,b,end,active).map_err(|_|())
    }
    fn deliver(&self,_:Operation,_:Instant,issue:impl FnOnce()->bool,_:&mut StopNote)->Delivery {
        self.0.step(Stage::Deliver);
        if self.0.answer_at==44_900 {self.0.advance(46_000);}
        if !issue(){return Delivery::NotStarted(Reason::Stopped);}
        self.0.step(Stage::Issued);
        if self.0.fail_send {Delivery::Unknown} else {Delivery::Sent}
    }
}

struct Fixture {
    p:Arc<Actions<Fake>>,
    script:Arc<Script>,
    events:mpsc::Receiver<Stage>,
    host:Arc<AtomicBool>,
    watch:SessionWatch,
}
impl Fixture {
    fn new(hold:Option<Stage>,answer:DialogDecision,answer_at:u64,fail_inspect:bool,fail_send:bool,keep_dialog:bool)->Self {
        let (event,events)=mpsc::channel();
        let script=Arc::new(Script {clock:Instant::now(),elapsed:AtomicU64::new(0),answer_at,hold,
            release:Mutex::new(false),cv:Condvar::new(),event,answer,fail_inspect,fail_send,
            extra_dialog:Mutex::new(None),keep_dialog,diagnostics:Mutex::default()});
        let watch=SessionWatch::ready_for_test(7);
        let (jobs,_)=review_test_manager(None,None);
        let clock=Arc::clone(&script);
        let review=OwnerReview::for_test(Arc::new(PendingReviews::default()),jobs,watch.clone(),Dialog(Arc::clone(&script)))
            .with_file_test_clock(move||clock.now());
        let owner=OwnerEvidence {sid:"synthetic".into(),session:7,authentication_id:(1,1),active:true,unlocked:true};
        Self {p:Arc::new(Actions {app:"Synthetic.App_0123456789abc".into(),owner,review:Arc::new(review),
            state:Mutex::default(),wake:Condvar::new(),driver:Fake(Arc::clone(&script))}),script,events,
            host:Arc::new(AtomicBool::new(true)),watch}
    }
    fn offer(&self,id:&str)->Value {
        let args=wire::tests::args(id);
        self.p.request(args.as_object().unwrap(),Some(Host(HostHandle::Fake(Arc::clone(&self.host))))).unwrap()
    }
    fn status(&self,id:&str)->Value { self.p.status(id,Duration::ZERO).unwrap() }
    fn until(&self,stage:Stage) {
        loop {
            let got=self.events.recv_timeout(Duration::from_secs(4)).expect("fake event");
            if got==stage{return;}
        }
    }
    fn ready(&self)->Value { self.p.status(ID,Duration::from_secs(5)).unwrap() }
}
impl Drop for Fixture {
    fn drop(&mut self) {self.script.release();let _=self.p.shutdown();}
}

#[test]
fn window_action_single_operation_across_phases_and_forever_keeps_ids() {
    for stage in [Stage::Inspect,Stage::Review,Stage::Deliver,Stage::Issued] {
        let f=Fixture::new(Some(stage),DialogDecision::Approve,0,false,false,false);
        assert_eq!(f.offer(ID),wire::pending(ID));
        f.until(stage);
        assert_eq!(f.offer(ID),wire::pending(ID));
        let mut diff=wire::tests::args(ID);diff["operation"]=serde_json::json!("scroll_down");
        assert_eq!(f.p.request(diff.as_object().unwrap(),None).unwrap(),wire::refused(Some(ID),"ActionIdConflict"));
        assert_eq!(f.offer(OTHER),wire::refused(Some(OTHER),"Busy"));
        assert!(f.p.review.reserve_dialog().is_err());
        f.script.release();
        assert_eq!(f.ready(),wire::final_reply(ID,"SENT"));
        assert_eq!(f.offer(ID),wire::final_reply(ID,"SENT"));
        assert!(f.p.shutdown().is_ok());
        assert!(f.p.review.reserve_dialog().is_ok());
    }
}

#[test]
fn window_action_slot_remains_if_another_holder_outlives_worker() {
    let f=Fixture::new(None,DialogDecision::Approve,0,false,false,true);
    assert_eq!(f.offer(ID),wire::pending(ID));
    assert_eq!(f.ready(),wire::final_reply(ID,"SENT"));
    assert!(f.p.review.reserve_dialog().is_err());
    f.script.extra_dialog.lock().unwrap().take();
    f.p.shutdown().unwrap();
    assert!(f.p.review.reserve_dialog().is_ok());
}
#[test]
fn window_action_no_eviction_and_missing_handle_not_recorded() {
    let f=Fixture::new(None,DialogDecision::Deny,0,false,false,false);
    let args=wire::tests::args(ID);
    assert_eq!(f.p.request(args.as_object().unwrap(),None).unwrap(),wire::refused(Some(ID),"HostUnavailable"));
    assert_eq!(f.status(ID),wire::final_reply(ID,"UNKNOWN"));
    assert_eq!(f.offer(ID),wire::pending(ID));
    assert_eq!(f.ready(),wire::final_reply(ID,"DENIED"));
    {
        let mut s=f.p.state.lock().unwrap();
        for i in 1..RECORDS {
            s.records.insert(format!("{i:032x}"),Record{digest:[1;32],phase:Phase::Inspect,
                deadline:f.script.now(),final_reply:Some(wire::final_reply(ID,"DENIED")),delivery_progress:None});
        }
    }
    assert_eq!(f.offer(OTHER),wire::refused(Some(OTHER),"ActionLimit"));
    assert_eq!(f.offer(ID),wire::final_reply(ID,"DENIED"));
}
#[test]
fn window_action_stalls_finalize_without_freeing_worker_or_late_issue() {
    for (stage,ms) in [(Stage::Inspect,15_001),(Stage::Review,50_001),(Stage::Deliver,15_001),(Stage::Issued,15_001)] {
        let f=Fixture::new(Some(stage),DialogDecision::Approve,0,false,false,false);
        assert_eq!(f.offer(ID),wire::pending(ID));f.until(stage);
        f.script.advance(ms);
        let result=if stage==Stage::Issued {wire::final_reply(ID,"OUTCOME_UNKNOWN")}
            else {wire::not_started(ID,"TIMEOUT")};
        assert_eq!(f.status(ID),result);
        assert!(f.p.review.reserve_dialog().is_err());
        assert_eq!(f.offer(OTHER),wire::refused(Some(OTHER),"Busy"));
        f.script.release();
        f.p.shutdown().unwrap();
        assert_eq!(f.status(ID),result);
        let diagnostics=f.script.diagnostics.lock().unwrap();
        if stage==Stage::Issued {
            assert!(diagnostics.is_empty());
        } else {
            assert!(!f.events.try_iter().any(|s|s==Stage::Issued));
            let (site,ms)=match stage {
                Stage::Inspect=>("inspect_expired",0),
                Stage::Review=>("review_expired",0),
                Stage::Deliver=>("deliver_expired",15_001),
                Stage::Issued=>unreachable!(),
            };
            assert_eq!(&*diagnostics,&[format!(
                "[DIAG] window_action stop=TIMEOUT site={site} raised=0 attempts=0 ms={ms} action=aaaaaaaa")]);
        }
    }
}
#[test]
fn window_action_stops_before_issue_not_after() {
    for stage in [Stage::Review,Stage::Deliver,Stage::Issued] {
        for reason in 0..3 {
            let f=Fixture::new(Some(stage),DialogDecision::Approve,0,false,false,false);
            assert_eq!(f.offer(ID),wire::pending(ID)); f.until(stage);
            match reason {0=>f.p.retire(),1=>f.host.store(false,Ordering::Release),_=>f.watch.close_for_test()}
            f.script.release();
            f.p.shutdown().unwrap();
            let out=f.status(ID);
            let expect=if stage==Stage::Issued {wire::final_reply(ID,"SENT")}
                else if stage==Stage::Review {wire::not_started(ID,"REVIEW_UNAVAILABLE")}
                else {wire::not_started(ID,"STOPPED")};
            assert_eq!(out,expect,"stage={stage:?}, case={reason}");
        }
    }
}

#[test]
fn window_action_timing_uses_distinct_review_and_delivery_deadlines() {
    let f=Fixture::new(None,DialogDecision::Approve,44_900,false,false,false);
    assert_eq!(f.offer(ID),wire::pending(ID));
    assert_eq!(f.ready(),wire::final_reply(ID,"SENT"));
    assert_eq!(f.script.elapsed.load(Ordering::Acquire),46_000);
    let f=Fixture::new(None,DialogDecision::Approve,45_001,false,false,false);
    assert_eq!(f.offer(ID),wire::pending(ID));
    assert_eq!(f.ready(),wire::timed_out(ID,"EXPIRED"));
    assert!(!f.events.try_iter().any(|s|s==Stage::Deliver));
}
#[test]
fn window_action_failed_inspect_invalid_text_and_unknown_transport_effect() {
    let f=Fixture::new(None,DialogDecision::Approve,0,true,false,false);
    assert_eq!(f.offer(ID),wire::pending(ID));
    assert_eq!(f.ready(),wire::not_started(ID,"TARGET_CHANGED"));
    assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect]);
    assert_eq!(&*f.script.diagnostics.lock().unwrap(),&[
        "[DIAG] window_action stop=TARGET_CHANGED site=inspect raised=0 attempts=0 ms=0 action=aaaaaaaa"]);
    let f=Fixture::new(None,DialogDecision::Approve,0,false,false,false);
    let mut args=wire::tests::args(ID);args["operation"]=serde_json::json!("set_text");args["text"]=serde_json::json!("bad\n");
    let r=f.p.request(args.as_object().unwrap(),Some(Host(HostHandle::Fake(Arc::clone(&f.host))))).unwrap();
    assert_eq!(r,wire::pending(ID));assert_eq!(f.ready(),wire::not_started(ID,"TEXT_REFUSED"));
    assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect]);
    let f=Fixture::new(None,DialogDecision::Approve,0,false,true,false);
    assert_eq!(f.offer(ID),wire::pending(ID));assert_eq!(f.ready(),wire::final_reply(ID,"OUTCOME_UNKNOWN"));
    assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect,Stage::Review,Stage::Deliver,Stage::Issued]);
    assert!(f.script.diagnostics.lock().unwrap().is_empty());
}

#[test]
fn window_action_status_wait_is_bounded_and_wakes_on_completion_or_retire() {
    let f=Fixture::new(Some(Stage::Deliver),DialogDecision::Approve,0,false,false,false);
    assert_eq!(f.offer(ID),wire::pending(ID));f.until(Stage::Deliver);
    let start=Instant::now();
    assert_eq!(f.p.status(ID,Duration::from_millis(20)).unwrap(),wire::pending(ID));
    assert!(start.elapsed()>=Duration::from_millis(20));
    let waiter=Arc::clone(&f.p);
    let t=thread::spawn(move||waiter.status(ID,Duration::from_secs(20)).unwrap());
    f.script.release();
    assert_eq!(t.join().unwrap(),wire::final_reply(ID,"SENT"));
    let f=Fixture::new(Some(Stage::Deliver),DialogDecision::Approve,0,false,false,false);
    assert_eq!(f.offer(ID),wire::pending(ID));f.until(Stage::Deliver);
    let waiter=Arc::clone(&f.p);
    let t=thread::spawn(move||waiter.status(ID,Duration::from_secs(20)).unwrap());
    f.p.retire();
    assert_eq!(t.join().unwrap(),wire::pending(ID));
}
