//! Input schemas and fail-closed results for the DEV MCP effect preflight.
use crate::broker_read::call_id;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sora_commander_rust::{
    broker_wire::{
        ExchangeError,
        effect_plan::{CommandSubmit, CommandWait, EffectPlan, EffectRequest},
    },
    ogf_bridge::OgfCommand,
    ogf_cue::{INVALID as INVALID_OGF_CUE, OgfCue},
    read_files::CommandRoots,
    task_presets::TaskPreset,
};
use std::{borrow::Cow, sync::Arc};

pub(crate) const OFFLINE_CALL_ID: &str = "00000000000000000000000000000000";
pub(crate) const TOOLS: &[&str] = &[
    "run_command", "run_command_wait", "run_task", "stop_process", "stop_process_wait", "ogf_cue",
];

pub(crate) struct Enabled {
    pub(crate) disposable_root: Option<String>,
}

fn timeout_default() -> f64 { 5.0 }
fn output_default() -> u32 { 8192 }
fn wait_default() -> f64 { 50.0 }
fn ttl_default() -> u32 { 3000 }

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubmitInput {
    executable: String,
    argv: Vec<String>,
    cwd: String,
    #[serde(default = "timeout_default")]
    #[schemars(range(min = 0.01, max = 3600))]
    timeout: f64,
    #[serde(default = "output_default")]
    #[schemars(range(min = 128, max = 65536))]
    output_limit: u32,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    interactive: bool,
    request_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TunnelSubmitInput {
    executable: String,
    argv: Vec<String>,
    cwd: String,
    #[serde(default = "timeout_default")]
    #[schemars(range(min = 0.01, max = 3600))]
    timeout: f64,
    #[serde(default = "output_default")]
    #[schemars(range(min = 128, max = 65536))]
    output_limit: u32,
    #[schemars(regex(pattern = "^[0-9a-f]{32}$"))]
    request_id: String,
}

impl From<TunnelSubmitInput> for SubmitInput {
    fn from(input: TunnelSubmitInput) -> Self {
        Self { executable: input.executable, argv: input.argv, cwd: input.cwd,
            timeout: input.timeout, output_limit: input.output_limit,
            background: true, interactive: false, request_id: Some(input.request_id) }
    }
}

#[cfg(test)]
#[test]
fn tunnel_submit_sets_background_and_cannot_select_interactive() {
    let valid = json!({"executable":r"D:\Synthetic\pwsh.exe", "cwd":r"D:\Synthetic",
        "argv":[], "request_id":"1".repeat(32)});
    let command: SubmitInput = serde_json::from_value::<TunnelSubmitInput>(valid.clone()).unwrap().into();
    assert!(command.background);
    assert!(!command.interactive);
    assert_eq!(command.timeout, timeout_default());
    assert_eq!(command.output_limit, output_default());
    let mut invalid = valid;
    invalid["interactive"] = json!(true);
    assert!(serde_json::from_value::<TunnelSubmitInput>(invalid).is_err());
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitInput {
    executable: String,
    argv: Vec<String>,
    cwd: String,
    #[serde(default = "timeout_default")]
    #[schemars(range(min = 0.01, max = 3600))]
    timeout: f64,
    #[serde(default = "output_default")]
    #[schemars(range(min = 128, max = 65536))]
    output_limit: u32,
    #[serde(default = "wait_default")]
    #[schemars(range(min = 0, max = 90))]
    wait_seconds: f64,
    #[serde(default)]
    interactive: bool,
    request_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskInput {
    name: String,
    #[serde(default = "wait_default")]
    #[schemars(range(min = 0, max = 90))]
    wait_seconds: f64,
    request_id: Option<String>,
}

pub(crate) enum LiveCommandInput {
    Submit(SubmitInput),
    Wait(WaitInput),
    Task(TaskInput, Arc<[TaskPreset]>),
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StopInput {
    pub(crate) session_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StopWaitInput {
    pub(crate) session_id: String,
    #[serde(default = "wait_default")]
    #[schemars(range(min = 0, max = 90))]
    pub(crate) wait_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CueInput {
    session_id: String,
    action: String,
    emotion: String,
    #[schemars(range(min = 0, max = 1))]
    intensity: f64,
    gaze: String,
    message: Option<String>,
    #[serde(default = "ttl_default")]
    #[schemars(range(min = 100, max = 10000))]
    ttl_ms: u32,
    #[serde(default = "wait_default")]
    #[schemars(range(min = 0, max = 90))]
    wait_seconds: f64,
}

#[derive(JsonSchema)]
#[schemars(transparent)]
pub(crate) struct LiveCueInput(pub(crate) CueInput);

impl<'de> Deserialize<'de> for LiveCueInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        CueInput::deserialize(deserializer).map(Self)
            .map_err(|_| serde::de::Error::custom(INVALID_OGF_CUE))
    }
}

#[derive(JsonSchema)]
#[schemars(transparent)]
pub(crate) struct LiveSendInput(pub(crate) crate::dev_effect_preflight::SendInput);

impl<'de> Deserialize<'de> for LiveSendInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::dev_effect_preflight::SendInput::deserialize(deserializer).map(Self)
            .map_err(|_| serde::de::Error::custom("InvalidInteractiveInput"))
    }
}

fn denied(reason: &'static str) -> Value {
    json!({"status":"DENY","error":reason})
}

pub(crate) fn request_id(value: Option<&str>) -> Option<Cow<'_, str>> {
    match value {
        Some(id) => Some(Cow::Borrowed(id)),
        None => call_id().map(Cow::Owned),
    }
}

fn unavailable_id() -> Value {
    json!({"status":"UNAVAILABLE","error":"RequestIdUnavailable","auto_retry":false})
}

fn prepare_result(plan: Result<EffectPlan<'_>, &'static str>) -> Value {
    match plan {
        Ok(plan) => {
            let mut result = plan.finish(Err(ExchangeError::BeforeSend));
            result["auto_retry"] = json!(false);
            result
        }
        Err(reason @ ("FullScopeRequired" | "UnknownTask")) => denied(reason),
        Err(reason) => json!({"status":"ERROR","error":reason}),
    }
}

impl SubmitInput {
    pub(crate) fn preflight(&self, roots: Option<&CommandRoots>) -> Value {
        if self.interactive {
            return denied("DevInteractiveOnly");
        }
        let Some(roots) = roots else { return denied("FullScopeRequired") };
        let Some(request_id) = request_id(self.request_id.as_deref()) else { return unavailable_id() };
        prepare_result(self.prepare(roots, OFFLINE_CALL_ID, &request_id))
    }

    fn prepare<'a>(&'a self, roots: &CommandRoots, call: &'a str, id: &'a str) -> Result<EffectPlan<'a>, &'static str> {
        EffectPlan::prepare_submission(roots, call, CommandSubmit {
            executable: &self.executable, argv: &self.argv, cwd: &self.cwd, timeout: self.timeout,
            output_limit: self.output_limit, background: self.background, request_id: id,
        })
    }

    fn prepare_interactive<'a>(
        &'a self, roots: &CommandRoots, call: &'a str, id: &'a str,
    ) -> Result<EffectPlan<'a>, &'static str> {
        EffectPlan::prepare_interactive(roots, call, CommandSubmit {
            executable: &self.executable, argv: &self.argv, cwd: &self.cwd, timeout: self.timeout,
            output_limit: self.output_limit, background: self.background, request_id: id,
        })
    }
}

impl LiveCommandInput {
    pub(crate) fn is_wait(&self) -> bool {
        matches!(self, Self::Wait(_) | Self::Task(..))
    }

    pub(crate) fn live_request_id(&self) -> Result<String, Value> {
        let provided = match self {
            Self::Submit(input) => &input.request_id,
            Self::Wait(input) => &input.request_id,
            Self::Task(input, presets) => {
                if !input.has_preset(presets) {
                    return Err(json!({"status":"DENY","error":"UnknownTask","auto_retry":false}));
                }
                &input.request_id
            }
        };
        if provided.as_deref().is_some_and(|id| !crate::is_lower_hex(id, 32)) {
            return Err(live_reply("ERROR", "InvalidCommandRequest", None));
        }
        request_id(provided.as_deref()).map(Cow::into_owned)
            .ok_or_else(|| live_reply("UNAVAILABLE", "RequestIdUnavailable", None))
    }

    pub(crate) fn interactive_submission_missing_id(&self) -> bool {
        matches!(self, Self::Submit(input) if input.interactive && input.request_id.is_none())
    }

    pub(crate) fn live_plan<'a>(
        &'a self, roots: Option<&CommandRoots>, call: &'a str, id: &'a str, enabled: bool,
    ) -> Result<EffectPlan<'a>, Value> {
        let interactive = match self {
            Self::Submit(input) => input.interactive,
            Self::Wait(input) => input.interactive,
            Self::Task(..) => false,
        };
        if interactive && (!enabled || self.is_wait()) {
            return Err(live_reply("DENY", "DevInteractiveOnly", Some(id)));
        }
        let roots = roots.ok_or_else(|| live_reply("DENY", "FullScopeRequired", Some(id)))?;
        let plan = match self {
            Self::Submit(input) if interactive => input.prepare_interactive(roots, call, id),
            Self::Submit(input) => input.prepare(roots, call, id),
            Self::Wait(input) => input.prepare(roots, call, id),
            Self::Task(input, presets) => input.prepare(roots, call, presets, id),
        };
        plan.map_err(|reason| {
            let status = if reason == "FullScopeRequired" { "DENY" } else { "ERROR" };
            live_reply(status, reason, Some(id))
        })
    }
}

pub(crate) fn live_reply(status: &str, error: &str, request_id: Option<&str>) -> Value {
    json!({"status":status,"error":error,"request_id":request_id,"auto_retry":false})
}

impl WaitInput {
    pub(crate) fn from_ogf(command: OgfCommand) -> Self {
        Self {
            executable: command.executable,
            argv: command.argv,
            cwd: command.cwd,
            timeout: command.timeout,
            output_limit: command.output_limit,
            wait_seconds: command.wait_seconds,
            interactive: false,
            request_id: None,
        }
    }

    pub(crate) fn preflight(&self, roots: Option<&CommandRoots>) -> Value {
        if self.interactive {
            return denied("DevInteractiveOnly");
        }
        let Some(roots) = roots else { return denied("FullScopeRequired") };
        let Some(request_id) = request_id(self.request_id.as_deref()) else { return unavailable_id() };
        prepare_result(self.prepare(roots, OFFLINE_CALL_ID, &request_id))
    }

    fn prepare<'a>(&'a self, roots: &CommandRoots, call: &'a str, id: &'a str) -> Result<EffectPlan<'a>, &'static str> {
        EffectPlan::prepare_command(roots, call, CommandWait {
            executable: &self.executable, argv: &self.argv, cwd: &self.cwd, timeout: self.timeout,
            output_limit: self.output_limit, wait_seconds: self.wait_seconds, request_id: id,
        })
    }
}

impl TaskInput {
    pub(crate) fn preflight(&self, roots: Option<&CommandRoots>, presets: &[TaskPreset]) -> Value {
        let Some(roots) = roots else {
            return denied(if self.has_preset(presets) {
                "FullScopeRequired"
            } else {
                "UnknownTask"
            });
        };
        let Some(request_id) = request_id(self.request_id.as_deref()) else { return unavailable_id() };
        prepare_result(self.prepare(roots, OFFLINE_CALL_ID, presets, &request_id))
    }

    fn has_preset(&self, presets: &[TaskPreset]) -> bool {
        presets.iter().any(|preset| preset.name() == self.name)
    }

    fn prepare<'a>(
        &self, roots: &CommandRoots, call: &'a str, presets: &'a [TaskPreset], id: &'a str,
    ) -> Result<EffectPlan<'a>, &'static str> {
        EffectPlan::prepare_task(roots, call, presets, &self.name, self.wait_seconds, id)
    }
}

pub(crate) fn stop_plan<'a>(
    call_id: &'a str, session_id: &'a str, wait: Option<f64>,
) -> Result<EffectPlan<'a>, &'static str> {
    let request = match wait {
        Some(wait_seconds) => EffectRequest::StopWait { session_id, wait_seconds },
        None => EffectRequest::Stop { session_id },
    };
    EffectPlan::new(call_id, request).map_err(|_| "InvalidStopRequest")
}

pub(crate) fn stop_preflight(session_id: &str, wait: Option<f64>) -> Value {
    let mut result = prepare_result(stop_plan(OFFLINE_CALL_ID, session_id, wait));
    // Keep the offline stop-wait response used by the preflight profile.
    if wait.is_some() {
        result.as_object_mut().expect("preflight result is an object").remove("session_id");
    }
    result
}

impl CueInput {
    pub(crate) fn cue(&self) -> OgfCue<'_> {
        OgfCue {
            session_id: &self.session_id, action: &self.action, emotion: &self.emotion,
            intensity: self.intensity, gaze: &self.gaze, message: self.message.as_deref(),
            ttl_ms: self.ttl_ms, wait_seconds: self.wait_seconds,
        }
    }

    pub(crate) fn preflight(&self) -> Result<Value, &'static str> {
        self.cue().validate()?;
        Ok(denied("OgfBridgeNotConfigured"))
    }
}
