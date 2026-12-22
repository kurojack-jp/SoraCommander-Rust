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
    event:mpsc::Sender<Stage>, answer:Mutex<DialogDecision>, fail_inspect:bool, fail_send:bool,
    extra_dialog: Mutex<Option<Arc<DialogSlot>>>,
    keep_dialog:bool,
    diagnostics: Mutex<Vec<String>>,
    send_failure_site: Mutex<Option<&'static str>>,
    pre_issue_target_change_site: Mutex<Option<&'static str>>,
    proof_id: AtomicU64,
    paired_reviews: AtomicU64,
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
        Ok(*self.0.answer.lock().unwrap())
    }
}

struct Fake(Arc<Script>, Option<WindowIngress>);
impl Driver for Fake {
    type Inspected=Operation;
    fn receipt_ingress(&self) -> Option<&WindowIngress> { self.1.as_ref() }
    fn terminal(&self,id:&str,status:&str,reason:Option<&str>,_:&'static str,_:crate::window_action_log::DebugTiming) {
        submit_receipt(self.receipt_ingress(), id, status, reason);
    }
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
    fn review_evidence(&self,op:&Operation)->Option<ReviewEvidence> {
        let id=self.0.proof_id.load(Ordering::SeqCst);
        if id==0 {None} else {ReviewEvidence::synthetic(op,id as i32)}
    }
    fn review(&self,rev:&OwnerReview,slot:Arc<DialogSlot>,b:ReviewBinding,app:&str,p:&Operation,
        before:Option<&Preview>,end:Instant,active:impl Fn()->bool+Send+Sync+'static)->Result<FileReview,()> {
        if self.0.keep_dialog {self.0.extra_dialog.lock().unwrap().replace(Arc::clone(&slot));}
        let after=Preview{rgb:vec![0;3],width:1,height:1,point:[0,0]};
        let proposal=match before {
            Some(old)=>{
                self.0.paired_reviews.fetch_add(1,Ordering::SeqCst);
                WindowActionProposal::comparison(app,p,old,&after)
            }
            None=>WindowActionProposal::new(app,p,&after),
        }.unwrap();
        rev.review_window_action(slot,proposal,b,end,active).map_err(|_|())
    }
    fn deliver(&self,_:Operation,_:Instant,issue:impl FnOnce()->bool,stop:&mut StopNote)->Delivery {
        self.0.step(Stage::Deliver);
        if self.0.answer_at==44_900 {self.0.advance(46_000);}
        if let Some(site)=*self.0.pre_issue_target_change_site.lock().unwrap() {
            stop.site=site;
            if self.0.proof_id.load(Ordering::SeqCst)>0 {stop.synthetic_patch_change();}
            return Delivery::NotStarted(Reason::TargetChanged);
        }
        if !issue(){return Delivery::NotStarted(Reason::Stopped);}
        self.0.step(Stage::Issued);
        if self.0.fail_send {
            if let Some(site)=*self.0.send_failure_site.lock().unwrap() {stop.site=site;}
            Delivery::Unknown
        } else {Delivery::Sent}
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
        Self::with_receipts(hold, answer, answer_at, fail_inspect, fail_send, keep_dialog, None)
    }
    fn with_receipts(hold:Option<Stage>,answer:DialogDecision,answer_at:u64,fail_inspect:bool,fail_send:bool,
        keep_dialog:bool, ingress: Option<WindowIngress>)->Self {
        let (event,events)=mpsc::channel();
        let script=Arc::new(Script {clock:Instant::now(),elapsed:AtomicU64::new(0),answer_at,hold,
            release:Mutex::new(false),cv:Condvar::new(),event,answer:Mutex::new(answer),fail_inspect,fail_send,
            extra_dialog:Mutex::new(None),keep_dialog,diagnostics:Mutex::default(),send_failure_site:Mutex::default(),pre_issue_target_change_site:Mutex::default(),
            proof_id:AtomicU64::new(0),paired_reviews:AtomicU64::new(0)});
        let watch=SessionWatch::ready_for_test(7);
        let (jobs,_)=review_test_manager(None,None);
        let clock=Arc::clone(&script);
        let review=OwnerReview::for_test(Arc::new(PendingReviews::default()),jobs,watch.clone(),Dialog(Arc::clone(&script)))
            .with_file_test_clock(move||clock.now());
        let owner=OwnerEvidence {sid:"synthetic".into(),session:7,authentication_id:(1,1),active:true,unlocked:true};
        Self {p:Arc::new(Actions {app:"Synthetic.App_0123456789abc".into(),owner,review:Arc::new(review),
            state:Mutex::default(),wake:Condvar::new(),driver:Fake(Arc::clone(&script), ingress)}),script,events,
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
fn window_action_foreground_mismatch_closes_only_text_field_requests_without_issue() {
    for (operation,site,special) in [("focus_only","deliver_patch_after_raise",true),
        ("set_text","deliver_patch_after_raise",true),("click","deliver_patch_after_raise",false),
        ("focus_only","deliver_patch_no_raise",false),("focus_only","deliver_state_after_draw",false)] {
        let f=Fixture::new(None,DialogDecision::Approve,0,false,false,false);
        *f.script.pre_issue_target_change_site.lock().unwrap()=Some(site);
        let mut args=wire::tests::args(ID);
        args["operation"]=serde_json::json!(operation);
        if operation=="set_text" { args["text"]=serde_json::json!("synthetic"); }
        let offer=||f.p.request(args.as_object().unwrap(),
            Some(Host(HostHandle::Fake(Arc::clone(&f.host))))).unwrap();
        assert_eq!(offer(),wire::pending(ID));
        let expected=if special {wire::foreground_picture_needed(ID)}
            else {wire::not_started(ID,"TARGET_CHANGED")};
        assert_eq!(f.ready(),expected);
        assert_eq!(offer(),expected);
        assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect,Stage::Review,Stage::Deliver]);
    }
}

#[test]
fn window_action_paired_review_is_new_once_and_still_stops_on_a_second_pixel_change() {
    for (same_field,changed_again) in [(true,false),(true,true),(false,false)] {
        let f=Fixture::new(None,DialogDecision::Approve,0,false,false,false);
        f.script.proof_id.store(44,Ordering::SeqCst);
        *f.script.pre_issue_target_change_site.lock().unwrap()=Some("deliver_patch_no_raise");
        let offer=|id|{
            let mut args=wire::tests::args(id);
            args["operation"]=serde_json::json!("set_text");
            args["text"]=serde_json::json!("synthetic");
            f.p.request(args.as_object().unwrap(),Some(Host(HostHandle::Fake(Arc::clone(&f.host))))).unwrap()
        };
        assert_eq!(offer(ID),wire::pending(ID));
        let first=wire::not_started(ID,"TARGET_CHANGED");
        assert_eq!(f.ready(),first);
        // Replays only return the finished receipt, never another dialog.
        assert_eq!(offer(ID),first);
        assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect,Stage::Review,Stage::Deliver]);
        assert!(f.p.state.lock().unwrap().recheck.is_some());
        let until=Instant::now()+Duration::from_secs(2);
        while f.p.state.lock().unwrap().worker.as_ref().is_some_and(|w| !w.is_finished()) {
            assert!(Instant::now()<until);
            thread::yield_now();
        }
        if !same_field {f.script.proof_id.store(45,Ordering::SeqCst);}
        if !changed_again {*f.script.pre_issue_target_change_site.lock().unwrap()=None;}
        assert_eq!(offer(OTHER),wire::pending(OTHER));
        let reply=f.p.status(OTHER,Duration::from_secs(5)).unwrap();
        if same_field && !changed_again {
            assert_eq!(reply["status"],"SENT");
            assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect,Stage::Review,Stage::Deliver,Stage::Issued]);
        } else if same_field {
            assert_eq!(reply,wire::not_started(OTHER,"TARGET_CHANGED"));
            assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect,Stage::Review,Stage::Deliver]);
        } else {
            assert_eq!(reply,wire::not_started(OTHER,"TARGET_CHANGED"));
            assert_eq!(f.events.try_iter().collect::<Vec<_>>(),[Stage::Inspect]);
        }
        assert_eq!(f.script.paired_reviews.load(Ordering::SeqCst),u64::from(same_field));
        assert!(f.p.state.lock().unwrap().recheck.is_none());
    }
}

#[test]
fn window_action_terminal_char_failure_records_one_diagnostic() {
    let f=Fixture::new(None,DialogDecision::Approve,0,false,true,false);
    *f.script.send_failure_site.lock().unwrap()=Some("deliver_char_post");
    let mut args=wire::tests::args(ID);
    args["operation"]=serde_json::json!("set_text");
    args["text"]=serde_json::json!("private draft");
    let offer=||f.p.request(args.as_object().unwrap(),
        Some(Host(HostHandle::Fake(Arc::clone(&f.host))))).unwrap();
    assert_eq!(offer(),wire::pending(ID));
    let result=wire::final_reply(ID,"OUTCOME_UNKNOWN");
    assert_eq!(f.ready(),result);
    assert_eq!(offer(),result);
    assert_eq!(&*f.script.diagnostics.lock().unwrap(),&[
        "[DIAG] window_action stop=OUTCOME_UNKNOWN site=deliver_char_post raised=0 attempts=0 ms=0 action=aaaaaaaa"]);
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

#[test]
fn window_action_receipts_record_only_the_winning_terminal_result() {
    for (answer, inspect, send, expired, wanted, why) in [
        (DialogDecision::Approve,false,false,false,"SENT",None),
        (DialogDecision::Deny,false,false,false,"DENIED",None),
        (DialogDecision::Expired,false,false,false,"TIMED_OUT",Some("EXPIRED")),
        (DialogDecision::Closed,false,false,false,"TIMED_OUT",Some("CLOSED")),
        (DialogDecision::Approve,true,false,false,"NOT_STARTED",Some("TARGET_CHANGED")),
        (DialogDecision::Approve,false,true,false,"OUTCOME_UNKNOWN",None),
        (DialogDecision::Approve,false,false,true,"OUTCOME_UNKNOWN",None),
    ] {
        let (ingress, rx) = WindowIngress::window_for_test();
        let answer_at = if answer == DialogDecision::Expired { 45_001 } else { 0 };
        let f = Fixture::with_receipts(expired.then_some(Stage::Issued), answer, answer_at, inspect, send, false, Some(ingress));
        let args = wire::tests::args(ID);
        assert_eq!(f.p.request(args.as_object().unwrap(),None).unwrap(),wire::refused(Some(ID),"HostUnavailable"));
        assert!(rx.try_recv().is_err(), "refusal must not become a receipt");
        assert_eq!(f.offer(ID), wire::pending(ID));
        if expired {
            f.until(Stage::Issued);
            assert_eq!(f.status(ID), wire::pending(ID));
            assert!(rx.try_recv().is_err(), "pending must not become a receipt");
            f.script.advance(15_001);
            assert_eq!(f.status(ID), wire::final_reply(ID,"OUTCOME_UNKNOWN"));
            f.script.release(); // The late SENT attempt must not win or create a second receipt.
        }
        let live = f.ready();
        assert_eq!(live["status"], wanted);
        assert_eq!(live.get("reason").and_then(Value::as_str), why);
        f.p.shutdown().unwrap();
        assert_eq!(f.status(ID), live);
        let receipt = rx.try_recv().unwrap().reply();
        assert_eq!(receipt["action_id"], ID);
        assert_eq!(receipt["recorded_status"], wanted);
        assert_eq!(receipt.get("recorded_reason").and_then(Value::as_str), why);
        assert!(rx.try_recv().is_err(), "only one winning receipt");
    }
}

#[test]
fn window_action_receipt_foreground_picture_reason_and_queue_failure_keep_live_reply() {
    let (ingress, rx) = WindowIngress::window_for_test();
    let f = Fixture::with_receipts(None,DialogDecision::Approve,0,false,false,false,Some(ingress));
    *f.script.pre_issue_target_change_site.lock().unwrap() = Some("deliver_patch_after_raise");
    let mut args = wire::tests::args(ID);
    args["operation"] = serde_json::json!("set_text");
    args["text"] = serde_json::json!("synthetic private marker");
    assert_eq!(f.p.request(args.as_object().unwrap(),
        Some(Host(HostHandle::Fake(Arc::clone(&f.host))))).unwrap(), wire::pending(ID));
    assert_eq!(f.ready(), wire::foreground_picture_needed(ID));
    f.p.shutdown().unwrap();
    let recorded = rx.try_recv().unwrap().reply();
    assert_eq!(recorded["recorded_status"],"NOT_STARTED");
    assert_eq!(recorded["recorded_reason"],"TARGET_CHANGED");
    assert!(!recorded.to_string().contains("synthetic private marker"));
    assert!(rx.try_recv().is_err());

    for disconnected in [false, true] {
        let (ingress, rx) = WindowIngress::window_for_test();
        let kept = if disconnected { drop(rx); None } else {
            for i in 0..32 { ingress.submit_window(&format!("{i:032x}"), receipts::Status::Sent, None); }
            Some(rx)
        };
        let f = Fixture::with_receipts(None,DialogDecision::Deny,0,false,false,false,Some(ingress));
        assert_eq!(f.offer(ID), wire::pending(ID));
        let want = wire::final_reply(ID,"DENIED");
        assert_eq!(serde_json::to_vec(&f.ready()).unwrap(), serde_json::to_vec(&want).unwrap());
        assert_eq!(f.status(ID), want);
        f.p.shutdown().unwrap();
        if let Some(rx) = kept {
            assert_eq!(rx.try_iter().count(), 32);
        }
    }
}

#[test]
#[ignore = "private synthetic directory and native receipt lease only; no window or broker"]
fn window_action_receipt_restarts_without_review_or_delivery() {
    use crate::{broker_runner::tests::fixture,
        command_receipts::{Outcome, live::Worker as CommandWorker},
        owner_storage::{OwnerLease, ensure_owner_storage},
        window_action_receipts::WindowWorker};
    use serde_json::json;
    use std::fs;
    const MISSING: &str = "cccccccccccccccccccccccccccccccc";
    let parent = fixture();
    let storage = ensure_owner_storage(&parent).expect("synthetic Owner storage");
    let name = parent.file_name().unwrap().to_string_lossy();
    let lease_name = format!(r"Local\SoraWindowActionReceiptRestart.{name}");
    let command_name = format!(r"Local\SoraCommandReceiptRestart.{name}");
    let leaf = storage.join("window-action-receipts-v1.json");
    let command_leaf = storage.join("command-receipts-v1.json");

    let (command, command_ingress) = CommandWorker::start_native_fixture(storage.clone(), command_name);
    command_ingress.submit(ID, Outcome::Completed);
    assert_eq!(command.stop(), 0);
    let command_bytes = fs::read(&command_leaf).expect("synthetic command snapshot");

    let off = Fixture::new(None,DialogDecision::Deny,0,false,false,false);
    assert_eq!(serde_json::to_vec(&off.status(MISSING)).unwrap(), br#"{"action_id":"cccccccccccccccccccccccccccccccc","auto_retry":false,"required_action":"REPORT_AND_WAIT","status":"UNKNOWN"}"#);
    assert!(!leaf.exists());
    assert_eq!(off.events.try_iter().count(), 0);

    let (worker, ingress) = WindowWorker::start_window_fixture(storage.clone(), lease_name.clone());
    let before = Fixture::with_receipts(None,DialogDecision::Approve,0,false,false,false,Some(ingress));
    let mut missing = wire::final_reply(MISSING, "UNKNOWN");
    missing["receipt"] = json!("NOT_FOUND");
    assert_eq!(before.status(MISSING), missing);
    assert!(!leaf.exists(), "a lookup does not create a leaf");
    assert_eq!(before.events.try_iter().count(), 0);
    assert_eq!(before.offer(ID), wire::pending(ID));
    let sent = wire::final_reply(ID,"SENT");
    assert_eq!(before.ready(), sent);
    let deadline = Instant::now()+Duration::from_secs(3);
    while before.p.state.lock().unwrap().worker.as_ref().is_some_and(|h| !h.is_finished()) {
        assert!(Instant::now()<deadline, "synthetic delivery did not exit");
        thread::yield_now();
    }
    *before.script.answer.lock().unwrap() = DialogDecision::Deny;
    assert_eq!(before.offer(OTHER), wire::pending(OTHER));
    assert_eq!(before.p.status(OTHER, Duration::from_secs(3)).unwrap(), wire::final_reply(OTHER,"DENIED"));
    // Present-day memory still has priority even if native receipt I/O is busy.
    assert_eq!(before.status(ID), sent);
    assert_eq!(before.events.try_iter().collect::<Vec<_>>(),
        [Stage::Inspect, Stage::Review, Stage::Deliver, Stage::Issued, Stage::Inspect, Stage::Review]);
    before.p.shutdown().unwrap();
    drop(before);
    assert_eq!(worker.stop(), 0);

    let (worker, ingress) = WindowWorker::start_window_fixture(storage.clone(), lease_name.clone());
    let after = Fixture::with_receipts(None,DialogDecision::Deny,0,false,false,false,Some(ingress));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    for (id, wanted) in [(ID, "SENT"),(OTHER, "DENIED")] {
        let got = after.status(id);
        assert_eq!(got, json!({"status":"RECORDED","action_id":id,"recorded_status":wanted,
            "observed_at_utc":got["observed_at_utc"],"source":"RECEIPT","origin_verified":false,
            "required_action":"REPORT_AND_WAIT","auto_retry":false}));
        assert!(got["observed_at_utc"].as_u64().is_some_and(|at| at <= now));
        assert!(wire::WindowAction::Status.validates_reply(&got, Some(id)));
    }
    assert_eq!(after.status(MISSING), missing);
    let mut unavailable = wire::final_reply(MISSING, "UNKNOWN");
    unavailable["receipt"] = json!("UNAVAILABLE");
    {
        let _lease = OwnerLease::acquire_synthetic(&lease_name).unwrap();
        assert_eq!(after.status(MISSING), unavailable);
    }
    fs::write(&leaf, b"synthetically corrupt").unwrap();
    assert_eq!(after.status(MISSING), unavailable);
    assert_eq!(serde_json::to_vec(&off.status(MISSING)).unwrap(),
        serde_json::to_vec(&wire::final_reply(MISSING,"UNKNOWN")).unwrap(), "OFF must not read the corrupt leaf");
    assert_eq!(after.events.try_iter().count(), 0, "no review/deliver on restarted status");
    after.p.shutdown().unwrap();
    drop(after);
    assert_eq!(worker.stop(), 0);
    assert_eq!(fs::read(&command_leaf).unwrap(), command_bytes, "window worker never replaces command leaf");
}
