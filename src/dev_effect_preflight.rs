//! Input handling and offline preparation for DEV write requests.
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};
use sora_commander_rust::{
    broker_wire::{
        ExchangeError,
        fs_plan::{FsPlan, FsRequest},
        text_review::{TextCreatePlan, TextEditPlan, TextEditPreparation},
    },
    interactive_input::InputEnvelope,
    read_files::FullAccessRoots,
};

const CALL_ID: &str = "00000000000000000000000000000000";
pub(crate) const DEV_TOOLS: &[&str] = &[
    "create_directory", "create_file", "move_file", "request_source_patch_dev", "send_input",
];
pub(crate) const TEXT_TOOLS: &[&str] = &[
    "request_text_create", "request_text_create_wait", "request_text_edit", "request_text_edit_wait",
];

fn default_wait() -> f64 { 50.0 }

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PathInput {
    pub(crate) path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContentInput {
    pub(crate) path: String,
    pub(crate) content: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveInput {
    pub(crate) source: String,
    pub(crate) destination: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchInput {
    pub(crate) path: String,
    pub(crate) old_text: String,
    pub(crate) new_text: String,
    pub(crate) expected_sha256: String,
}

pub(crate) enum FileInput {
    CreateDirectory(PathInput),
    CreateFile(ContentInput),
    MoveFile(MoveInput),
    SourcePatch(PatchInput),
}

impl FileInput {
    pub(crate) fn request(&self) -> FsRequest<'_> {
        match self {
            Self::CreateDirectory(input) => FsRequest::CreateDirectory { path: &input.path },
            Self::CreateFile(input) => FsRequest::CreateFile { path: &input.path, content: &input.content },
            Self::MoveFile(input) => FsRequest::MoveFile { source: &input.source, destination: &input.destination },
            Self::SourcePatch(input) => FsRequest::SourcePatch {
                path: &input.path, old_text: &input.old_text, new_text: &input.new_text,
                expected_sha256: &input.expected_sha256,
            },
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditInput {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) expected_sha256: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateWaitInput {
    pub(crate) path: String,
    pub(crate) content: String,
    #[serde(default = "default_wait")]
    #[schemars(range(min = 0, max = 90))]
    pub(crate) wait_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditWaitInput {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) expected_sha256: String,
    #[serde(default = "default_wait")]
    #[schemars(range(min = 0, max = 90))]
    pub(crate) wait_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveCreateInput {
    pub(crate) path: String,
    pub(crate) content: String,
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    pub(crate) request_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveEditInput {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) expected_sha256: String,
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    pub(crate) request_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveCreateWaitInput {
    pub(crate) path: String,
    pub(crate) content: String,
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    pub(crate) request_id: Option<String>,
    #[serde(default = "default_wait")]
    #[schemars(range(min = 0, max = 90))]
    pub(crate) wait_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveEditWaitInput {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) expected_sha256: String,
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    pub(crate) request_id: Option<String>,
    #[serde(default = "default_wait")]
    #[schemars(range(min = 0, max = 90))]
    pub(crate) wait_seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditRequestStatusInput {
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    pub(crate) request_id: String,
}

#[derive(Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceCreateInput {
    /// Exact source target inside the Broker's existing write scope.
    #[schemars(length(min = 1))]
    path: String,
    /// Complete proposed file contents, at most 16 KiB UTF-8.
    content: String,
    /// Lowercase SHA-256 of the complete proposed content.
    #[schemars(regex(pattern = "^[a-f0-9]{64}$"))]
    expected_new_sha256: String,
    /// Original correlation ID, with no approval or retry authority.
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    request_id: String,
}

#[derive(Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourcePatchInput {
    /// Exact source target inside the Broker's existing write scope.
    #[schemars(length(min = 1))]
    path: String,
    /// Nonempty exact text with one literal match, at most 16 KiB UTF-8.
    #[schemars(length(min = 1))]
    old_text: String,
    /// Exact replacement text, at most 16 KiB UTF-8.
    new_text: String,
    /// Lowercase SHA-256 of the inspected source.
    #[schemars(regex(pattern = "^[a-f0-9]{64}$"))]
    expected_sha256: String,
    /// Lowercase SHA-256 of the complete proposed content.
    #[schemars(regex(pattern = "^[a-f0-9]{64}$"))]
    expected_new_sha256: String,
    /// Original correlation ID, with no approval or retry authority.
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    request_id: String,
}

#[derive(Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceRequestIdInput {
    /// Original correlation ID, with no approval or retry authority.
    #[schemars(regex(pattern = "^[a-f0-9]{32}$"))]
    request_id: String,
}

#[derive(JsonSchema)]
#[schemars(transparent)]
pub(crate) struct SourceInput<T>(pub(crate) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for SourceInput<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self).map_err(|_| de::Error::custom("invalid source arguments"))
    }
}

pub(crate) struct LiveTextRequest {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) expected_sha256: Option<String>,
    pub(crate) request_id: Option<String>,
    pub(crate) wait_seconds: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendInput {
    pub(crate) session_id: String,
    pub(crate) input_text: String,
    pub(crate) input_id: String,
}

pub(crate) fn refused(reason: &'static str) -> Value {
    let status = if reason == "FullScopeRequired" { "DENY" } else { "ERROR" };
    json!({"status":status,"error":reason,"write_outcome":"NOT_STARTED","auto_retry":false})
}

pub(crate) fn filesystem(roots: Option<&FullAccessRoots>, request: FsRequest<'_>) -> Value {
    let Some(roots) = roots else { return refused("FullScopeRequired") };
    match FsPlan::prepare(roots, CALL_ID, request) {
        Ok(plan) => plan.finish(Err(ExchangeError::BeforeSend)),
        Err(reason) => refused(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_input_sharing_preserves_offline_preflight_reply() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let path = root.join(format!("b11b-file-preflight-{}", crate::broker_read::call_id().unwrap()));
        let input = FileInput::CreateDirectory(PathInput { path: path.to_str().unwrap().to_owned() });
        assert_eq!(filesystem(None, input.request()), json!({
            "status":"DENY","error":"FullScopeRequired","write_outcome":"NOT_STARTED","auto_retry":false,
        }));
        let roots = FullAccessRoots::from_paths(&[root.to_str().unwrap().to_owned()], &[]).unwrap();
        assert_eq!(filesystem(Some(&roots), input.request()), json!({
            "status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","auto_retry":false,
        }));
        assert!(!path.exists());
    }
}

pub(crate) fn text_create(
    roots: Option<&FullAccessRoots>, disposable: Option<&str>, path: &str, content: &str,
    wait: Option<f64>,
) -> Value {
    if wait.is_some_and(|seconds| !(0.0..=90.0).contains(&seconds)) {
        return refused("InvalidWaitSeconds");
    }
    let Some(roots) = roots else { return refused("FullScopeRequired") };
    let Some(disposable) = disposable else { return refused("DisposableRootUnavailable") };
    match TextCreatePlan::prepare(roots, disposable, CALL_ID, path, content) {
        Ok(plan) => plan.finish_for_wait(Err(ExchangeError::BeforeSend)).into_value(),
        Err(reason) => refused(reason),
    }
}

pub(crate) fn text_edit(
    roots: Option<&FullAccessRoots>, disposable: Option<&str>, path: &str, content: &str,
    expected_sha256: &str, wait: Option<f64>,
) -> Value {
    if wait.is_some_and(|seconds| !(0.0..=90.0).contains(&seconds)) {
        return refused("InvalidWaitSeconds");
    }
    let Some(roots) = roots else { return refused("FullScopeRequired") };
    let Some(disposable) = disposable else { return refused("DisposableRootUnavailable") };
    match TextEditPlan::prepare(roots, disposable, CALL_ID, path, content, expected_sha256) {
        Ok(TextEditPreparation::Unchanged { old_sha256 }) =>
            json!({"status":"UNCHANGED","old_sha256":old_sha256}),
        Ok(TextEditPreparation::Review(plan)) =>
            plan.finish_for_wait(Err(ExchangeError::BeforeSend)).into_value(),
        Err(reason) => refused(reason),
    }
}

pub(crate) fn input(request: &SendInput) -> Value {
    let numeric = InputEnvelope::check(&request.session_id, &request.input_id, &request.input_text)
        .and_then(|line| line.check_numeric());
    match numeric {
        Ok(()) => json!({"status":"DENY","error":"DevInteractiveOnly","retry_allowed":false}),
        Err(reason) => refused(reason),
    }
}
