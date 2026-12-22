use super::*;
const ID: &str="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(crate) fn args(id:&str)->Value {
    json!({"action_id":id,"operation":"click","point":[0,1],"picture":[96,96],
        "window":{"hwnd":u64::MAX,"pid":u32::MAX,"created":u64::MAX,"rect":[-8,-1088,96,96],"client":[-7,-1088,95,96],"dpi":144},
        "patch":{"origin":[0,u32::MAX],"tiles":STANDARD.encode([0u8;512])}})
}
fn accepts(v:&Value)->bool { WindowAction::Request.accepts(v.as_object().unwrap()) }

#[test]
fn window_action_wire_accepts_exact_fields_and_rejects_shape_errors() {
    let base=args(ID);
    assert!(accepts(&base));
    for key in WindowAction::Request.required() {
        let mut copy=base.clone(); copy.as_object_mut().unwrap().remove(*key);
        assert!(!accepts(&copy));
        copy=base.clone(); copy[*key]=Value::Null;
        assert!(!accepts(&copy));
    }
    for key in ["hwnd","pid","created","rect","client","dpi"] {
        let mut copy=base.clone();copy["window"].as_object_mut().unwrap().remove(key);assert!(!accepts(&copy));
        copy=base.clone();copy["window"][key]=json!("not a number");assert!(!accepts(&copy));
    }
    for key in ["origin","tiles"] {
        let mut copy=base.clone();copy["patch"].as_object_mut().unwrap().remove(key);assert!(!accepts(&copy));
        copy=base.clone();copy["patch"][key]=json!(0);assert!(!accepts(&copy));
    }
    for parent in ["top","window","patch"] {
        let mut copy=base.clone();
        if parent=="top" {copy["app"]=json!("refused");} else {copy[parent]["extra"]=json!(1);}
        assert!(!accepts(&copy));
    }
    for key in ["hwnd","pid","dpi"] {
        let mut copy=base.clone();copy["window"][key]=json!(0);assert!(!accepts(&copy));
    }
    for n in [511,513] {
        let mut copy=base.clone();copy["patch"]["tiles"]=json!(STANDARD.encode(vec![0u8;n]));assert!(!accepts(&copy));
    }
    let mut copy=base.clone();copy["point"]=json!([96,0]);assert!(!accepts(&copy));
    copy["point"]=json!([0,0]);copy["picture"]=json!([0,96]);assert!(!accepts(&copy));
    copy["picture"]=json!([u32::MAX,u32::MAX]);assert!(accepts(&copy));
    copy["window"]["rect"]=json!([i32::MIN,0,i32::MAX,1]);copy["window"]["client"]=json!([0,0,1,1]);assert!(accepts(&copy));
    copy["window"]["rect"]=json!([i64::from(i32::MIN)-1,0,i32::MAX,1]);assert!(!accepts(&copy));
    for client in [[-9,-1088,95,96],[-7,-1089,95,96],[-7,-1088,97,96],[-7,-1088,95,97],
                   [-7,-1088,-7,96],[-7,-1088,95,-1088]] {
        let mut copy=base.clone();
        copy["window"]["client"]=json!(client);
        assert!(!accepts(&copy));
    }
    copy=base.clone();copy["operation"]=json!("set_text");assert!(!accepts(&copy));
    copy["text"]=json!("\t");assert!(accepts(&copy)); // Valid wire; refused by core.
    copy["text"]=json!(99);assert!(!accepts(&copy));
    copy["text"]=json!("\u{20000}".repeat(128));
    let frame=WindowAction::Request.frame(ID,copy.as_object().unwrap().clone()).unwrap();
    assert!(frame.len()<=MAX_REQUEST+4);
    assert_eq!(super::super::decode_frame(&frame,MAX_REQUEST).unwrap()["arguments"],copy);
    copy["operation"]=json!("scroll_up");assert!(!accepts(&copy));
    copy.as_object_mut().unwrap().remove("text");assert!(accepts(&copy));
    copy["operation"]=json!("scroll_down");assert!(accepts(&copy));
    copy["operation"]=json!("focus_only");assert!(accepts(&copy));
    copy["text"]=Value::Null;assert!(!accepts(&copy));
}
#[test]
fn window_action_plan_checks_shape_and_correlation_including_its_own_timeout() {
    let plan = WindowActionPlan::new(WindowAction::Status, ID.into(),
        json!({"action_id":ID}).as_object().unwrap().clone()).unwrap();
    let reply = |result: Value| super::super::encode_frame(
        &json!({"v":super::super::VERSION,"action":"window_action_status","call_id":ID,"result":result}),
        super::super::MAX_REPLY).unwrap();
    let good = timed_out(ID,"CLOSED");
    assert_eq!(plan.finish(&reply(good.clone())).unwrap(),good);
    let foreground=foreground_picture_needed(ID);
    assert_eq!(plan.finish(&reply(foreground.clone())).unwrap(),foreground);
    let mut bad=foreground;
    bad["reason"]=json!("NOT_SUPPORTED");
    assert_eq!(plan.finish(&reply(bad)),Err(ExchangeError::Unconfirmed));
    for (key,value) in [("action_id",json!("1".repeat(32))),("title",json!("private")),
                         ("required_action",json!("TAKE_NEW_PICTURE"))] {
        let mut wrong = good.clone(); wrong[key] = value;
        assert_eq!(plan.finish(&reply(wrong)),Err(ExchangeError::Unconfirmed));
    }
}

#[test]
fn window_action_receipt_wire_is_closed_and_status_only() {
    let plan = WindowActionPlan::new(WindowAction::Status, ID.into(),
        json!({"action_id":ID}).as_object().unwrap().clone()).unwrap();
    let frame = |result: Value| super::super::encode_frame(
        &json!({"v":super::super::VERSION,"action":"window_action_status","call_id":ID,"result":result}),
        super::super::MAX_REPLY).unwrap();
    let good = json!({"status":"RECORDED","action_id":ID,"recorded_status":"SENT",
        "observed_at_utc":1_795_000_000_u64,"source":"RECEIPT","origin_verified":false,
        "required_action":"REPORT_AND_WAIT","auto_retry":false});
    assert_eq!(plan.finish(&frame(good.clone())).unwrap(), good);
    assert!(!WindowAction::Request.validates_reply(&good, Some(ID)));

    let mut with_reason = good.clone();
    with_reason["recorded_status"] = json!("TIMED_OUT");
    with_reason["recorded_reason"] = json!("CLOSED");
    assert_eq!(plan.finish(&frame(with_reason.clone())).unwrap(), with_reason);
    for (key, value) in [("action_id",json!("b".repeat(32))), ("text",json!("synthetic")),
        ("observed_at_utc",json!(-1)), ("observed_at_utc",json!(1.5)), ("observed_at_utc",json!(253_402_300_800_u64)),
        ("recorded_status",json!("REFUSED")), ("recorded_reason",json!("SOURCE_PRIVATE")),
        ("recorded_reason",Value::Null), ("source",json!("LIVE")), ("origin_verified",json!(true)),
        ("required_action",json!("TAKE_NEW_PICTURE")), ("auto_retry",json!(true)), ("receipt",json!("NOT_FOUND"))] {
        let mut bad = good.clone();
        bad[key] = value;
        assert_eq!(plan.finish(&frame(bad)), Err(ExchangeError::Unconfirmed));
    }
    for key in good.as_object().unwrap().keys() {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(key);
        assert_eq!(plan.finish(&frame(bad)), Err(ExchangeError::Unconfirmed));
    }
    assert_eq!(plan.finish(&frame(final_reply(ID,"UNKNOWN"))).unwrap(), final_reply(ID,"UNKNOWN"));
    for outcome in ["NOT_FOUND","UNAVAILABLE","OTHER"] {
        let mut miss = final_reply(ID,"UNKNOWN");
        miss["receipt"] = json!(outcome);
        let got = plan.finish(&frame(miss.clone()));
        if outcome == "OTHER" { assert_eq!(got, Err(ExchangeError::Unconfirmed)); }
        else { assert_eq!(got.unwrap(), miss); }
        assert!(!WindowAction::Request.validates_reply(&miss, Some(ID)));
    }
}

#[test]
fn window_action_capture_fields_round_trip_using_original_pixels() {
    use crate::{screen_capture::ActionPicture,window_action::{physical_point,picture_patch}};
    for (w,h,out,point,inset) in [(136,120,[136,120],[70,60],0),(2500,300,[2048,245],[2047,244],0),
                              (128,128,[128,128],[0,0],0),(95,120,[95,120],[0,0],0),
                              (136,120,[136,120],[18,100],8)] {
        let window = Rect([-21,-57,w-21,h-57]);
        let client = Rect([-21+inset,-57,w-21-inset,h-57-inset]);
        let state = WindowState { hwnd:1,pid:2,created:3,window,client,dpi:144 };
        let pixels: Vec<_> = (0..(w*h*4)).map(|i| (i / 503 % 251) as u8).collect();
        let picture = ActionPicture::from_capture(ID.into(),out,state.clone(),pixels.clone(),std::time::Instant::now());
        let physical = physical_point(window,out,point).unwrap();
        let expected = picture_patch(&pixels,window,client,physical);
        let fields = picture.wire_fields(point);
        if w < 96 { assert!(fields.is_none() && expected.is_none()); continue; }
        let mut fields = fields.unwrap();
        fields.insert("action_id".into(),json!(ID));
        fields.insert("operation".into(),json!("click"));
        assert!(WindowAction::Request.accepts(&fields));
        let parsed = Submission::parse(&fields).unwrap();
        assert_eq!(parsed.hwnd,1);
        assert_eq!(parsed.pid,2);
        assert_eq!(parsed.created,3);
        assert_eq!(parsed.rect,window);
        assert_eq!(parsed.client,client);
        if inset != 0 { assert_eq!(parsed.patch.origin,[8,16]); }
        assert_eq!(parsed.dpi,144);
        assert_eq!(parsed.point,point);
        assert_eq!(parsed.picture,out);
        assert!(parsed.patch == expected.unwrap());
    }
}

#[test]
fn window_action_wait_and_closed_reply_contract() {
    for (value,yes) in [(json!(0),true),(json!(30),true),(json!(0.1),true),(json!(-1),false),
        (json!(30.1),false),(json!("1"),false),(Value::Null,false)] {
        let a=json!({"action_id":ID,"wait_seconds":value});
        assert_eq!(WindowAction::Status.accepts(a.as_object().unwrap()),yes);
    }
    assert_eq!(status_wait(json!({"action_id":ID}).as_object().unwrap()),Some(Duration::from_secs(10)));
    let mut r=vec![pending(ID),timed_out(ID,"EXPIRED"),timed_out(ID,"CLOSED"),
        refused(Some(ID),"Busy")];
    for status in ["SENT","DENIED","OUTCOME_UNKNOWN","UNKNOWN"] {r.push(final_reply(ID,status));}
    for reason in ["TARGET_CHANGED","NOT_IN_FRONT","POINT_REFUSED","NOT_SUPPORTED","TEXT_REFUSED","TIMEOUT",
        "STOPPED","OTHER_WINDOW","UNAVAILABLE","REVIEW_UNAVAILABLE"] {r.push(not_started(ID,reason));}
    for value in r {
        assert!(WindowAction::Status.validates_reply(&value,Some(ID)));
        assert!(!WindowAction::Status.validates_reply(&value,Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")));
        let mut copy=value.clone();copy["extra"]=json!(42);
        assert!(!WindowAction::Status.validates_reply(&copy,Some(ID)));
        if value.get("required_action").is_some(){
            copy=value;copy["required_action"]=json!("wrong");
            assert!(!WindowAction::Status.validates_reply(&copy,Some(ID)));
        }
    }
    assert!(WindowAction::Request.validates_reply(&refused(None,"InvalidArguments"),None));
    assert!(!WindowAction::Request.validates_reply(&refused(None,"InvalidArguments"),Some(ID)));
}
