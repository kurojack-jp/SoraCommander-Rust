//! Host-only latest-picture state. The Broker alone reviews and performs an operation.
use crate::broker_read::{BrokerRead, call_id};
use serde_json::{Map, Value, json};
use sora_commander_rust::{
    broker_wire::{ExchangeError, window_action::{WindowAction, WindowActionPlan}},
    screen_capture::{ActionPicture, CaptureError, ScreenImage},
};
use std::{sync::{Arc, Mutex}, time::{Duration, Instant}};

const LIFETIME: Duration = Duration::from_secs(120);
const CAPTURE_BUDGET: Duration = Duration::from_secs(8);
const ID_PATTERN: &str = "^[0-9a-f]{32}$";

// No if/then/else here: MCP clients may refuse a tool with top-level conditions. Request::parse checks text.
pub(crate) fn request_schema() -> Arc<Map<String, Value>> {
    schema(json!({"type":"object","additionalProperties":false,
        "required":["action_id","image_id","operation","x","y"],
        "properties":{
            "action_id":{"type":"string","pattern":ID_PATTERN,
                "description":"A new random ID for each new operation. Keep it for window_action_status."},
            "image_id":{"type":"string","pattern":ID_PATTERN,
                "description":"The image_id of the newest capture_window picture."},
            "operation":{"type":"string","enum":["click","scroll_up","scroll_down","set_text","focus_only"]},
            "x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},
            "text":{"type":"string","description":"Required for set_text. Leave it out for every other operation."}}}))
}

pub(crate) fn status_schema() -> Arc<Map<String, Value>> {
    schema(json!({"type":"object","additionalProperties":false,"required":["action_id"],
        "properties":{"action_id":{"type":"string","pattern":ID_PATTERN},
            "wait_seconds":{"type":"number","minimum":0,"maximum":30,"default":10}}}))
}

fn schema(value: Value) -> Arc<Map<String, Value>> {
    match value { Value::Object(map) => Arc::new(map), _ => unreachable!() }
}

enum Picture {
    Captured(ActionPicture,Option<String>),
    #[cfg(test)]
    Fake { id: String, drawn: Instant, app: Option<&'static str> },
}

impl Picture {
    fn id(&self) -> &str {
        match self {
            Self::Captured(p,_) => p.id(),
            #[cfg(test)]
            Self::Fake { id, .. } => id,
        }
    }

    fn age_at(&self, now: Instant) -> Duration {
        match self {
            Self::Captured(p,_) => p.age_at(now),
            #[cfg(test)]
            Self::Fake { drawn, .. } => now.saturating_duration_since(*drawn),
        }
    }

    fn app(&self) -> Option<&str> {
        match self {
            Self::Captured(_,app)=>app.as_deref(),
            #[cfg(test)]
            Self::Fake {app,..}=>*app,
        }
    }

    fn wire_fields(&self, point: [u32; 2]) -> Option<Map<String, Value>> {
        match self {
            Self::Captured(p,_) => p.wire_fields(point),
            #[cfg(test)]
            Self::Fake { .. } => (point[0] < 100 && point[1] < 100).then(||
                json!({"point":point,"picture":[100,100],
                    "window":{"hwnd":123,"pid":456,"created":789,"rect":[0,0,100,100],"client":[0,0,100,100],"dpi":96},
                    "patch":{"origin":[0,0],"tiles":format!("{}=", "A".repeat(683))}})
                    .as_object_mut().map(std::mem::take).unwrap()),
        }
    }
}

#[derive(Default)]
struct State {
    picture: Option<Picture>,
    generation: u64,
    open: Option<String>,
}

impl State {
    fn invalidate(&mut self) {
        self.picture = None;
        self.generation = self.generation.wrapping_add(1);
    }

    fn finish(&mut self, id: &str) {
        if self.open.as_deref() == Some(id) {
            self.open = None;
            self.invalidate();
        }
    }
}

struct CaptureTicket { generation: u64, deadline: Instant }

pub(crate) struct WindowActions {
    broker: BrokerRead,
    state: Mutex<State>,
    // The non-queuing RPC guard spans reply handling as well as the exchange.
    // On cancellation BrokerRead separately retains its own in-flight guard.
    rpc: tokio::sync::Mutex<()>,
}

impl WindowActions {
    pub(crate) fn new(broker: BrokerRead) -> Self {
        Self { broker, state: Mutex::default(), rpc: tokio::sync::Mutex::new(()) }
    }

    pub(crate) fn close(&self) { self.broker.close(); }

    fn begin_capture(&self, now: Instant) -> Result<CaptureTicket, CaptureError> {
        let mut state = self.state.lock().map_err(|_| CaptureError::Unavailable)?;
        state.invalidate();
        Ok(CaptureTicket { generation: state.generation, deadline: now + CAPTURE_BUDGET })
    }

    fn retain(&self, ticket: CaptureTicket, picture: Option<Picture>, now: Instant) -> Result<(), CaptureError> {
        if now >= ticket.deadline { return Err(CaptureError::CaptureTimeout); }
        let mut state = self.state.lock().map_err(|_| CaptureError::Unavailable)?;
        if ticket.generation == state.generation { state.picture = picture; }
        Ok(())
    }

    pub(crate) async fn capture(&self, source: &crate::ScreenSource) -> Result<ScreenImage, CaptureError> {
        self.capture_for_app(source,None).await
    }

    pub(crate) async fn capture_for_app(&self, source: &crate::ScreenSource, app: Option<&str>) -> Result<ScreenImage, CaptureError> {
        let ticket = self.begin_capture(Instant::now())?;
        let (mut image, picture) = match source {
            crate::ScreenSource::Native(screen) => screen.capture_for_action().await?,
            crate::ScreenSource::Multi(_) => return Err(CaptureError::Unavailable),
            #[cfg(test)]
            crate::ScreenSource::Fake(screen) => (screen()?, None),
        };
        if let Some(app) = app { image.metadata["app"]=json!(app); }
        self.retain(ticket, picture.map(|picture|Picture::Captured(picture,app.map(str::to_owned))), Instant::now())?;
        Ok(image)
    }

    pub(crate) async fn request(&self, args: Map<String, Value>) -> Value {
        self.request_at(args, Instant::now).await
    }

    async fn request_at(&self, args: Map<String, Value>, now: impl FnOnce() -> Instant) -> Value {
        let id = id_field(&args, "action_id");
        let Some(input) = id.and_then(|id| Request::parse(&args, id)) else { return refusal(id, "InvalidArguments"); };
        let id = input.id;
        let (plan, _rpc) = {
            let Ok(mut state) = self.state.lock() else { return refusal(Some(id), "BrokerUnavailable"); };
            if let Some(error) = self.broker.action_limit(id) { return refusal(Some(id), error); }
            if let Some(open) = &state.open { return refusal(Some(open), "ActionStillOpen"); }
            let Some(picture) = state.picture.as_ref().filter(|p| p.id() == input.image) else {
                return refusal(Some(id), "PictureNotLatest");
            };
            if picture.age_at(now()) > LIFETIME {
                state.invalidate();
                return refusal(Some(id), "PictureExpired");
            }
            let point = u32::try_from(input.point[0]).ok().zip(u32::try_from(input.point[1]).ok()).map(|(x,y)| [x,y]);
            let Some(mut fields) = point.and_then(|point| picture.wire_fields(point)) else {
                return refusal(Some(id), "PointRefused");
            };
            if let Some(app)=picture.app() { fields.insert("app".into(),json!(app)); }
            fields.insert("action_id".into(), json!(id));
            fields.insert("operation".into(), json!(input.operation));
            if let Some(text) = input.text { fields.insert("text".into(), json!(text)); }
            let Some(call) = call_id() else { return refusal(Some(id), "BrokerUnavailable"); };
            let Ok(plan) = WindowActionPlan::new(WindowAction::Request, call, fields) else {
                return refusal(Some(id), "InvalidArguments");
            };
            let rpc = self.rpc.try_lock();
            state.invalidate();
            let Ok(rpc) = rpc else { return refusal(Some(id), "BrokerUnavailable"); };
            state.open = Some(id.to_owned());
            (plan, rpc)
        };
        let result = self.broker.window_action(plan, Some(id)).await;
        let value = match result {
            Ok(value) => value,
            Err(ExchangeError::BeforeSend) => refusal(Some(id), "BrokerUnavailable"),
            Err(_) => json!({"status":"OUTCOME_UNKNOWN","action_id":id,"required_action":"REPORT_AND_WAIT","auto_retry":false}),
        };
        if !matches!(value["status"].as_str(), Some("PENDING" | "OUTCOME_UNKNOWN")) {
            self.finish(id);
        }
        with_next(value, true)
    }

    pub(crate) async fn status(&self, args: Map<String, Value>) -> Value {
        let id = id_field(&args, "action_id");
        let Some(id) = id else { return refusal(None, "InvalidArguments"); };
        if !WindowAction::Status.accepts(&args) { return refusal(Some(id), "InvalidArguments"); }
        let Some(call) = call_id() else { return refusal(Some(id), "StatusUnavailable"); };
        let plan = WindowActionPlan::new(WindowAction::Status, call, args.clone());
        let (Ok(plan), Ok(_rpc)) = (plan, self.rpc.try_lock()) else { return refusal(Some(id), "StatusUnavailable"); };
        let Ok(value) = self.broker.window_action(plan, None).await else { return refusal(Some(id), "StatusUnavailable"); };
        if !matches!(value["status"].as_str(), Some("PENDING" | "REFUSED")) {
            self.finish(id);
        }
        with_next(value, false)
    }

    fn finish(&self, id: &str) {
        if let Ok(mut state) = self.state.lock() { state.finish(id); }
    }
}

struct Request<'a> { id: &'a str, image: &'a str, point: [u64; 2], operation: &'a str, text: Option<&'a str> }

impl<'a> Request<'a> {
    fn parse(args: &'a Map<String, Value>, id: &'a str) -> Option<Self> {
        let image = id_field(args, "image_id")?;
        let operation = args.get("operation")?.as_str()?;
        let text = match (operation, args.get("text")) {
            ("click" | "scroll_up" | "scroll_down" | "focus_only", None) => None,
            ("set_text", Some(text)) => Some(text.as_str()?),
            _ => return None,
        };
        if args.len() != 5 + usize::from(text.is_some()) { return None; }
        let xy = |axis| args.get(axis)?.as_u64();
        Some(Self { id, image, point: [xy("x")?,xy("y")?], operation, text })
    }
}

pub(crate) fn id_field<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)?.as_str().filter(|id| id.len() == 32 && id.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

pub(crate) fn refusal(id: Option<&str>, error: &'static str) -> Value {
    let mut value = json!({"status":"REFUSED","error":error,"auto_retry":false});
    if let Some(id) = id { value["action_id"] = json!(id); }
    with_next(value, false)
}

fn with_next(mut value: Value, request: bool) -> Value {
    let next = match value["status"].as_str() {
        Some("PENDING") => "Call window_action_status with the same action_id. Never send the request again.",
        Some("SENT") => "Sent only means the input was delivered, not that it was saved or finished. Take one new picture of the same window and compare it with what you expected. Report SENT and what you see separately: EXPECTED, NO_VISIBLE_CHANGE, or INDETERMINATE if another window is open, the place is gone or unreadable, or you are unsure. This is a visual judgement, not proof. Saving was not checked. Unless it is EXPECTED, stop and ask the Owner. Never repeat the operation, press Enter or click just to check.",
        Some("NOT_STARTED") if value["required_action"] == sora_commander_rust::broker_wire::window_action::TAKE_NEW_FOREGROUND_PICTURE =>
            "The application was brought to the front, then the approved image no longer matched. The requested focus or text operation did not run. Ask the Owner to keep the application in front, call capture_window once and inspect the fresh image. Report what you see and wait for a new instruction. Do not resend; any new action requires a fresh image and its own Owner approval.",
        Some("NOT_STARTED") if value["required_action"] == "TAKE_NEW_PICTURE" =>
            "Nothing was done. Take a new picture before you decide.",
        Some("DENIED" | "TIMED_OUT") =>
            "Nothing was done. Tell the Owner and wait. Do not ask again without a new instruction.",
        Some("OUTCOME_UNKNOWN") if request =>
            "It may have happened. Call window_action_status with the same action_id. Never send it again.",
        Some("RECORDED") =>
            "This is a record from an earlier run, not the current window state. Never resend the operation, even with a new ID. If the current state is needed, tell the Owner before taking one new picture. Report the record to the Owner and wait.",
        Some("OUTCOME_UNKNOWN" | "UNKNOWN") =>
            "It may have happened. Tell the Owner and wait. Never send it again, also not with a new ID.",
        Some("REFUSED") => match value["error"].as_str() {
            Some("PictureNotLatest" | "PictureExpired" | "PointRefused") =>
                "Nothing was sent. Take a new picture.",
            Some("ActionIdUsed" | "ActionStillOpen") =>
                "Nothing new was sent. Call window_action_status with the original action_id.",
            Some("StatusUnavailable") =>
                "The state could not be read. Call window_action_status once more with the same action_id; if it fails again, tell the Owner and wait.",
            Some("Busy") =>
                "This call did nothing. Another review or operation is open on this PC. Tell the Owner and wait.",
            _ => "This call did nothing. Tell the Owner and wait.",
        },
        _ => "Nothing was done. Tell the Owner and wait.",
    };
    value["next"] = json!(next);
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicUsize,Ordering}, mpsc};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const IMAGE: &str = "cccccccccccccccccccccccccccccccc";
    const SECRET: &str = "synthetic-private";
    fn args(value: Value) -> Map<String,Value> { value.as_object().unwrap().clone() }
    fn request(id: &str) -> Map<String,Value> {
        args(json!({"action_id":id,"image_id":IMAGE,"operation":"click","x":3,"y":6}))
    }
    fn status(id: &str) -> Map<String,Value> { args(json!({"action_id":id,"wait_seconds":0})) }
    fn response(plan: &WindowActionPlan, mut result: Value) -> Vec<u8> {
        let frame: Value = serde_json::from_slice(&plan.frame()[4..]).unwrap();
        result["action_id"] = frame["arguments"]["action_id"].clone();
        result["auto_retry"] = json!(false);
        let message = json!({"v":frame["v"],"action":frame["action"],"call_id":frame["call_id"],"result":result});
        let bytes = serde_json::to_vec(&message).unwrap();
        let mut out = (bytes.len() as u32).to_le_bytes().to_vec();
        out.extend(bytes);
        out
    }
    fn retain(host: &WindowActions, now: Instant) {
        host.retain(host.begin_capture(now).unwrap(), Some(Picture::Fake {id: IMAGE.into(), drawn: now, app: None}), now).unwrap();
    }
    fn kept(host: &WindowActions) -> bool { host.state.lock().unwrap().picture.is_some() }
    fn open(host: &WindowActions) -> Option<String> { host.state.lock().unwrap().open.clone() }

    #[tokio::test]
    async fn window_action_receipt_status_is_not_a_new_request_or_a_live_picture() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let host = WindowActions::new(BrokerRead::with_window_exchange(move |plan, _| {
            let frame: Value = serde_json::from_slice(&plan.frame()[4..]).unwrap();
            assert_eq!(frame["action"], "window_action_status");
            assert_eq!(frame["arguments"]["action_id"], A);
            count.fetch_add(1, Ordering::SeqCst);
            Ok(response(plan, json!({"status":"RECORDED","recorded_status":"SENT",
                "observed_at_utc":1_795_000_000_u64,"source":"RECEIPT","origin_verified":false,
                "required_action":"REPORT_AND_WAIT"})))
        }));
        let got = host.status(status(A)).await;
        assert_eq!(got["status"], "RECORDED");
        assert_eq!(got["action_id"], A);
        assert_eq!(got["recorded_status"], "SENT");
        assert_eq!(got["auto_retry"], false);
        let advice = got["next"].as_str().unwrap();
        for exact in ["earlier run", "not the current window state", "even with a new ID",
            "tell the Owner before taking one new picture", "Report the record to the Owner and wait"] {
            assert!(advice.contains(exact));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn window_action_focus_only_transport_has_no_text() {
        let host = WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
            let frame: Value = serde_json::from_slice(&plan.frame()[4..]).unwrap();
            assert_eq!(frame["arguments"]["operation"],"focus_only");
            assert!(frame["arguments"].get("text").is_none());
            assert!(admit());
            Ok(response(plan,json!({"status":"PENDING"})))
        }));
        retain(&host,Instant::now());
        let mut focus = request(A);
        focus.insert("operation".into(),json!("focus_only"));
        let mut invalid = focus.clone();
        invalid.insert("text".into(),Value::Null);
        assert_eq!(host.request(invalid).await["error"],"InvalidArguments");
        assert!(kept(&host));
        assert_eq!(host.request(focus).await["status"],"PENDING");
    }

    #[tokio::test]
    async fn window_action_preflight_order_consumption_and_age_boundaries() {
        let sent = Arc::new(AtomicUsize::new(0));
        let count = sent.clone();
        let host = WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
            assert!(admit());
            count.fetch_add(1,Ordering::SeqCst);
            Ok(response(plan,json!({"status":"PENDING"})))
        }));
        let now = Instant::now();
        retain(&host,now);
        let mut bad = request(A);
        bad.insert("secret".into(),json!(SECRET));
        let reply = host.request(bad).await;
        assert_eq!(reply["error"],"InvalidArguments");
        assert!(!reply.to_string().contains(SECRET) && kept(&host));
        for (operation,text) in [("set_text",None),("click",Some("synthetic")),("scroll_down",Some("synthetic"))] {
            let mut bad = request(A);
            bad.insert("operation".into(),json!(operation));
            if let Some(text) = text { bad.insert("text".into(),json!(text)); }
            assert_eq!(host.request(bad).await["error"],"InvalidArguments");
            assert!(kept(&host));
        }
        for key in ["if","then","else","not","oneOf","anyOf","allOf"] {
            assert!(!request_schema().contains_key(key) && !status_schema().contains_key(key));
        }
        let mut bad = request(A);
        bad.insert("image_id".into(),json!(B));
        assert_eq!(host.request(bad).await["error"],"PictureNotLatest");
        let mut bad = request(A);
        bad.insert("x".into(),json!(100));
        assert_eq!(host.request(bad).await["error"],"PointRefused");
        let mut bad = request(A);
        bad.insert("operation".into(),json!("set_text"));
        bad.insert("text".into(),json!("界".repeat(3000)));
        assert_eq!(host.request(bad).await["error"],"InvalidArguments");
        assert!(kept(&host));
        assert_eq!(sent.load(Ordering::SeqCst),0);
        assert_eq!(host.request_at(request(A),|| now + LIFETIME + Duration::from_nanos(1)).await["error"],"PictureExpired");
        assert!(!kept(&host));
        retain(&host,now);
        assert_eq!(host.request_at(request(A),|| now + LIFETIME).await["status"],"PENDING");
        assert!(!kept(&host));
        assert_eq!(host.request(request(A)).await["error"],"ActionIdUsed");
        let reply = host.request(request(B)).await;
        assert_eq!(reply["error"],"ActionStillOpen");
        assert_eq!(reply["action_id"],A);
        assert_eq!(sent.load(Ordering::SeqCst),1);
    }

    #[tokio::test]
    async fn window_action_multi_picture_binds_app_even_if_public_caller_tries_to_swap_it() {
        let app="Synthetic.Editor_0123456789abc";
        let host=WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
            assert!(admit());
            let frame:Value=serde_json::from_slice(&plan.frame()[4..]).unwrap();
            assert_eq!(frame["arguments"]["app"],app);
            Ok(response(plan,json!({"status":"PENDING"})))
        }));
        let now=Instant::now();
        let ticket=host.begin_capture(now).unwrap();
        host.retain(ticket,Some(Picture::Fake{id:IMAGE.into(),drawn:now,app:Some(app)}),now).unwrap();
        let mut forged=request(A);
        forged.insert("app".into(),json!("Synthetic.Other_0123456789abc"));
        assert_eq!(host.request(forged).await["error"],"InvalidArguments");
        assert_eq!(host.request(request(A)).await["status"],"PENDING");
    }


    #[tokio::test]
    async fn window_action_stores_one_picture_and_drops_it_on_failed_late_or_final_capture_paths() {
        let host = WindowActions::new(BrokerRead::with_window_exchange(|plan,admit| {
            assert!(admit());
            let terminal = if matches!(serde_json::from_slice::<Value>(&plan.frame()[4..]).unwrap()["action"].as_str(), Some("window_action_status")) {
                json!({"status":"UNKNOWN","required_action":"REPORT_AND_WAIT"})
            } else { json!({"status":"PENDING"}) };
            Ok(response(plan,terminal))
        }));
        let now = Instant::now();
        retain(&host,now);
        assert_eq!(host.request(request(A)).await["status"],"PENDING");
        retain(&host,now);
        assert_eq!(host.status(status(B)).await["status"],"UNKNOWN");
        assert!(kept(&host));
        assert_eq!(open(&host).as_deref(),Some(A));
        let result = host.status(status(A)).await;
        assert_eq!(result["status"],"UNKNOWN");
        assert!(result["next"].as_str().unwrap().contains("It may have happened"));
        assert!(!kept(&host) && open(&host).is_none());
        retain(&host,now);
        let old = host.begin_capture(now).unwrap();
        assert!(!kept(&host));
        retain(&host,now);
        host.retain(old,Some(Picture::Fake {id:B.into(),drawn:now, app: None}),now).unwrap();
        assert_eq!(host.state.lock().unwrap().picture.as_ref().unwrap().id(),IMAGE);
        let failed = crate::ScreenSource::Fake(Arc::new(|| Err(CaptureError::Unavailable)));
        assert!(matches!(host.capture(&failed).await,Err(CaptureError::Unavailable)));
        assert!(!kept(&host));
        let ticket = host.begin_capture(now).unwrap();
        assert_eq!(host.retain(ticket,Some(Picture::Fake {id:B.into(),drawn:now, app: None}),now+CAPTURE_BUDGET),
                   Err(CaptureError::CaptureTimeout));
        assert!(!kept(&host));
    }

    #[tokio::test]
    async fn window_action_foreground_change_requires_fresh_capture_and_new_explicit_request() {
        use sora_commander_rust::broker_wire::window_action::TAKE_NEW_FOREGROUND_PICTURE;
        let offers=Arc::new(AtomicUsize::new(0));
        let calls=offers.clone();
        let host=WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
            assert!(admit());
            let frame: Value=serde_json::from_slice(&plan.frame()[4..]).unwrap();
            let result=if frame["action"]=="window_action_status" {
                json!({"status":"NOT_STARTED","reason":"TARGET_CHANGED","required_action":TAKE_NEW_FOREGROUND_PICTURE})
            } else {
                calls.fetch_add(1,Ordering::SeqCst);
                json!({"status":"PENDING"})
            };
            Ok(response(plan,result))
        }));
        let now=Instant::now();
        retain(&host,now);
        let mut first=request(A);
        first.insert("operation".into(),json!("focus_only"));
        assert_eq!(host.request(first).await["status"],"PENDING");
        retain(&host,now); // A picture taken during review is too early.
        let terminal=host.status(status(A)).await;
        assert_eq!(terminal["required_action"],TAKE_NEW_FOREGROUND_PICTURE);
        assert!(terminal["next"].as_str().unwrap().contains("wait for a new instruction"));
        assert_eq!(terminal["auto_retry"],false);
        assert!(!kept(&host) && open(&host).is_none());
        assert_eq!(host.request(request(B)).await["error"],"PictureNotLatest");
        assert_eq!(offers.load(Ordering::SeqCst),1);
        let ticket=host.begin_capture(now).unwrap();
        host.retain(ticket,Some(Picture::Fake {id:B.into(),drawn:now, app: None}),now).unwrap();
        assert_eq!(host.status(status(A)).await,terminal); // Querying the old result does not invalidate the new picture.
        assert!(kept(&host));
        let mut fresh=request(B);
        fresh.insert("image_id".into(),json!(B));
        fresh.insert("operation".into(),json!("focus_only"));
        assert_eq!(host.request(fresh).await["status"],"PENDING");
        assert_eq!(offers.load(Ordering::SeqCst),2);
    }

    #[tokio::test]
    async fn window_action_sent_from_status_gives_the_same_guidance_without_a_second_request() {
        let offers = Arc::new(AtomicUsize::new(0));
        let calls = offers.clone();
        let host = WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
            assert!(admit());
            let frame: Value = serde_json::from_slice(&plan.frame()[4..]).unwrap();
            let result = if frame["action"] == "window_action_status" {
                json!({"status":"SENT","required_action":"TAKE_NEW_PICTURE"})
            } else {
                assert_eq!(frame["action"],"request_window_action");
                calls.fetch_add(1,Ordering::SeqCst);
                json!({"status":"PENDING"})
            };
            Ok(response(plan,result))
        }));
        retain(&host,Instant::now());
        assert_eq!(host.request(request(A)).await["status"],"PENDING");
        let terminal = host.status(status(A)).await;
        assert_eq!(terminal["status"],"SENT");
        assert!(terminal["next"].as_str().unwrap().contains("NO_VISIBLE_CHANGE"));
        assert_eq!(terminal["auto_retry"],false);
        assert_eq!(offers.load(Ordering::SeqCst),1);
    }

    #[tokio::test]
    async fn window_action_uncertain_or_refused_returns_fixed_guidance() {
        for (result, wanted, stays_open) in [
            (None,"REFUSED",false),
            (Some(json!({"status":"SENT","required_action":"TAKE_NEW_PICTURE"})),"SENT",false),
            (Some(json!({"status":"DENIED","required_action":"REPORT_AND_WAIT"})),"DENIED",false),
            (Some(json!({"status":"TIMED_OUT","reason":"CLOSED","required_action":"REPORT_AND_WAIT"})),"TIMED_OUT",false),
            (Some(json!({"status":"NOT_STARTED","reason":"TEXT_REFUSED","required_action":"TAKE_NEW_PICTURE"})),"NOT_STARTED",false),
            (Some(json!({"status":"NOT_STARTED","reason":"OTHER_WINDOW","required_action":"REPORT_AND_WAIT"})),"NOT_STARTED",false),
            (Some(json!({"status":"REFUSED","error":"Busy"})),"REFUSED",false),
            (Some(json!({"status":"OUTCOME_UNKNOWN","required_action":"REPORT_AND_WAIT"})),"OUTCOME_UNKNOWN",true),
            (Some(json!({"status":"PENDING","title":SECRET})),"OUTCOME_UNKNOWN",true),
        ] {
            let host = WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
                let Some(result) = result.clone() else { return Err(ExchangeError::BeforeSend) };
                assert!(admit());
                Ok(response(plan,result))
            }));
            retain(&host,Instant::now());
            let reply = host.request(request(A)).await;
            assert_eq!(reply["status"],wanted,"{reply}");
            assert_eq!(open(&host).is_some(),stays_open);
            assert!(!kept(&host));
            assert!(!reply.to_string().contains(SECRET));
            assert_eq!(reply["auto_retry"],false);
            let advice = reply["next"].as_str().unwrap();
            if wanted == "SENT" {
                for phrase in ["EXPECTED", "NO_VISIBLE_CHANGE", "INDETERMINATE", "Saving was not checked", "Never repeat the operation"] {
                    assert!(advice.contains(phrase), "{advice}");
                }
            } else {
                assert!(!advice.contains("NO_VISIBLE_CHANGE"), "{advice}");
            }
            if stays_open { assert!(advice.starts_with("It may have happened.")); }
            if reply["error"]=="Busy" { assert!(!advice.contains("window_action_status")); }
            assert!(matches!(host.request(request(A)).await["error"].as_str(),Some("ActionIdUsed"|"PictureNotLatest")));
        }
        let host = WindowActions::new(BrokerRead::with_window_exchange(|_,admit| {
            assert!(admit());
            Err(ExchangeError::Unconfirmed)
        }));
        retain(&host,Instant::now());
        assert_eq!(host.request(request(A)).await["status"],"OUTCOME_UNKNOWN");
        assert_eq!(host.status(status(A)).await["error"],"StatusUnavailable");
        assert_eq!(open(&host).as_deref(),Some(A));
        for wait in [json!(-0.01),json!(30.01),json!(SECRET)] {
            let mut query=status(A);query.insert("wait_seconds".into(),wait);
            assert_eq!(host.status(query).await["error"],"InvalidArguments");
        }
    }

    #[tokio::test]
    async fn window_action_cancel_and_concurrent_request_never_send_twice() {
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, resume) = mpsc::channel();
        let mut entered = Some(entered);
        let host = Arc::new(WindowActions::new(BrokerRead::with_window_exchange(move |plan,admit| {
            assert!(admit());
            let request: Value = serde_json::from_slice(&plan.frame()[4..]).unwrap();
            if request["action"] == "request_window_action" {
                entered.take().unwrap().send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(response(plan,json!({"status":"DENIED","required_action":"REPORT_AND_WAIT"})))
            } else {
                Ok(response(plan,json!({"status":"DENIED","required_action":"REPORT_AND_WAIT"})))
            }
        })));
        retain(&host,Instant::now());
        let worker = host.clone();
        let call = tokio::spawn(async move { worker.request(request(A)).await });
        tokio::time::timeout(Duration::from_secs(5),waiting).await.unwrap().unwrap();
        assert_eq!(host.request(request(B)).await["error"],"ActionStillOpen");
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert_eq!(open(&host).as_deref(),Some(A));
        release.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let result = host.status(status(A)).await;
                if result["error"] != "StatusUnavailable" { break result; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(result["status"],"DENIED");
        assert!(open(&host).is_none());
        assert_eq!(host.request(request(A)).await["error"],"ActionIdUsed");
    }

    #[tokio::test]
    async fn window_action_reserves_256_ids_with_no_eviction() {
        let host = WindowActions::new(BrokerRead::with_window_exchange(|plan,admit| {
            assert!(admit());
            Ok(response(plan,json!({"status":"REFUSED","error":"Busy"})))
        }));
        for n in 0..256 {
            retain(&host,Instant::now());
            assert_eq!(host.request(request(&format!("{n:032x}"))).await["error"],"Busy");
        }
        retain(&host,Instant::now());
        assert_eq!(host.request(request(A)).await["error"],"ActionLimit");
        assert_eq!(host.request(request(&format!("{:032x}",0))).await["error"],"ActionIdUsed");
        assert!(kept(&host));
    }
}
