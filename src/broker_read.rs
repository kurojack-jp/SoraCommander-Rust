//! Shared MCP admission for the local DEV Broker.
use crate::{
    dev_effect_preflight::{FileInput, LiveTextRequest, SendInput, refused},
    effect_preflight::{LiveCommandInput, OFFLINE_CALL_ID, SubmitInput, live_reply, request_id, stop_plan},
};
use serde_json::{Map, Value, json};
use sora_commander_rust::{
    broker_link::BrokerLink,
    broker_wire::{ExchangeError, Observation, PreparedCall, ReadCall,
        effect_plan::{EffectPlan, EffectRequest, valid_input_receipt}, fs_plan::FsPlan, window_action::WindowActionPlan,
        text_review::{LiveTextPlan, LiveTextPreparation, SourceAction, SourcePlan, TextReviewOutcome,
            source_error, valid_edit_request_status}},
    read_files::CommandRoots,
    windows_broker_pipe::{ExpectedBroker, WindowsPipeBackend},
};
use std::{
    collections::HashMap,
    fmt::Write,
    ptr::null_mut,
    sync::{Arc, Mutex, atomic::{AtomicU8, Ordering}},
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

const BEFORE_SEND: u8 = 0;
const SENDING: u8 = 1;
const CANCELLED: u8 = 2;
const ATTEMPT_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Query {
    RequestStatus,
    ReviewStatus,
    EditReviewStatus,
    EditRequestStatus,
    ReadProcessOutput { offset: u64 },
    AwaitProcessOutput { wait_seconds: f64 },
    AwaitCommandResult { wait_seconds: f64 },
}

#[cfg(test)]
type ReadExchange = Box<dyn FnMut(Query, &str, &dyn Fn() -> bool) -> Observation + Send>;
#[cfg(test)]
type EffectExchange = Box<dyn FnMut(&EffectPlan<'_>, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send>;
#[cfg(test)]
type TextExchange = Box<dyn FnMut(&LiveTextPlan, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send>;
#[cfg(test)]
type FileExchange = Box<dyn FnMut(&FsPlan<'_>, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send>;
#[cfg(test)]
type SourceExchange = Box<dyn FnMut(&SourcePlan, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send>;

#[cfg(test)]
type WindowExchange = Box<dyn FnMut(&WindowActionPlan, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send>;

enum Exchange {
    Pinned(BrokerLink<WindowsPipeBackend>),
    #[cfg(test)]
    Fake {
        read: ReadExchange, effect: Option<EffectExchange>, text: Option<TextExchange>, file: Option<FileExchange>,
        source: Option<SourceExchange>, window: Option<WindowExchange>,
    },
}

impl Exchange {
    fn observe(&mut self, query: Query, id: &str, tunnel: bool, admit: &dyn Fn() -> bool) -> Observation {
        let link = match self {
            Self::Pinned(link) => link,
            #[cfg(test)]
            Self::Fake { read, .. } => return read(query, id, admit),
        };
        let Some(call_id) = call_id() else { return Observation::Unavailable };
        let original = match query {
            Query::RequestStatus => ReadCall::RequestStatus(id),
            Query::ReviewStatus => ReadCall::ReviewStatus(id),
            Query::EditReviewStatus => ReadCall::EditReviewStatus(id),
            Query::EditRequestStatus => ReadCall::EditRequestStatus(id),
            Query::ReadProcessOutput { offset } => ReadCall::ReadProcessOutput { session_id: id, offset },
            Query::AwaitProcessOutput { wait_seconds } => ReadCall::AwaitProcessOutput { session_id: id, wait_seconds },
            Query::AwaitCommandResult { wait_seconds } => ReadCall::AwaitCommandResult { pending_id: id, wait_seconds },
        };
        let Ok(call) = PreparedCall::new(&call_id, original) else { return Observation::Unavailable };
        if tunnel { link.observe_tunnel_if(call, admit) } else { link.observe_if(call, admit) }
    }

    fn observe_text(&mut self, call: PreparedCall<'_>, _pending_id: &str, admit: &dyn Fn() -> bool) -> Observation {
        match self {
            Self::Pinned(link) => link.observe_if(call, admit),
            #[cfg(test)]
            Self::Fake { read, .. } => read(Query::EditReviewStatus, _pending_id, admit),
        }
    }

    fn submit(&mut self, plan: EffectPlan<'_>, admit: &dyn Fn() -> bool) -> Value {
        let response = match self {
            Self::Pinned(link) => link.submit_command_if(&plan, admit),
            #[cfg(test)]
            Self::Fake { effect: Some(effect), .. } => effect(&plan, admit),
            #[cfg(test)]
            Self::Fake { effect: None, .. } => Err(ExchangeError::BeforeSend),
        };
        match response {
            Ok(frame) => plan.finish_live_submission(Ok(&frame)),
            Err(error) => plan.finish_live_submission(Err(error)),
        }
    }

    fn submit_text(&mut self, plan: &LiveTextPlan, admit: &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> {
        match self {
            Self::Pinned(link) => link.submit_text_if(plan, admit),
            #[cfg(test)]
            Self::Fake { text: Some(text), .. } => text(plan, admit),
            #[cfg(test)]
            Self::Fake { text: None, .. } => Err(ExchangeError::BeforeSend),
        }
    }

    fn submit_file(&mut self, plan: FsPlan<'_>, admit: &dyn Fn() -> bool) -> Value {
        let response = match self {
            Self::Pinned(link) => link.submit_file_if(&plan, admit),
            #[cfg(test)]
            Self::Fake { file: Some(file), .. } => file(&plan, admit),
            #[cfg(test)]
            Self::Fake { file: None, .. } => Err(ExchangeError::BeforeSend),
        };
        match response {
            Ok(frame) => plan.finish_live_submission(Ok(&frame)),
            Err(error) => plan.finish_live_submission(Err(error)),
        }
    }

    fn window_action(&mut self, plan: &WindowActionPlan, admit: &dyn Fn() -> bool) -> Result<Value, ExchangeError> {
        let frame = match self {
            Self::Pinned(link) => link.window_action_if(plan, admit),
            #[cfg(test)]
            Self::Fake { window: Some(window), .. } => window(plan, admit),
            #[cfg(test)]
            Self::Fake { window: None, .. } => Err(ExchangeError::BeforeSend),
        }?;
        plan.finish(&frame)
    }

    fn source_review(&mut self, plan: &SourcePlan, admit: &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> {
        match self {
            Self::Pinned(link) => link.source_review_if(plan, admit),
            #[cfg(test)]
            Self::Fake { source: Some(source), .. } => source(plan, admit),
            #[cfg(test)]
            Self::Fake { source: None, .. } => Err(ExchangeError::BeforeSend),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    BeforeSend,
    Unconfirmed,
    RequestAlreadyAttempted,
    IntentAlreadyAttempted,
    AttemptCapacityExhausted,
}

impl Refusal {
    fn reply(&self, request_id: &str) -> Value {
        let (status, error) = match self {
            Self::BeforeSend => ("UNAVAILABLE", "ProtectedBrokerUnavailable"),
            Self::Unconfirmed => ("OUTCOME_UNKNOWN", "BrokerReplyUnconfirmed"),
            Self::RequestAlreadyAttempted => ("DENY", "RequestAlreadyAttempted"),
            Self::IntentAlreadyAttempted => ("DENY", "IntentAlreadyAttempted"),
            Self::AttemptCapacityExhausted => ("UNAVAILABLE", "AttemptCapacityExhausted"),
        };
        live_reply(status, error, Some(request_id))
    }

    fn unreserved_reply(&self) -> Value {
        let (status, error) = if *self == Self::Unconfirmed {
            ("OUTCOME_UNKNOWN", "BrokerReplyUnconfirmed")
        } else {
            ("UNAVAILABLE", "ProtectedBrokerUnavailable")
        };
        json!({"status":status,"error":error,"auto_retry":false})
    }
}

#[derive(Default)]
struct Admission {
    closed: bool,
    attempted: HashMap<String, Option<String>>,
}

struct Attempt {
    request_id: String,
    intent: Option<String>,
}

enum ExchangeKind {
    Observation,
    Effect,
    ReservedEffect(Attempt),
}

impl ExchangeKind {
    fn attempt(&self) -> Option<&Attempt> {
        match self {
            Self::ReservedEffect(attempt) => Some(attempt),
            _ => None,
        }
    }
}

impl Admission {
    fn check(&self, attempt: Option<&Attempt>) -> Result<(), Refusal> {
        if let Some(attempt) = attempt {
            if self.attempted.contains_key(&attempt.request_id) {
                return Err(Refusal::RequestAlreadyAttempted);
            }
            if let Some(intent) = &attempt.intent {
                if self.attempted.values().any(|other| other.as_ref() == Some(intent)) {
                    return Err(Refusal::IntentAlreadyAttempted);
                }
            }
            if self.attempted.len() >= ATTEMPT_CAPACITY {
                return Err(Refusal::AttemptCapacityExhausted);
            }
        }
        if self.closed { Err(Refusal::BeforeSend) } else { Ok(()) }
    }
}

#[derive(Clone)]
pub(crate) struct BrokerRead {
    exchange: Arc<AsyncMutex<Exchange>>,
    admission: Arc<Mutex<Admission>>,
    edit_observations: bool,
    tunnel_command: bool,
    effects: bool,
    wait_task: bool,
    stop: bool,
    files: bool,
    source_review: bool,
    interactive: bool,
    disposable_review_root: Option<Arc<str>>,
}

struct CancelOnDrop(Arc<AtomicU8>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self.0.compare_exchange(BEFORE_SEND, CANCELLED, Ordering::AcqRel, Ordering::Acquire);
    }
}

pub(crate) fn call_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: the system RNG mode uses a null provider and a writable 16-byte buffer.
    let status = unsafe {
        BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
    };
    if status != 0 {
        return None;
    }
    let mut id = String::with_capacity(32);
    for byte in bytes {
        write!(&mut id, "{byte:02x}").expect("string write");
    }
    Some(id)
}

fn live_call_id() -> Option<String> {
    call_id().filter(|id| id != OFFLINE_CALL_ID)
}

fn payload(observation: Observation) -> Value {
    match observation {
        Observation::Reply(value) => Value::Object(value),
        Observation::Unavailable => json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable"}),
        Observation::OutcomeUnknown => json!({
            "status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","auto_retry":false
        }),
    }
}

impl BrokerRead {
    pub(crate) fn pin(tunnel_command: bool) -> Result<Self, &'static str> {
        // Synchronous file effects can wait through review (225 s), grace (3 s),
        // and the server's separate reply write budget (30 s).
        let link = WindowsPipeBackend::pin(Duration::from_secs(if tunnel_command { 65 } else { 270 }))
            .map_err(|_| "DEV Broker read mode requires the verified local Owner session.")?;
        Ok(Self { tunnel_command, ..Self::new(Exchange::Pinned(link)) })
    }

    pub(crate) fn pin_unified(child: ExpectedBroker) -> Result<Self, &'static str> {
        let link = WindowsPipeBackend::pin_child(child, Duration::from_secs(65))
            .map_err(|_| "Unified route requires this launcher's verified local Broker.")?;
        Ok(Self { tunnel_command: true, ..Self::new(Exchange::Pinned(link)) })
    }

    fn new(exchange: Exchange) -> Self {
        Self { exchange: Arc::new(AsyncMutex::new(exchange)),
            admission: Arc::new(Mutex::new(Admission::default())), edit_observations: false, tunnel_command: false, effects: false,
            wait_task: false, stop: false, files: false, source_review: false, interactive: false,
            disposable_review_root: None }
    }

    #[cfg(test)]
    pub(crate) fn with_exchange(
        exchange: impl FnMut(Query, &str, &dyn Fn() -> bool) -> Observation + Send + 'static,
    ) -> Self {
        Self::new(Exchange::Fake { read: Box::new(exchange), effect: None, text: None, file: None, source: None, window: None })
    }

    #[cfg(test)]
    pub(crate) fn with_effect_exchange(
        read: impl FnMut(Query, &str, &dyn Fn() -> bool) -> Observation + Send + 'static,
        effect: impl FnMut(&EffectPlan<'_>, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send + 'static,
    ) -> Self {
        Self::new(Exchange::Fake { read: Box::new(read), effect: Some(Box::new(effect)), text: None, file: None, source: None, window: None })
            .with_effects(true)
    }

    #[cfg(test)]
    pub(crate) fn with_file_exchange(
        file: impl FnMut(&FsPlan<'_>, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send + 'static,
    ) -> Self {
        Self::new(Exchange::Fake {
            read: Box::new(|_, _, _| panic!("unexpected read")), effect: None, text: None, file: Some(Box::new(file)),
            source: None, window: None,
        }).with_effects(true)
    }

    #[cfg(test)]
    pub(crate) fn with_source_exchange(
        source: impl FnMut(&SourcePlan, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send + 'static,
    ) -> Self {
        Self::new(Exchange::Fake {
            read: Box::new(|_, _, _| panic!("unexpected read")), effect: None, text: None, file: None,
            source: Some(Box::new(source)), window: None,
        }).with_effects(true).with_source_review(true)
    }

    pub(crate) fn with_effects(mut self, enabled: bool) -> Self {
        self.effects = enabled;
        self
    }

    pub(crate) fn effects_enabled(&self) -> bool {
        self.effects
    }

    pub(crate) fn with_wait_task(mut self, enabled: bool) -> Self {
        self.wait_task = enabled;
        self
    }

    pub(crate) fn wait_task_enabled(&self) -> bool {
        self.effects && self.wait_task
    }

    pub(crate) fn with_stop(mut self, enabled: bool) -> Self {
        self.stop = enabled;
        self
    }

    pub(crate) fn stop_enabled(&self) -> bool {
        self.effects && self.stop
    }

    pub(crate) fn with_files(mut self, enabled: bool) -> Self {
        self.files = enabled;
        self
    }

    pub(crate) fn files_enabled(&self) -> bool {
        self.effects && self.files
    }

    pub(crate) fn with_source_review(mut self, enabled: bool) -> Self {
        self.source_review = enabled;
        self
    }

    pub(crate) fn source_review_enabled(&self) -> bool { self.effects_enabled() && self.source_review }

    pub(crate) fn with_interactive(mut self, enabled: bool) -> Self {
        self.interactive = enabled;
        self
    }

    pub(crate) fn interactive_enabled(&self) -> bool { self.effects_enabled() && self.interactive }

    pub(crate) fn with_edit_observations(mut self, enabled: bool) -> Self {
        self.edit_observations = enabled;
        self
    }

    pub(crate) fn edit_observations_enabled(&self) -> bool {
        self.edit_observations
    }

    pub(crate) fn with_disposable_review_root(mut self, root: Option<String>) -> Self {
        self.disposable_review_root = root.map(Arc::from);
        self
    }

    pub(crate) fn disposable_review_enabled(&self) -> bool {
        self.disposable_review_root.is_some() && self.effects && self.edit_observations
    }

    pub(crate) fn close(&self) {
        if let Ok(mut admission) = self.admission.lock() {
            admission.closed = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn with_window_exchange(
        window: impl FnMut(&WindowActionPlan, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send + 'static,
    ) -> Self {
        Self::new(Exchange::Fake { read: Box::new(|_, _, _| Observation::Unavailable),
            effect: None, text: None, file: None, source: None, window: Some(Box::new(window)) })
    }

    fn action_attempt(id: &str) -> Attempt {
        Attempt { request_id: format!("window-action:{id}"), intent: None }
    }

    pub(crate) fn action_limit(&self, id: &str) -> Option<&'static str> {
        let Ok(table) = self.admission.lock() else { return Some("BrokerUnavailable") };
        let attempt = Self::action_attempt(id);
        if table.attempted.contains_key(&attempt.request_id) { return Some("ActionIdUsed"); }
        if table.attempted.len() >= ATTEMPT_CAPACITY { return Some("ActionLimit"); }
        None
    }

    pub(crate) async fn window_action(&self, plan: WindowActionPlan, request_id: Option<&str>)
        -> Result<Value, ExchangeError>
    {
        let kind = request_id.map_or(ExchangeKind::Observation, |id|
            ExchangeKind::ReservedEffect(Self::action_attempt(id)));
        match self.perform(kind, move |exchange, admit| exchange.window_action(&plan, admit)).await {
            Ok(result) => result,
            Err(Refusal::Unconfirmed) => Err(ExchangeError::Unconfirmed),
            Err(_) => Err(ExchangeError::BeforeSend),
        }
    }

    pub(crate) async fn observe(&self, query: Query, original: String) -> Value {
        if (query == Query::EditReviewStatus && !self.edit_observations)
            || (query == Query::EditRequestStatus && !self.disposable_review_enabled())
        {
            return payload(Observation::Unavailable);
        }
        let interactive = self.interactive_enabled();
        let tunnel_command = self.tunnel_command;
        let result = self.perform(ExchangeKind::Observation, move |exchange, admit| {
            match exchange.observe(query, &original, tunnel_command, admit) {
                Observation::Reply(reply) if query == Query::EditRequestStatus
                    && !valid_edit_request_status(&reply, &original) => Observation::OutcomeUnknown,
                Observation::Reply(mut reply) if interactive
                    && matches!(query, Query::ReviewStatus | Query::AwaitCommandResult { .. })
                    && (reply.get("stage").and_then(Value::as_str) == Some("INPUT_GUI")
                        || reply.get("status").and_then(Value::as_str) == Some("SENT")) => {
                    if !valid_input_receipt(&reply, Some(&original)) {
                        return Observation::OutcomeUnknown;
                    }
                    reply.insert("retry_allowed".into(), json!(false));
                    Observation::Reply(reply)
                }
                other => other,
            }
        }).await;
        payload(match result {
            Ok(observation) => observation,
            Err(Refusal::Unconfirmed) => Observation::OutcomeUnknown,
            Err(_) => Observation::Unavailable,
        })
    }

    pub(crate) async fn submit(&self, input: SubmitInput, roots: Option<Arc<CommandRoots>>) -> Value {
        self.submit_command(LiveCommandInput::Submit(input), roots).await
    }

    pub(crate) async fn submit_command(&self, input: LiveCommandInput, roots: Option<Arc<CommandRoots>>) -> Value {
        let interactive = self.interactive_enabled();
        if interactive && input.interactive_submission_missing_id() {
            return live_reply("ERROR", "InvalidCommandRequest", None);
        }
        let id = match input.live_request_id() {
            Ok(id) => id,
            Err(error) => return error,
        };
        if !self.effects || (input.is_wait() && !self.wait_task_enabled()) {
            return live_reply("UNAVAILABLE", "ProtectedBrokerUnavailable", Some(&id));
        }
        let request_id = id.clone();
        let attempt = Attempt { request_id: id.clone(), intent: None };
        let result = self.perform(ExchangeKind::ReservedEffect(attempt), move |exchange, admit| {
            let Some(call_id) = live_call_id() else {
                return live_reply("UNAVAILABLE", "ProtectedBrokerUnavailable", Some(&request_id));
            };
            let plan = match input.live_plan(roots.as_deref(), &call_id, &request_id, interactive) {
                Ok(plan) => plan,
                Err(error) => return error,
            };
            exchange.submit(plan, admit)
        }).await;
        match result {
            Ok(reply) => reply,
            Err(reason) => reason.reply(&id),
        }
    }

    pub(crate) async fn send_input(&self, input: SendInput) -> Value {
        if !self.interactive_enabled() {
            return json!({"status":"DENY","error":"DevInteractiveOnly"});
        }
        let attempt = Attempt { request_id: format!("input:{}", input.input_id), intent: None };
        let result = self.perform(ExchangeKind::ReservedEffect(attempt), move |exchange, admit| {
            let Some(call_id) = live_call_id() else { return Refusal::BeforeSend.unreserved_reply() };
            let plan = EffectPlan::new(&call_id, EffectRequest::SendInput {
                session_id: &input.session_id, input_text: &input.input_text, input_id: &input.input_id,
            });
            match plan {
                Ok(plan) => exchange.submit(plan, admit),
                Err(_) => json!({"status":"DENIED","error":"DevInputDenied","auto_retry":false}),
            }
        }).await;
        result.unwrap_or_else(|error| error.unreserved_reply())
    }

    pub(crate) async fn submit_stop(&self, session_id: String, wait: Option<f64>) -> Value {
        // A malformed target is never sent or echoed in an error.
        if !crate::is_lower_hex(&session_id, 48) {
            return json!({"status":"ERROR","error":"InvalidStopRequest","auto_retry":false});
        }
        let target = session_id.clone();
        let result = if self.stop_enabled() {
            self.perform(ExchangeKind::Effect, move |exchange, admit| {
                let Some(call_id) = live_call_id() else { return Refusal::BeforeSend.unreserved_reply() };
                let plan = match stop_plan(&call_id, &session_id, wait) {
                    Ok(plan) => plan,
                    Err(error) => return json!({"status":"ERROR","error":error,"auto_retry":false}),
                };
                exchange.submit(plan, admit)
            }).await
        } else {
            Err(Refusal::BeforeSend)
        };
        let mut reply = result.unwrap_or_else(|reason| reason.unreserved_reply());
        reply["session_id"] = json!(target);
        reply
    }

    pub(crate) async fn submit_file(&self, input: FileInput, roots: Option<Arc<CommandRoots>>) -> Value {
        if !self.files_enabled() {
            return Refusal::BeforeSend.unreserved_reply();
        }
        let Some(roots) = roots else { return refused("FullScopeRequired") };
        let Some(call_id) = live_call_id() else { return Refusal::BeforeSend.unreserved_reply() };
        let correlation = call_id.clone();
        let result = self.perform(ExchangeKind::Effect, move |exchange, admit| {
            let plan = match FsPlan::prepare(&roots, &call_id, input.request()) {
                Ok(plan) => plan,
                Err(error) => return refused(error),
            };
            exchange.submit_file(plan, admit)
        }).await;
        result.unwrap_or_else(|reason| {
            let mut reply = reason.unreserved_reply();
            if reason == Refusal::Unconfirmed {
                reply["call_id"] = json!(correlation);
            }
            reply
        })
    }

    pub(crate) async fn source_review(&self, action: SourceAction, args: Map<String, Value>) -> Value {
        let unavailable = || source_error("UNAVAILABLE", "ProtectedBrokerUnavailable", args.get("request_id").and_then(Value::as_str));
        if !self.source_review_enabled() {
            return unavailable();
        }
        let Some(call_id) = live_call_id() else { return unavailable(); };
        let plan = match SourcePlan::new(action, call_id, args) {
            Ok(plan) => Arc::new(plan),
            Err(refusal) => return refusal,
        };
        let kind = if action.is_effect() { ExchangeKind::Effect } else { ExchangeKind::Observation };
        let request = Arc::clone(&plan);
        let response = self.perform(kind, move |exchange, admit| exchange.source_review(&request, admit)).await;
        let response = response.unwrap_or_else(|error| Err(if error == Refusal::Unconfirmed {
            ExchangeError::Unconfirmed
        } else {
            ExchangeError::BeforeSend
        }));
        match response {
            Ok(frame) => plan.finish(Ok(&frame)),
            Err(error) => plan.finish(Err(error)),
        }
    }

    pub(crate) async fn submit_text(&self, input: LiveTextRequest, roots: Option<Arc<CommandRoots>>) -> Value {
        if input.request_id.as_deref().is_some_and(|id| !crate::is_lower_hex(id, 32)) {
            return live_reply("ERROR", "InvalidRequestId", None);
        }
        let Some(id) = request_id(input.request_id.as_deref()).map(std::borrow::Cow::into_owned) else {
            return live_reply("UNAVAILABLE", "RequestIdUnavailable", None);
        };
        if input.wait_seconds.is_some_and(|seconds| !(0.0..=90.0).contains(&seconds)) {
            return live_reply("ERROR", "InvalidWaitSeconds", Some(&id));
        }
        let Some(root) = self.disposable_review_root.clone().filter(|_| self.disposable_review_enabled()) else {
            return Refusal::BeforeSend.reply(&id);
        };
        let Some(roots) = roots else {
            return live_reply("DENY", "FullScopeRequired", Some(&id));
        };
        let Some(call) = live_call_id().filter(|call| call != &id) else {
            return Refusal::BeforeSend.reply(&id);
        };
        let wait = input.wait_seconds.map(Duration::from_secs_f64);
        let expected = input.expected_sha256.clone();
        let prepare_id = id.clone();
        let prepare_call = call.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            LiveTextPlan::prepare(&roots, &root, &prepare_call, &prepare_id,
                &input.path, &input.content, input.expected_sha256.as_deref())
        }).await;
        let plan = match prepared {
            Ok(Ok(LiveTextPreparation::Review(plan))) => plan,
            Ok(Ok(LiveTextPreparation::Unchanged)) =>
                return json!({"status":"UNCHANGED","old_sha256":expected,"request_id":id,"auto_retry":false}),
            Ok(Err(error)) => {
                let status = if error == "FullScopeRequired" { "DENY" } else { "ERROR" };
                return live_reply(status, error, Some(&id));
            }
            Err(_) => return Refusal::BeforeSend.reply(&id),
        };
        let attempt = Attempt { request_id: id.clone(), intent: Some(plan.intent().to_owned()) };
        let initial = self.perform(ExchangeKind::ReservedEffect(attempt), move |exchange, admit| {
            match exchange.submit_text(&plan, admit) {
                Ok(frame) => plan.finish(Ok(&frame)),
                Err(error) => plan.finish(Err(error)),
            }
        }).await;
        match (initial, wait) {
            (Ok(TextReviewOutcome::Pending(review)), Some(wait)) => review.wait(wait, |review| async {
                self.perform(ExchangeKind::Observation, move |exchange, admit| {
                    let call_id = call_id()?;
                    let pending_id = review.pending_id().to_owned();
                    review.observe_once(&call_id, |call| exchange.observe_text(call, &pending_id, admit)).ok()
                }).await.ok().flatten()
            }).await,
            (Ok(outcome), _) => outcome.into_value(),
            (Err(reason), _) => {
                let mut reply = reason.reply(&id);
                if reason == Refusal::Unconfirmed { reply["call_id"] = json!(call); }
                reply
            }
        }
    }

    async fn perform<T: Send + 'static>(
        &self, kind: ExchangeKind,
        run: impl FnOnce(&mut Exchange, &dyn Fn() -> bool) -> T + Send + 'static,
    ) -> Result<T, Refusal> {
        self.admission.lock().map_err(|_| Refusal::BeforeSend)?.check(kind.attempt())?;
        let Ok(mut exchange) = self.exchange.clone().try_lock_owned() else {
            self.admission.lock().map_err(|_| Refusal::BeforeSend)?.check(kind.attempt())?;
            return Err(Refusal::BeforeSend);
        };
        let admission = self.admission.clone();
        let state = Arc::new(AtomicU8::new(BEFORE_SEND));
        let _cancel = CancelOnDrop(state.clone());
        let send_state = state.clone();
        let is_effect = !matches!(kind, ExchangeKind::Observation);
        let task = tokio::task::spawn_blocking(move || {
            let attempt = kind.attempt();
            if send_state.load(Ordering::Acquire) != BEFORE_SEND {
                return Err(Refusal::BeforeSend);
            }
            admission.lock().map_err(|_| Refusal::BeforeSend)?.check(attempt)?;
            let admit = || {
                let Ok(mut admission) = admission.lock() else { return false };
                if admission.check(attempt).is_err() || send_state.compare_exchange(
                    BEFORE_SEND, SENDING, Ordering::AcqRel, Ordering::Acquire,
                ).is_err() {
                    return false;
                }
                // Keep the reservation for this Host's lifetime, including
                // when the first write or the reply fails.
                if let Some(attempt) = attempt {
                    admission.attempted.insert(attempt.request_id.clone(), attempt.intent.clone());
                }
                true
            };
            Ok(run(&mut exchange, &admit))
        });
        task.await.unwrap_or_else(|_| {
            Err(if is_effect && state.load(Ordering::Acquire) != SENDING {
                Refusal::BeforeSend
            } else {
                Refusal::Unconfirmed
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev_effect_preflight::{ContentInput, MoveInput, PatchInput, PathInput};
    use crate::effect_preflight::{OFFLINE_CALL_ID, TaskInput};
    use sora_commander_rust::task_presets::TaskPreset;
    use std::sync::mpsc;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::oneshot;

    const ID: &str = "11111111111111111111111111111111";
    const CWD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "\\target");
    const PROGRAM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "\\target\\fixture.exe");
    const OTHER_ID: &str = "22222222222222222222222222222222";
    const CREATE_ROOT: &str = env!("CARGO_MANIFEST_DIR");
    const TEXT_PENDING_ID: &str = "33333333333333333333333333333333";
    const STOP_TARGET: &str = "555555555555555555555555555555555555555555555555";

    #[tokio::test]
    async fn source_review_effect_reply_loss_is_never_resent_and_status_is_a_read() {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::clone(&frames);
        let broker = BrokerRead::with_source_exchange(move |plan, admit| {
            assert!(admit());
            assert!(!admit());
            let message = decode_request(plan.frame());
            let action = message["action"].as_str().unwrap();
            assert_eq!(plan.is_effect(), action != "source_review_status");
            let reply = reply_frame(&message, json!({"status":"UNKNOWN","auto_retry":false}));
            sent.lock().unwrap().push(message);
            if plan.is_effect() { Err(ExchangeError::Unconfirmed) } else { Ok(reply) }
        });
        let lookup = json!({"request_id":ID}).as_object().unwrap().clone();
        let create = json!({"request_id":ID,"path":r"D:\Synthetic\source.rs",
            "content":"synthetic","expected_new_sha256":"b".repeat(64)}).as_object().unwrap().clone();
        let mut invalid = create.clone();
        invalid.insert("expected_new_sha256".into(), json!("B".repeat(64)));
        assert_eq!(broker.source_review(SourceAction::Create, invalid).await["error"], "InvalidBrokerArguments");
        assert_eq!(frames.lock().unwrap().len(), 0);
        for (action, args) in [(SourceAction::Create, create), (SourceAction::Cancel, lookup.clone())] {
            let reply = broker.source_review(action, args).await;
            assert_eq!(reply, source_error("OUTCOME_UNKNOWN", "BrokerReplyUnconfirmed", Some(ID)));
        }
        assert_eq!(frames.lock().unwrap().len(), 2);
        let status = broker.source_review(SourceAction::Status, lookup).await;
        assert_eq!(status, json!({"status":"UNKNOWN","request_id":ID,"auto_retry":false}));
        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 3);
        let ids: std::collections::HashSet<_> = frames.iter().map(|frame| frame["call_id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 3);
    }

    fn fake_text(
        read: impl FnMut(Query, &str, &dyn Fn() -> bool) -> Observation + Send + 'static,
        text: impl FnMut(&LiveTextPlan, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send + 'static,
    ) -> BrokerRead {
        BrokerRead::new(Exchange::Fake {
            read: Box::new(read), text: Some(Box::new(text)), file: None, source: None, window: None,
            effect: Some(Box::new(|plan, admit| {
                assert!(admit());
                Ok(reply_frame(&frame_request(plan), json!({"status":"DENIED"})))
            })),
        }).with_effects(true).with_edit_observations(true).with_disposable_review_root(Some(CREATE_ROOT.to_owned()))
    }

    fn text_input(id: Option<&str>, label: &str) -> LiveTextRequest {
        // Only the existence check reaches the local filesystem. The fake
        // exchange receives the frame, and no destination file is created.
        LiveTextRequest {
            path: format!(r"{CREATE_ROOT}\owner-edit-pilot-{label}.txt"),
            content: "synthetic\n".to_owned(), request_id: id.map(str::to_owned),
            expected_sha256: None, wait_seconds: None,
        }
    }

    fn text_roots() -> Option<Arc<CommandRoots>> {
        Some(Arc::new(CommandRoots::from_paths(&[CREATE_ROOT.into()], &[]).unwrap()))
    }

    fn text_request(plan: &LiveTextPlan) -> Value {
        serde_json::from_slice(&plan.frame()[4..]).unwrap()
    }

    fn text_reply(request: &Value, result: Value) -> Vec<u8> {
        framed(&json!({"v":1,"action":request["action"],"call_id":request["call_id"],"result":result}))
    }

    fn observation(reply: Value) -> Observation {
        Observation::Reply(reply.as_object().unwrap().clone())
    }

    #[tokio::test]
    async fn live_text_keeps_or_generates_ids_and_refuses_repeated_requests_and_intents() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let broker = fake_text(|_, _, _| panic!("unexpected observation"), move |plan, admit| {
            assert!(admit());
            let request = text_request(plan);
            assert_eq!(request["action"], "request_text_create");
            let call = request["call_id"].as_str().unwrap();
            assert!(crate::is_lower_hex(call, 32));
            assert_ne!(call, OFFLINE_CALL_ID);
            log.lock().unwrap().push(request.clone());
            Ok(text_reply(&request, json!({"status":"BUSY"})))
        });
        let label = call_id().unwrap();
        let first = broker.submit_text(text_input(Some(ID), &label), text_roots()).await;
        assert_eq!(first, json!({"status":"BUSY","request_id":ID,"auto_retry":false}));
        assert_eq!(broker.submit_text(text_input(Some(ID), &label), text_roots()).await,
            json!({"status":"DENY","error":"RequestAlreadyAttempted","request_id":ID,"auto_retry":false}));
        assert_eq!(broker.submit_text(text_input(Some(OTHER_ID), &label.to_ascii_uppercase()), text_roots()).await,
            json!({"status":"DENY","error":"IntentAlreadyAttempted","request_id":OTHER_ID,"auto_retry":false}));
        let generated = broker.submit_text(text_input(None, &format!("{label}-other")), text_roots()).await;
        let generated_id = generated["request_id"].as_str().unwrap();
        assert!(crate::is_lower_hex(generated_id, 32));
        assert_eq!(generated["status"], "BUSY");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["arguments"]["request_id"], ID);
        assert_eq!(calls[1]["arguments"]["request_id"], generated_id);
        assert_ne!(calls[0]["call_id"], calls[1]["call_id"]);
        assert_ne!(calls[1]["call_id"], generated_id);
    }

    #[tokio::test]
    async fn live_text_spends_only_after_admission_and_keeps_uncertain_attempts() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let broker = fake_text(|_, _, _| panic!("unexpected observation"), move |plan, admit| {
            let request = text_request(plan);
            let mut calls = log.lock().unwrap();
            calls.push(request.clone());
            if calls.len() == 1 { return Err(ExchangeError::BeforeSend); }
            assert!(admit());
            match calls.len() {
                2 => Err(ExchangeError::Unconfirmed),
                3 => Ok(b"invalid frame".to_vec()),
                _ => Ok(text_reply(&request, json!({"status":"REVIEW","request_id":"4".repeat(32),
                    "pending_id":TEXT_PENDING_ID,"new_sha256":"5".repeat(64)}))),
            }
        });
        let label = call_id().unwrap();
        assert_eq!(broker.submit_text(text_input(Some(ID), &label), text_roots()).await,
            json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","request_id":ID,"auto_retry":false}));
        assert!(broker.admission.lock().unwrap().attempted.is_empty());
        let reply = broker.submit_text(text_input(Some(ID), &label), text_roots()).await;
        let call = calls.lock().unwrap()[1]["call_id"].clone();
        assert_eq!(reply, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
            "request_id":ID,"call_id":call,"auto_retry":false}));
        assert_eq!(broker.submit_text(text_input(Some(ID), &label), text_roots()).await["error"], "RequestAlreadyAttempted");
        assert_eq!(broker.submit_text(text_input(Some(OTHER_ID), &label), text_roots()).await["error"], "IntentAlreadyAttempted");
        for index in 3..=4 {
            let id = format!("{index:032x}");
            let tag = format!("{label}-{index}");
            let reply = broker.submit_text(text_input(Some(&id), &tag), text_roots()).await;
            let call = calls.lock().unwrap()[index - 1]["call_id"].clone();
            assert_eq!(reply, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
                "request_id":id,"call_id":call,"auto_retry":false}));
            assert_eq!(broker.submit_text(text_input(Some(&id), &tag), text_roots()).await["error"], "RequestAlreadyAttempted");
        }
        assert_eq!(calls.lock().unwrap().len(), 4);
        assert_eq!(broker.admission.lock().unwrap().attempted.len(), 3);
    }

    #[tokio::test]
    async fn live_text_and_commands_share_ids_and_all_256_slots() {
        let writes = Arc::new(AtomicUsize::new(0));
        let seen = writes.clone();
        let broker = fake_text(|_, _, _| panic!("unexpected observation"), move |plan, admit| {
            assert!(admit());
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(text_reply(&text_request(plan), json!({"status":"BUSY"})))
        });
        let label = call_id().unwrap();
        assert_eq!(broker.submit_text(text_input(Some(ID), &label), text_roots()).await["status"], "BUSY");
        assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await["error"], "RequestAlreadyAttempted");
        assert_eq!(broker.submit(submit_input(Some(OTHER_ID)), roots()).await["status"], "DENIED");
        assert_eq!(broker.submit_text(text_input(Some(OTHER_ID), &format!("{label}-cmd")), text_roots()).await["error"],
            "RequestAlreadyAttempted");
        for index in 0..ATTEMPT_CAPACITY - 2 {
            let id = format!("{index:032x}");
            assert_eq!(broker.submit(submit_input(Some(&id)), roots()).await["status"], "DENIED");
        }
        let extra = format!("{ATTEMPT_CAPACITY:032x}");
        assert_eq!(broker.submit(submit_input(Some(&extra)), roots()).await["error"], "AttemptCapacityExhausted");
        assert_eq!(broker.submit_text(text_input(Some(&extra), &format!("{label}-cap")), text_roots()).await["error"],
            "AttemptCapacityExhausted");
        assert_eq!(broker.admission.lock().unwrap().attempted.len(), ATTEMPT_CAPACITY);
        assert_eq!(writes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn live_text_unchanged_invalid_and_out_of_scope_requests_spend_nothing() {
        use std::io::Write as _;
        let broker = fake_text(|_, _, _| panic!("unexpected observation"), |_, _| panic!("unexpected send"))
            .with_disposable_review_root(Some(CWD.to_owned()));
        let label = call_id().unwrap();
        let file = format!(r"{CWD}\owner-edit-pilot-{label}.txt");
        let content = "unchanged synthetic\n";
        std::fs::File::create_new(&file).unwrap().write_all(content.as_bytes()).unwrap();
        let sha = "c373f48f44b450e3b5fc8de85ee008127dd9b5514cfe1f3e715f1adda1097103";
        let unchanged = broker.submit_text(LiveTextRequest {
            path: file, content: content.to_owned(), expected_sha256: Some(sha.to_owned()),
            request_id: Some(ID.to_owned()), wait_seconds: None,
        }, roots()).await;
        assert_eq!(unchanged, json!({"status":"UNCHANGED","old_sha256":sha,"request_id":ID,"auto_retry":false}));
        assert_eq!(broker.submit_text(text_input(Some(ID), &label), roots()).await,
            json!({"status":"ERROR","error":"InvalidDisposableCreateTarget","request_id":ID,"auto_retry":false}));
        let mut invalid = text_input(Some(ID), &label);
        invalid.wait_seconds = Some(91.0);
        assert_eq!(broker.submit_text(invalid, roots()).await["error"], "InvalidWaitSeconds");
        assert!(broker.admission.lock().unwrap().attempted.is_empty());
    }

    #[tokio::test]
    async fn live_text_wait_observes_only_verified_reviews_and_keeps_deadline_and_error_shapes() {
        let reads = Arc::new(AtomicUsize::new(0));
        let observations = reads.clone();
        let sends = Arc::new(AtomicUsize::new(0));
        let submissions = sends.clone();
        let digest = "18c4f85a180cf29ddc1f8e3a3143ff54d643d1c306dbe610f4f70482632071d4";
        let broker = fake_text(move |query, id, admit| {
            assert!(admit());
            assert_eq!((query, id), (Query::EditReviewStatus, TEXT_PENDING_ID));
            if observations.fetch_add(1, Ordering::Relaxed) == 0 {
                observation(json!({"status":"PENDING","request_id":ID}))
            } else {
                Observation::Unavailable
            }
        }, move |plan, admit| {
            assert!(admit());
            let request = text_request(plan);
            let id = &request["arguments"]["request_id"];
            let reply = match submissions.fetch_add(1, Ordering::Relaxed) {
                0 | 1 => json!({"status":"REVIEW","request_id":id,"pending_id":TEXT_PENDING_ID,
                    "new_sha256":digest}),
                2 => json!({"status":"DUPLICATE","request_id":id,"pending_id":TEXT_PENDING_ID,
                    "original_status":"DENIED","auto_retry":false}),
                _ => json!({"status":"BUSY"}),
            };
            Ok(text_reply(&request, reply))
        });
        let label = call_id().unwrap();
        for (index, id) in [ID, OTHER_ID, "5", "6"].into_iter().enumerate() {
            let id = if id.len() == 1 { id.repeat(32) } else { id.to_owned() };
            let mut input = text_input(Some(&id), &format!("{label}-{index}"));
            input.wait_seconds = Some(0.0);
            let result = broker.submit_text(input, text_roots()).await;
            let expected = match index {
                0 => json!({"status":"PENDING","pending_id":TEXT_PENDING_ID,"request_id":id,"auto_retry":false}),
                1 => json!({"status":"ERROR","error":"EditStatusUnavailable","pending_id":TEXT_PENDING_ID,
                    "request_id":id,"auto_retry":false}),
                2 => json!({"status":"DUPLICATE","request_id":id,"pending_id":TEXT_PENDING_ID,
                    "original_status":"DENIED","auto_retry":false}),
                _ => json!({"status":"BUSY","request_id":id,"auto_retry":false}),
            };
            assert_eq!(result, expected);
        }
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert_eq!(sends.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn edit_request_status_uses_one_read_and_requires_both_correlated_ids() {
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let stored = json!({"status":"PENDING","request_id":ID,"pending_id":TEXT_PENDING_ID,"operation":"create",
            "target":r"D:\Synthetic\owner-edit-pilot-test.txt","old_sha256":null,"new_sha256":"a".repeat(64)});
        let reply = stored.clone();
        let broker = fake_text(move |query, id, admit| {
            assert!(admit());
            assert_eq!((query, id), (Query::EditRequestStatus, ID));
            observation(match seen.fetch_add(1, Ordering::Relaxed) {
                0 => reply.clone(),
                1 => json!({"status":"UNKNOWN"}),
                2 => json!({"status":"DENIED","request_id":OTHER_ID,"pending_id":TEXT_PENDING_ID}),
                _ => json!({"status":"DENIED","request_id":ID}),
            })
        }, |_, _| panic!("lookup must not submit"));
        assert_eq!(broker.observe(Query::EditRequestStatus, ID.into()).await, stored);
        assert_eq!(broker.observe(Query::EditRequestStatus, ID.into()).await, json!({"status":"UNKNOWN"}));
        for _ in 0..2 {
            assert_eq!(broker.observe(Query::EditRequestStatus, ID.into()).await["status"], "OUTCOME_UNKNOWN");
        }
        assert_eq!(reads.load(Ordering::Relaxed), 4);
        assert!(broker.admission.lock().unwrap().attempted.is_empty());
    }

    fn roots() -> Option<Arc<CommandRoots>> {
        Some(Arc::new(CommandRoots::from_paths(&[CWD.into()], &[]).unwrap()))
    }

    #[tokio::test]
    async fn tunnel_lost_submission_can_be_observed_without_resend_in_both_hosts() {
        use crate::effect_preflight::TunnelSubmitInput;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let trace = sent.clone();
        let lookup = |query, original: &str, admit: &dyn Fn() -> bool| {
            assert_eq!(query, Query::RequestStatus);
            assert_eq!(original, ID);
            assert!(admit());
            Observation::Reply(json!({"status":"PENDING","request_id":original}).as_object().unwrap().clone())
        };
        let broker = BrokerRead { tunnel_command: true, ..BrokerRead::with_effect_exchange(lookup, move |plan, admit| {
            assert!(admit());
            let frame = frame_request(plan);
            assert_eq!(frame["arguments"]["background"], true);
            assert!(frame["arguments"].get("interactive").is_none());
            trace.lock().unwrap().push(frame);
            Err(ExchangeError::Unconfirmed)
        }) };
        let input = || serde_json::from_value::<TunnelSubmitInput>(json!({
            "executable":PROGRAM, "argv":[], "cwd":CWD, "request_id":ID
        })).unwrap().into();
        let reply = broker.submit(input(), roots()).await;
        assert_eq!(reply["error"], "BrokerReplyUnconfirmed");
        assert_eq!(reply["request_id"], ID);
        assert_eq!(broker.submit(input(), roots()).await["error"], "RequestAlreadyAttempted");
        let fresh = BrokerRead { tunnel_command: true, ..BrokerRead::with_exchange(lookup) };
        for host in [broker, fresh] {
            assert_eq!(host.observe(Query::RequestStatus, ID.into()).await["status"], "PENDING");
        }
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    fn submit_input(id: Option<&str>) -> SubmitInput {
        serde_json::from_value(json!({
            "executable":PROGRAM,"argv":["synthetic"],"cwd":CWD,"request_id":id
        })).unwrap()
    }

    fn frame_request(plan: &EffectPlan<'_>) -> Value {
        decode_request(plan.frame())
    }

    fn decode_request(frame: &[u8]) -> Value {
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(frame.len(), 4 + len);
        serde_json::from_slice(&frame[4..]).unwrap()
    }

    fn framed(value: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(value).unwrap();
        [(body.len() as u32).to_le_bytes().as_slice(), &body].concat()
    }

    fn reply_frame(request: &Value, mut result: Value) -> Vec<u8> {
        result["request_id"] = request["arguments"]["request_id"].clone();
        framed(&json!({"v":1,"action":request["action"],"call_id":request["call_id"],"result":result}))
    }

    fn fake_effect(
        effect: impl FnMut(&EffectPlan<'_>, &dyn Fn() -> bool) -> Result<Vec<u8>, ExchangeError> + Send + 'static,
    ) -> BrokerRead {
        BrokerRead::with_effect_exchange(|_, _, _| panic!("unexpected read exchange"), effect)
    }

    #[tokio::test]
    async fn live_stop_only_sends_valid_requests_once_with_fresh_ids_and_a_full_attempt_table() {
        let mut captures = Vec::<Value>::new();
        let writes = Arc::new(AtomicUsize::new(0));
        let counted = writes.clone();
        let broker = fake_effect(move |plan, admit| {
            let request = frame_request(plan);
            assert!(admit());
            counted.fetch_add(1, Ordering::Relaxed);
            assert!(crate::is_lower_hex(request["call_id"].as_str().unwrap(), 32));
            assert_ne!(request["call_id"], OFFLINE_CALL_ID);
            assert!(captures.iter().all(|previous| previous["call_id"] != request["call_id"]));
            let occurrence = captures.len();
            let result = match occurrence {
                0 => {
                    assert_eq!(request["action"], "stop_process");
                    assert_eq!(request["arguments"], json!({"session_id":STOP_TARGET}));
                    Err(ExchangeError::Unconfirmed)
                }
                1 => {
                    assert_eq!(request["action"], "stop_process_wait");
                    assert_eq!(request["arguments"], json!({"session_id":STOP_TARGET,"wait_seconds":0.25}));
                    Ok(framed(&json!({"v":1,"action":request["action"],"call_id":request["call_id"],
                        "result":{"status":"ERROR","error":"UnknownSession"}})))
                }
                _ => panic!("unexpected extra frame"),
            };
            captures.push(request);
            result
        }).with_stop(true);
        {
            let mut admission = broker.admission.lock().unwrap();
            for i in 0..ATTEMPT_CAPACITY {
                admission.attempted.insert(format!("{i:032x}"), None);
            }
        }
        for (target, wait) in [("non-id", None), (STOP_TARGET, Some(-0.1)), (STOP_TARGET, Some(90.1)),
            (STOP_TARGET, Some(f64::NAN))]
        {
            let reply = broker.submit_stop(target.into(), wait).await;
            assert_eq!(reply["status"], "ERROR");
            assert_eq!(reply["error"], "InvalidStopRequest");
            assert_eq!(reply["auto_retry"], false);
            assert_eq!(reply.get("session_id").and_then(Value::as_str),
                (target == STOP_TARGET).then_some(STOP_TARGET));
            assert!(reply.get("request_id").is_none());
            assert_eq!(writes.load(Ordering::Relaxed), 0);
        }
        assert_eq!(broker.submit_stop(STOP_TARGET.into(), None).await, json!({
            "status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","session_id":STOP_TARGET,"auto_retry":false,
        }));
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        assert_eq!(broker.submit_stop(STOP_TARGET.into(), Some(0.25)).await, json!({
            "status":"ERROR","error":"UnknownSession","session_id":STOP_TARGET,"auto_retry":false,
        }));
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        assert_eq!(broker.admission.lock().unwrap().attempted.len(), ATTEMPT_CAPACITY);
    }

    fn directory_input(name: &str) -> FileInput {
        FileInput::CreateDirectory(PathInput { path: format!(r"{CWD}\{name}") })
    }

    #[tokio::test]
    async fn live_files_send_each_basic_frame_once_with_no_attempt_reservation() {
        let root = std::path::Path::new(CWD).join(format!("b11b-live-files-{}", call_id().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let root_path = root.to_str().unwrap();
        let roots = Some(Arc::new(CommandRoots::from_paths(&[root_path.into()], &[]).unwrap()));
        let source = root.join("source.txt");
        std::fs::write(&source, "synthetic").unwrap();
        let source = source.to_str().unwrap().to_owned();
        let directory = format!(r"{root_path}\directory");
        let file = format!(r"{root_path}\file.txt");
        let destination = format!(r"{root_path}\moved.txt");
        let expected = [
            ("create_directory", json!({"path":directory}), "CREATED_LOCAL_DEV"),
            ("create_file", json!({"path":file,"content":"π\n"}), "CREATED_LOCAL_DEV"),
            ("move_file", json!({"source":source,"destination":destination}), "MOVED_LOCAL_DEV"),
        ];
        let writes = Arc::new(AtomicUsize::new(0));
        let counted = writes.clone();
        let mut ids = Vec::<String>::new();
        let broker = BrokerRead::with_file_exchange(move |plan, admit| {
            assert!(admit());
            let (action, arguments, status) = &expected[counted.fetch_add(1, Ordering::Relaxed)];
            let request = decode_request(plan.frame());
            let id = request["call_id"].as_str().unwrap();
            assert!(crate::is_lower_hex(id, 32));
            assert_ne!(id, OFFLINE_CALL_ID);
            assert!(!ids.iter().any(|previous| previous == id));
            ids.push(id.to_owned());
            assert_eq!(request, json!({"v":1,"action":action,"call_id":id,"arguments":arguments}));
            Ok(framed(&json!({"v":1,"action":action,"call_id":id,
                "result":{"status":status,"outcome":"VERIFIED_LOCAL_DEV"}})))
        }).with_files(true);
        {
            let mut admission = broker.admission.lock().unwrap();
            for i in 0..ATTEMPT_CAPACITY {
                admission.attempted.insert(format!("{i:032x}"), None);
            }
        }
        for (input, status) in [
            (FileInput::CreateDirectory(PathInput { path: directory.clone() }), "CREATED_LOCAL_DEV"),
            (FileInput::CreateFile(ContentInput { path: file.clone(), content: "π\n".into() }), "CREATED_LOCAL_DEV"),
            (FileInput::MoveFile(MoveInput { source: source.clone(), destination: destination.clone() }), "MOVED_LOCAL_DEV"),
        ] {
            assert_eq!(broker.submit_file(input, roots.clone()).await,
                json!({"status":status,"outcome":"VERIFIED_LOCAL_DEV","auto_retry":false}));
        }
        assert_eq!(writes.load(Ordering::Relaxed), 3);
        assert_eq!(broker.admission.lock().unwrap().attempted.len(), ATTEMPT_CAPACITY);
        for path in [&directory, &file, &destination] {
            assert!(!std::path::Path::new(path).exists());
        }
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "synthetic");
    }

    #[tokio::test]
    async fn live_file_validation_refuses_outside_root_oversize_and_production_target_patch_before_exchange() {
        use sha2::{Digest, Sha256};

        let root = std::path::Path::new(CWD).join(format!("b11b-file-scope-{}", call_id().unwrap()));
        std::fs::create_dir(&root).unwrap();
        let roots = Some(Arc::new(CommandRoots::from_paths(&[root.to_str().unwrap().into()], &[]).unwrap()));
        let broker = BrokerRead::with_file_exchange(|_, _| panic!("invalid input reached exchange")).with_files(true);
        let unique = call_id().unwrap();
        let outside = directory_input(&format!("b11b-outside-{unique}"));
        let reply = broker.submit_file(outside, roots.clone()).await;
        assert_eq!(reply, json!({"status":"DENY","error":"FullScopeRequired",
            "write_outcome":"NOT_STARTED","auto_retry":false}));
        let patch_file = root.join("patch.rs");
        let path = patch_file.to_str().unwrap().to_owned();
        let oversize = FileInput::CreateFile(ContentInput { path: path.clone(), content: "π".repeat(32_769) });
        let reply = broker.submit_file(oversize, roots.clone()).await;
        assert_eq!(reply, json!({"status":"ERROR","error":"InvalidCreateSize",
            "write_outcome":"NOT_STARTED","auto_retry":false}));
        let before = b"one old anchor\n";
        std::fs::write(&patch_file, before).unwrap();
        let mut matching_sha256 = String::with_capacity(64);
        for byte in Sha256::digest(before) {
            write!(&mut matching_sha256, "{byte:02x}").unwrap();
        }
        for (patch_path, hash) in [(r"D:\Synthetic\patch.rs".to_owned(), "bad".to_owned()), (path, matching_sha256)] {
            let patch = FileInput::SourcePatch(PatchInput {
                path: patch_path, old_text: "old".into(), new_text: "new".into(), expected_sha256: hash,
            });
            let reply = broker.submit_file(patch, roots.clone()).await;
            assert_eq!(reply, json!({"status":"ERROR","error":"PREVIEW_REJECTED",
                "write_outcome":"NOT_STARTED","auto_retry":false}));
        }
        assert_eq!(std::fs::read(&patch_file).unwrap(), before);
        assert!(broker.admission.lock().unwrap().attempted.is_empty());
    }

    fn file_timeout(reason: &str) -> Value {
        json!({"status":"TIMED_OUT","reason":reason,"stage":"FILE_GUI","approval_state":"EXPIRED",
            "write_outcome":"NOT_STARTED","auto_retry":false,"required_action":"REPORT_AND_WAIT"})
    }

    #[tokio::test]
    async fn live_file_reply_validation_preserves_proven_outcomes_and_lost_exchange_correlation() {
        let label = format!("b11b-file-replies-{}", call_id().unwrap());
        let denied = json!({"status":"DENIED","outcome":"NOT_STARTED"});
        let rejected = json!({"status":"REJECTED","error":"DevOperationFailed","outcome":"NOT_STARTED","retry_allowed":false});
        let unavailable_review = json!({"status":"ERROR","error":"ReviewUnavailable","write_outcome":"NOT_STARTED",
            "auto_retry":false,"required_action":"REPORT_AND_WAIT"});
        for (mut result, defect) in [(denied, None), (rejected, None), (unavailable_review, None),
            (file_timeout("EXPIRED"), None), (file_timeout("CLOSED"), None),
            (json!({"status":"UNAVAILABLE"}), Some("wire-unavailable")),
            (json!({"status":"CREATED_LOCAL_DEV","outcome":"UNVERIFIED"}), Some("proof")),
            (json!({"status":"OUTCOME_UNKNOWN","error":"DevOperationFailed","outcome":"UNKNOWN","retry_allowed":false}),
                Some("backend-unknown")),
            (file_timeout("CLOSED"), Some("call")),
            (file_timeout("CLOSED"), Some("malformed")),
            (file_timeout("CLOSED"), Some("write")),
        ].into_iter().chain([
            ("stage", json!("INPUT_GUI")), ("reason", json!("OTHER")), ("approval_state", json!("APPROVED")),
            ("write_outcome", json!("UNKNOWN")), ("auto_retry", json!(true)), ("required_action", json!("RETRY")),
        ].into_iter().map(|(field, value)| {
            let mut result = file_timeout("EXPIRED");
            result[field] = value;
            (result, Some("timeout"))
        })) {
            let wire_result = result.clone();
            let writes = Arc::new(Mutex::new(Vec::new()));
            let captured = writes.clone();
            let broker = BrokerRead::with_file_exchange(move |plan, admit| {
                assert!(admit());
                let request = decode_request(plan.frame());
                captured.lock().unwrap().push(request["call_id"].clone());
                match defect {
                    Some("write") => Err(ExchangeError::Unconfirmed),
                    Some("malformed") => Ok(vec![1, 0, 0, 0, 0]),
                    _ => {
                        let id = if defect == Some("call") { json!(OFFLINE_CALL_ID) } else { request["call_id"].clone() };
                        Ok(framed(&json!({"v":1,"action":request["action"],"call_id":id,"result":wire_result})))
                    }
                }
            }).with_files(true);
            let observed = broker.submit_file(directory_input(&label), roots()).await;
            let writes = writes.lock().unwrap();
            assert_eq!(writes.len(), 1, "{defect:?}");
            if defect.is_some() {
                assert_eq!(observed, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
                    "call_id":writes[0],"auto_retry":false}), "{defect:?}");
            } else {
                result["auto_retry"] = json!(false);
                assert_eq!(observed, result);
            }
            assert!(broker.admission.lock().unwrap().attempted.is_empty());
        }
    }

    #[tokio::test]
    async fn live_file_interruption_keeps_attempted_write_unconfirmed_and_busy_stop_unsent() {
        let (entered, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let mut entered = Some(entered);
        let file: FileExchange = Box::new(move |plan, admit| {
            assert!(admit());
            entered.take().unwrap().send(decode_request(plan.frame())["call_id"].clone()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(ExchangeError::Unconfirmed)
        });
        let broker = BrokerRead::new(Exchange::Fake {
            read: Box::new(|_, _, _| panic!("unexpected read")),
            effect: Some(Box::new(|_, _| panic!("busy stop reached exchange"))),
            text: None,
            file: Some(file),
            source: None, window: None,
        }).with_effects(true).with_files(true).with_stop(true);
        let active = broker.clone();
        let input = directory_input(&format!("b11b-interrupted-{}", call_id().unwrap()));
        let call = tokio::spawn(async move { active.submit_file(input, roots()).await });
        let call_id = waiting.await.unwrap();
        let unavailable = json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable",
            "session_id":STOP_TARGET,"auto_retry":false});
        assert_eq!(broker.submit_stop(STOP_TARGET.into(), None).await, unavailable);
        broker.close();
        release.send(()).unwrap();
        assert_eq!(call.await.unwrap(), json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
            "call_id":call_id,"auto_retry":false}));
        assert_eq!(broker.submit_stop(STOP_TARGET.into(), Some(1.0)).await, unavailable);
        assert!(broker.admission.lock().unwrap().attempted.is_empty());
    }

    #[tokio::test]
    async fn unreserved_effect_worker_failure_depends_on_first_write_admission() {
        let label = format!("b11b-worker-fault-{}", call_id().unwrap());
        for admitted in [false, true] {
            let exchange = BrokerRead::with_file_exchange(move |_, admit| {
                if admitted { assert!(admit()); }
                panic!("synthetic worker interruption");
            }).with_files(true);
            let reply = exchange.submit_file(directory_input(&label), roots()).await;
            if admitted {
                assert_eq!(reply["status"], "OUTCOME_UNKNOWN");
                assert_eq!(reply["error"], "BrokerReplyUnconfirmed");
                assert!(crate::is_lower_hex(reply["call_id"].as_str().unwrap(), 32));
            } else {
                assert_eq!(reply, json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","auto_retry":false}));
            }
            assert!(exchange.admission.lock().unwrap().attempted.is_empty());
        }
    }

    #[tokio::test]
    async fn dropped_file_rpc_drains_at_most_one_exchange_and_close_before_first_write_refuses_it() {
        let label = format!("b11b-dropped-rpc-{}", call_id().unwrap());
        for (admit_before_interruption, abort) in [(false, false), (false, true), (true, true)] {
            let (entered, waiting) = oneshot::channel();
            let (completed, finished) = oneshot::channel();
            let (release, resume) = mpsc::channel();
            let mut entered = Some(entered);
            let mut completed = Some(completed);
            let sends = Arc::new(AtomicUsize::new(0));
            let counted = sends.clone();
            let broker = BrokerRead::with_file_exchange(move |_, admit| {
                if admit_before_interruption {
                    assert!(admit());
                    counted.fetch_add(1, Ordering::Relaxed);
                }
                entered.take().unwrap().send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                if !admit_before_interruption { assert!(!admit()); }
                completed.take().unwrap().send(()).unwrap();
                Err(if admit_before_interruption { ExchangeError::Unconfirmed } else { ExchangeError::BeforeSend })
            }).with_files(true);
            let active = broker.clone();
            let input = directory_input(&label);
            let rpc = tokio::spawn(async move { active.submit_file(input, roots()).await });
            waiting.await.unwrap();
            if abort {
                rpc.abort();
                assert!(rpc.await.unwrap_err().is_cancelled());
                release.send(()).unwrap();
            } else {
                broker.close();
                release.send(()).unwrap();
                assert_eq!(rpc.await.unwrap(), json!({
                    "status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","auto_retry":false,
                }));
            }
            finished.await.unwrap();
            let _drained = broker.exchange.lock().await;
            assert_eq!(sends.load(Ordering::Relaxed), usize::from(admit_before_interruption));
            assert!(broker.admission.lock().unwrap().attempted.is_empty());
        }
    }

    fn timed_out(reason: &str) -> Value {
        json!({"status":"TIMED_OUT","reason":reason,"stage":"FIRST_GUI",
            "approval_state":"EXPIRED","launch_outcome":"NOT_STARTED","auto_retry":false,
            "required_action":"REPORT_AND_WAIT"})
    }

    fn wait_input(id: Option<&str>, wait_seconds: f64, cwd: &str, interactive: bool) -> LiveCommandInput {
        LiveCommandInput::Wait(serde_json::from_value(json!({
            "executable":PROGRAM,"argv":["synthetic"],"cwd":cwd,"wait_seconds":wait_seconds,
            "interactive":interactive,"request_id":id,
        })).unwrap())
    }

    #[tokio::test]
    async fn live_wait_uses_fresh_call_ids_and_preserves_or_generates_request_id() {
        let (sent, captured) = mpsc::channel();
        let broker = fake_effect(move |plan, admit| {
            assert!(admit());
            let request = frame_request(plan);
            sent.send(request.clone()).unwrap();
            Ok(reply_frame(&request, json!({"status":"COMPLETED","session_id":"3".repeat(48)})))
        }).with_wait_task(true);
        let mut previous = OFFLINE_CALL_ID.to_owned();
        for (supplied, wait_seconds) in [(Some(ID), 0.0), (None, 90.0)] {
            let reply = broker.submit_command(wait_input(supplied, wait_seconds, CWD, false), roots()).await;
            let request = captured.recv_timeout(Duration::from_secs(5)).unwrap();
            let id = reply["request_id"].as_str().unwrap();
            assert!(crate::is_lower_hex(id, 32));
            if let Some(supplied) = supplied {
                assert_eq!(id, supplied);
            }
            let call = request["call_id"].as_str().unwrap();
            assert!(crate::is_lower_hex(call, 32));
            assert_ne!(call, OFFLINE_CALL_ID);
            assert_ne!(call, previous);
            previous = call.to_owned();
            assert_eq!(request["action"], "run_command_wait");
            assert_eq!(request["arguments"], json!({"executable":PROGRAM,"argv":["synthetic"],"cwd":CWD,
                "timeout":5.0,"output_limit":8192,"wait_seconds":wait_seconds,"request_id":id}));
            assert_eq!(reply, json!({"status":"COMPLETED","session_id":"3".repeat(48),
                "request_id":id,"auto_retry":false}));
        }
        assert!(captured.try_recv().is_err());
    }

    #[tokio::test]
    async fn live_wait_validates_scope_and_policy_before_reserving_or_sending() {
        let disabled = fake_effect(|_, _| panic!("unflagged wait reached send"));
        assert_eq!(disabled.submit_command(wait_input(Some(ID), 1.0, CWD, false), roots()).await,
            json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","request_id":ID,"auto_retry":false}));

        let broker = fake_effect(|plan, admit| {
            let request = frame_request(plan);
            assert_eq!(request["arguments"]["wait_seconds"], 0.5);
            assert!(admit());
            Ok(reply_frame(&request, json!({"status":"DENIED"})))
        }).with_wait_task(true);
        for (wait_seconds, cwd, interactive, status, error) in [
            (-0.1, CWD, false, "ERROR", "InvalidCommandRequest"),
            (90.1, CWD, false, "ERROR", "InvalidCommandRequest"),
            (0.5, CREATE_ROOT, false, "DENY", "FullScopeRequired"),
            (0.5, CWD, true, "DENY", "DevInteractiveOnly"),
        ] {
            let reply = broker.submit_command(wait_input(Some(ID), wait_seconds, cwd, interactive), roots()).await;
            assert_eq!(reply, json!({"status":status,"error":error,"request_id":ID,"auto_retry":false}));
            assert!(broker.admission.lock().unwrap().attempted.is_empty());
        }
        assert_eq!(broker.submit_command(wait_input(Some(ID), 0.5, CWD, false), roots()).await["status"], "DENIED");
    }

    #[tokio::test]
    async fn live_wait_projects_distinct_outcomes_and_refuses_resend_across_routes() {
        let mut completed = json!({"status":"COMPLETED","session_id":"3".repeat(48),"exit_code":0,
            "pid":42,"stdout":"synthetic","stderr":"","offset":0,"next_offset":9,"captured_bytes":9,
            "returned_bytes":9,"truncated":false,"overflow":false,"output_incomplete":false,
            "chunks":[{"offset":0,"stream":"stdout","data_base64":"c3ludGhldGlj"}],
            "pending_id":OTHER_ID,"decision":"REVIEW","stage":"LAUNCH","reason":"STARTED",
            "approval_state":"CONSUMED","launch_outcome":"STARTED"});
        completed["launch_phase"] = json!("RUNNING");
        for outcome in [
            completed, json!({"status":"RUNNING","session_id":"3".repeat(48)}),
            json!({"status":"TIMEOUT","session_id":"3".repeat(48)}),
            json!({"status":"REVIEW","pending_id":OTHER_ID}),
            json!({"status":"PENDING","pending_id":OTHER_ID}),
            json!({"status":"DENIED","launch_outcome":"NOT_STARTED"}),
            json!({"status":"DENY"}),
            timed_out("EXPIRED"), timed_out("CLOSED"),
            json!({"status":"ERROR","error":"UnknownSession","decision":"REVIEW","launch_outcome":"STARTED"}),
            json!({"status":"ERROR","error":"OwnerReviewUnavailable","reason":"REVIEW_BUSY"}),
            json!({"status":"UNKNOWN","pending_id":OTHER_ID}),
            json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyTooLarge"}),
            json!({"status":"DENY_DUPLICATE_UNKNOWN","error":"PossibleDuplicateLaunchOutcomeUnknown"}),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let mut offered = outcome.clone();
            if offered["status"] == "COMPLETED" {
                offered["unrecognized_metadata"] = json!("omit this");
            }
            let broker = fake_effect(move |plan, admit| {
                assert!(admit());
                counted.fetch_add(1, Ordering::Relaxed);
                Ok(reply_frame(&frame_request(plan), offered.clone()))
            }).with_wait_task(true);
            let mut expected = outcome;
            expected["request_id"] = json!(ID);
            expected["auto_retry"] = json!(false);
            let wait = || broker.submit_command(wait_input(Some(ID), 1.0, CWD, false), roots());
            assert_eq!(wait().await, expected);
            let duplicate = json!({"status":"DENY","error":"RequestAlreadyAttempted","request_id":ID,"auto_retry":false});
            assert_eq!(wait().await, duplicate);
            assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await, duplicate);
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn live_wait_keeps_invalid_replies_and_the_first_write_failure_unconfirmed() {
        for failure in ["first write", "malformed", "call", "action", "request", "missing", "status",
            "unexpected status", "wire unavailable",
            "timeout", "retry", "session missing", "session invalid", "pending missing", "pending type",
            "pending length", "pending hex"]
        {
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let broker = fake_effect(move |plan, admit| {
                assert!(admit());
                counted.fetch_add(1, Ordering::Relaxed);
                let request = frame_request(plan);
                let baseline = reply_frame(&request, json!({"status":"PENDING","pending_id":OTHER_ID}));
                let mut frame: Value = serde_json::from_slice(&baseline[4..]).unwrap();
                match failure {
                    "first write" => return Err(ExchangeError::Unconfirmed),
                    "malformed" => return Ok(vec![1, 0, 0, 0, b'!']),
                    "call" => frame["call_id"] = json!(OFFLINE_CALL_ID),
                    "action" => frame["action"] = json!("run_command"),
                    "request" => frame["result"]["request_id"] = json!(OTHER_ID),
                    "missing" => { frame["result"].as_object_mut().unwrap().remove("request_id"); }
                    "status" => frame["result"]["status"] = json!(123),
                    "unexpected status" => frame["result"] = json!({"status":"OK","request_id":ID}),
                    "wire unavailable" => frame["result"] = json!({"status":"UNAVAILABLE","request_id":ID,
                        "error":"ProtectedBrokerUnavailable"}),
                    "timeout" => frame["result"] = json!({"status":"TIMED_OUT","reason":"EXPIRED","request_id":ID}),
                    "retry" => frame["result"]["auto_retry"] = json!(true),
                    "session missing" => frame["result"] = json!({"status":"COMPLETED","request_id":ID}),
                    "session invalid" => frame["result"] = json!({"status":"RUNNING","request_id":ID,"session_id":"bad"}),
                    "pending missing" => { frame["result"].as_object_mut().unwrap().remove("pending_id"); }
                    "pending type" => frame["result"]["pending_id"] = json!(123),
                    "pending length" => frame["result"]["pending_id"] = json!("1".repeat(31)),
                    "pending hex" => frame["result"]["pending_id"] = json!("A".repeat(32)),
                    _ => unreachable!(),
                }
                Ok(framed(&frame))
            }).with_wait_task(true);
            let submit = || broker.submit_command(wait_input(Some(ID), 1.0, CWD, false), roots());
            assert_eq!(submit().await,
                json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","request_id":ID,"auto_retry":false}),
                "{failure}");
            assert_eq!(submit().await["error"], "RequestAlreadyAttempted");
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn live_wait_unavailable_before_write_keeps_request_id_unreserved() {
        let mut checked = false;
        let broker = fake_effect(move |plan, admit| {
            if !checked {
                checked = true;
                return Err(ExchangeError::BeforeSend);
            }
            assert!(admit());
            Ok(reply_frame(&frame_request(plan), json!({"status":"DENIED"})))
        }).with_wait_task(true);
        let submit = || broker.submit_command(wait_input(Some(ID), 1.0, CWD, false), roots());
        assert_eq!(submit().await, json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable",
            "request_id":ID,"auto_retry":false}));
        assert!(broker.admission.lock().unwrap().attempted.is_empty());
        assert_eq!(submit().await["status"], "DENIED");
        assert_eq!(submit().await["error"], "RequestAlreadyAttempted");
    }

    #[tokio::test]
    async fn live_task_selects_exact_preset_and_unknown_name_does_not_spend_request_id() {
        let (sent, captured) = mpsc::channel();
        let broker = fake_effect(move |plan, admit| {
            assert!(admit());
            let request = frame_request(plan);
            sent.send(request.clone()).unwrap();
            Ok(reply_frame(&request, json!({"status":"PENDING","pending_id":OTHER_ID})))
        }).with_wait_task(true);
        let argv = ["preset", "exact value"];
        let preset: TaskPreset = serde_json::from_value(json!({"name":"synthetic-task","description":"Synthetic",
            "executable":PROGRAM,"argv":argv,"cwd":CWD,"timeout":12.5,"output_limit":24000})).unwrap();
        let presets: Arc<[TaskPreset]> = vec![preset].into();
        let task = |name| {
            let input: TaskInput = serde_json::from_value(json!({"name":name,"wait_seconds":1.25,"request_id":ID})).unwrap();
            LiveCommandInput::Task(input, presets.clone())
        };
        assert_eq!(broker.submit_command(task("missing"), roots()).await,
            json!({"status":"DENY","error":"UnknownTask","auto_retry":false}));
        assert!(captured.try_recv().is_err());
        assert!(broker.admission.lock().unwrap().attempted.is_empty());

        assert_eq!(broker.submit_command(task("synthetic-task"), roots()).await,
            json!({"status":"PENDING","request_id":ID,"pending_id":OTHER_ID,"auto_retry":false}));
        let request = captured.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(request["action"], "run_command_wait");
        assert_eq!(request["arguments"], json!({"executable":PROGRAM,"argv":argv,"cwd":CWD,
            "timeout":12.5,"output_limit":24000,"wait_seconds":1.25,"request_id":ID}));
        assert_eq!(broker.submit_command(task("synthetic-task"), roots()).await["error"], "RequestAlreadyAttempted");
        assert!(captured.try_recv().is_err());
        assert!(serde_json::from_value::<TaskInput>(json!({"name":"synthetic-task","argv":["override"]})).is_err());
    }

    #[tokio::test]
    async fn live_command_uses_fresh_call_ids_and_preserves_or_generates_request_id() {
        let (calls, captured) = mpsc::channel();
        let broker = fake_effect(move |plan, admit| {
            let request = frame_request(plan);
            assert!(admit());
            calls.send(request.clone()).unwrap();
            Ok(reply_frame(&request, json!({"status":"RUNNING","session_id":"3".repeat(48)})))
        });
        let mut previous = OFFLINE_CALL_ID.to_owned();
        for supplied in [Some(ID), None] {
            let reply = broker.submit(submit_input(supplied), roots()).await;
            let frame = captured.recv_timeout(Duration::from_secs(5)).unwrap();
            let id = reply["request_id"].as_str().unwrap();
            assert!(crate::is_lower_hex(id, 32));
            if let Some(supplied) = supplied {
                assert_eq!(id, supplied);
            }
            let call = frame["call_id"].as_str().unwrap();
            assert!(crate::is_lower_hex(call, 32));
            assert_ne!(call, OFFLINE_CALL_ID);
            assert_ne!(call, previous);
            previous = call.to_owned();
            assert_eq!(frame["action"], "run_command");
            assert_eq!(frame["arguments"]["request_id"], id);
            assert_eq!(reply, json!({"status":"RUNNING","session_id":"3".repeat(48),
                "request_id":id,"auto_retry":false}));
        }
        assert!(captured.try_recv().is_err());
    }

    #[tokio::test]
    async fn live_command_projects_verified_results_and_does_not_resend_them() {
        for outcome in [
            json!({"status":"RUNNING","session_id":"3".repeat(48)}),
            json!({"status":"REVIEW","pending_id":OTHER_ID}),
            json!({"status":"PENDING","pending_id":OTHER_ID}),
            json!({"status":"DENIED","launch_outcome":"NOT_STARTED"}),
            timed_out("EXPIRED"), timed_out("CLOSED"),
            json!({"status":"ERROR","error":"SyntheticError"}),
            json!({"status":"UNKNOWN"}),
            json!({"status":"DENY_DUPLICATE_UNKNOWN","error":"RequestIdUsedInEarlierRun"}),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let offered = outcome.clone();
            let broker = fake_effect(move |plan, admit| {
                assert!(admit());
                counted.fetch_add(1, Ordering::Relaxed);
                Ok(reply_frame(&frame_request(plan), offered.clone()))
            });
            let mut expected = outcome;
            expected["request_id"] = json!(ID);
            expected["auto_retry"] = json!(false);
            assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await, expected);
            assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await,
                json!({"status":"DENY","error":"RequestAlreadyAttempted","request_id":ID,"auto_retry":false}));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn live_command_preserves_uncertainty_and_does_not_resend_unconfirmed_outcomes() {
        for failure in ["first write", "malformed", "call", "action", "request", "missing", "timeout", "retry"] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let broker = fake_effect(move |plan, admit| {
                assert!(admit());
                counted.fetch_add(1, Ordering::Relaxed);
                let request = frame_request(plan);
                let baseline = reply_frame(&request, json!({"status":"UNKNOWN"}));
                let mut frame: Value = serde_json::from_slice(&baseline[4..]).unwrap();
                match failure {
                    "first write" => return Err(ExchangeError::Unconfirmed),
                    "malformed" => return Ok(vec![1, 0, 0, 0, b'!']),
                    "call" => frame["call_id"] = json!(OFFLINE_CALL_ID),
                    "action" => frame["action"] = json!("run_command_wait"),
                    "request" => frame["result"]["request_id"] = json!(OTHER_ID),
                    "missing" => { frame["result"].as_object_mut().unwrap().remove("request_id"); }
                    "timeout" => frame["result"] = json!({"status":"TIMED_OUT","reason":"EXPIRED","request_id":ID}),
                    "retry" => frame["result"]["auto_retry"] = json!(true),
                    _ => unreachable!(),
                }
                Ok(framed(&frame))
            });
            assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await,
                json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","request_id":ID,"auto_retry":false}),
                "{failure}");
            assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await["error"], "RequestAlreadyAttempted");
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn live_command_admission_is_shared_and_early_unavailability_does_not_spend() {
        let (entered, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let mut entered = Some(entered);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = attempts.clone();
        let broker = BrokerRead::with_effect_exchange(
            move |_, _, admit| {
                entered.take().unwrap().send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(admit());
                Observation::Unavailable
            },
            move |plan, admit| {
                assert!(admit());
                counted.fetch_add(1, Ordering::Relaxed);
                Ok(reply_frame(&frame_request(plan), json!({"status":"DENIED"})))
            },
        );
        let reader = broker.clone();
        let read = tokio::spawn(async move { reader.observe(Query::RequestStatus, ID.into()).await });
        tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
        assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await,
            json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","request_id":ID,"auto_retry":false}));
        assert!(!broker.admission.lock().unwrap().attempted.contains_key(ID));
        release.send(()).unwrap();
        read.await.unwrap();
        assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await["status"], "DENIED");
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn live_command_drop_or_close_before_admission_never_spends_or_writes() {
        for close in [false, true] {
            let (entered, waiting) = oneshot::channel();
            let (release, resume) = mpsc::channel();
            let (checked, decision) = oneshot::channel();
            let mut entered = Some(entered);
            let mut checked = Some(checked);
            let broker = fake_effect(move |_, admit| {
                entered.take().unwrap().send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                checked.take().unwrap().send(admit()).unwrap();
                Err(ExchangeError::BeforeSend)
            });
            let active = broker.clone();
            let call = tokio::spawn(async move { active.submit(submit_input(Some(ID)), roots()).await });
            tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
            if close {
                broker.close();
                release.send(()).unwrap();
                assert_eq!(call.await.unwrap()["error"], "ProtectedBrokerUnavailable");
            } else {
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
                release.send(()).unwrap();
            }
            assert!(!tokio::time::timeout(Duration::from_secs(5), decision).await.unwrap().unwrap());
            assert!(broker.admission.lock().unwrap().attempted.is_empty());
        }
    }

    #[tokio::test]
    async fn live_command_keeps_admitted_attempt_on_close_and_refuses_in_flight_duplicates() {
        let (admitted, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let mut admitted = Some(admitted);
        let broker = fake_effect(move |_, admit| {
            assert!(admit());
            assert!(!admit());
            admitted.take().unwrap().send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(ExchangeError::Unconfirmed)
        });
        let active = broker.clone();
        let call = tokio::spawn(async move { active.submit(submit_input(Some(ID)), roots()).await });
        tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
        assert_eq!(broker.submit(submit_input(Some(ID)), roots()).await["error"], "RequestAlreadyAttempted");
        assert_eq!(broker.observe(Query::RequestStatus, ID.to_owned()).await["status"], "UNAVAILABLE");
        broker.close();
        release.send(()).unwrap();
        assert_eq!(call.await.unwrap()["error"], "BrokerReplyUnconfirmed");
        assert_eq!(broker.admission.lock().unwrap().attempted.len(), 1);
    }

    #[tokio::test]
    async fn live_command_attempt_table_retains_all_256_entries_and_fails_closed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let broker = fake_effect(move |plan, admit| {
            assert!(admit());
            counted.fetch_add(1, Ordering::Relaxed);
            Ok(reply_frame(&frame_request(plan), json!({"status":"DENIED"})))
        });
        for index in 0..ATTEMPT_CAPACITY {
            let id = format!("{index:032x}");
            assert_eq!(broker.submit(submit_input(Some(&id)), roots()).await["status"], "DENIED");
        }
        let extra = format!("{ATTEMPT_CAPACITY:032x}");
        assert_eq!(broker.submit(submit_input(Some(&extra)), roots()).await,
            json!({"status":"UNAVAILABLE","error":"AttemptCapacityExhausted","request_id":extra,"auto_retry":false}));
        assert_eq!(broker.submit(submit_input(Some(OFFLINE_CALL_ID)), roots()).await["error"], "RequestAlreadyAttempted");
        assert_eq!(calls.load(Ordering::Relaxed), ATTEMPT_CAPACITY);
    }

    #[tokio::test]
    async fn live_command_shares_preflight_validation_and_foreground_limit() {
        let (calls, captured) = mpsc::channel();
        let broker = fake_effect(move |plan, admit| {
            assert!(admit());
            let frame = frame_request(plan);
            calls.send(frame.clone()).unwrap();
            Ok(reply_frame(&frame, json!({"status":"DENIED"})))
        });
        let args = |timeout, background, interactive, cwd, request_id| serde_json::from_value(json!({
            "executable":PROGRAM,"argv":[],"cwd":cwd,"request_id":request_id,
            "timeout":timeout,"background":background,"interactive":interactive
        })).unwrap();
        for (input, reason, correlation) in [
            (args(30.01, false, false, CWD, ID), "InvalidCommandRequest", Some(ID)),
            (args(30.0, false, true, CWD, ID), "DevInteractiveOnly", Some(ID)),
            (args(30.0, false, false, env!("CARGO_MANIFEST_DIR"), ID), "FullScopeRequired", Some(ID)),
            (args(30.0, false, false, CWD, "invalid"), "InvalidCommandRequest", None),
        ] {
            let reply = broker.submit(input, roots()).await;
            assert_eq!(reply["error"], reason);
            assert_eq!(reply["request_id"], json!(correlation));
            assert_eq!(reply["auto_retry"], false);
            assert!(captured.try_recv().is_err());
        }
        for (timeout, background, id) in [(30.0, false, ID), (30.01, true, OTHER_ID)] {
            assert_eq!(broker.submit(args(timeout, background, false, CWD, id), roots()).await["status"], "DENIED");
            let frame = captured.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(frame["arguments"]["timeout"], timeout);
            assert_eq!(frame["arguments"]["background"], background);
        }
    }

    #[tokio::test]
    async fn busy_call_is_not_queued_and_shutdown_blocks_the_first_send() {
        let (entered, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let mut entered = Some(entered);
        let attempted = Arc::new(AtomicUsize::new(0));
        let calls = attempted.clone();
        let broker = BrokerRead::with_exchange(move |_, _, admit| {
            entered.take().unwrap().send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            if admit() {
                calls.fetch_add(1, Ordering::AcqRel);
                Observation::OutcomeUnknown
            } else {
                Observation::Unavailable
            }
        });
        let active = broker.clone();
        let task = tokio::spawn(async move { active.observe(Query::RequestStatus, ID.into()).await });
        waiting.await.unwrap();
        assert_eq!(broker.observe(Query::ReviewStatus, ID.into()).await["status"], "UNAVAILABLE");
        broker.close();
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap()["status"], "UNAVAILABLE");
        assert_eq!(attempted.load(Ordering::Acquire), 0);
        assert_eq!(broker.observe(Query::RequestStatus, ID.into()).await["status"], "UNAVAILABLE");
    }

    #[tokio::test]
    async fn a_dropped_rpc_cannot_start_a_write() {
        let (entered, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let (noted, decision) = oneshot::channel();
        let mut entered = Some(entered);
        let mut noted = Some(noted);
        let broker = BrokerRead::with_exchange(move |_, _, admit| {
            entered.take().unwrap().send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            noted.take().unwrap().send(admit()).unwrap();
            Observation::Unavailable
        });
        let task = tokio::spawn(async move { broker.observe(Query::RequestStatus, ID.into()).await });
        waiting.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        assert!(!decision.await.unwrap());
    }

    #[tokio::test]
    async fn closing_after_admission_does_not_reclassify_the_outcome() {
        let (admitted, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let mut admitted = Some(admitted);
        let broker = BrokerRead::with_exchange(move |_, _, admit| {
            assert!(admit());
            admitted.take().unwrap().send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Observation::OutcomeUnknown
        });
        let active = broker.clone();
        let call = tokio::spawn(async move { active.observe(Query::RequestStatus, ID.into()).await });
        waiting.await.unwrap();
        broker.close();
        release.send(()).unwrap();
        assert_eq!(call.await.unwrap()["status"], "OUTCOME_UNKNOWN");
        assert_eq!(broker.observe(Query::RequestStatus, ID.into()).await["status"], "UNAVAILABLE");
    }

    #[tokio::test]
    async fn a_lost_reply_is_not_reissued_or_replaced_with_local_state() {
        let observed = Arc::new(AtomicUsize::new(0));
        let calls = observed.clone();
        let broker = BrokerRead::with_exchange(move |query, id, admit| {
            assert_eq!((query, id), (Query::ReviewStatus, ID));
            assert!(admit());
            assert!(!admit());
            calls.fetch_add(1, Ordering::AcqRel);
            Observation::OutcomeUnknown
        });
        assert_eq!(broker.observe(Query::ReviewStatus, ID.into()).await,
            json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","auto_retry":false}));
        assert_eq!(observed.load(Ordering::Acquire), 1);
    }
}
