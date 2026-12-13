//! DEV directory creation, file creation, move and source-patch plans.
use super::{ExchangeError, MAX_REPLY, PreparedCall, VERSION, encode_frame, lower_hex_id};
use crate::read_files::FullAccessRoots;
use serde_json::{Value, json};

pub enum FsRequest<'a> {
    CreateDirectory { path: &'a str },
    CreateFile { path: &'a str, content: &'a str },
    MoveFile { source: &'a str, destination: &'a str },
    SourcePatch {
        path: &'a str, old_text: &'a str, new_text: &'a str, expected_sha256: &'a str,
    },
}

enum SuccessProof {
    LocalEffect,
    Patch { bytes: usize, sha256: String },
}

pub struct FsPlan<'a> {
    message: PreparedCall<'a>,
    success: &'static str,
    proof: SuccessProof,
}

impl<'a> FsPlan<'a> {
    pub fn prepare(roots: &FullAccessRoots, call_id: &'a str, request: FsRequest<'_>)
        -> Result<Self, &'static str>
    {
        if !lower_hex_id(call_id, 32) {
            return Err("InvalidFileRequest");
        }
        let (action, success, arguments, proof) = match request {
            FsRequest::CreateDirectory { path } => {
                roots.check_create_target(path)?;
                ("create_directory", "CREATED_LOCAL_DEV", json!({"path":path}), SuccessProof::LocalEffect)
            }
            FsRequest::CreateFile { path, content } => {
                // A Rust str is already valid UTF-8. Count its encoded bytes.
                if content.len() > 65_536 {
                    return Err("InvalidCreateSize");
                }
                roots.check_create_target(path)?;
                ("create_file", "CREATED_LOCAL_DEV", json!({"path":path,"content":content}), SuccessProof::LocalEffect)
            }
            FsRequest::MoveFile { source, destination } => {
                roots.check_move_file(source, destination)?;
                ("move_file", "MOVED_LOCAL_DEV", json!({"source":source,"destination":destination}), SuccessProof::LocalEffect)
            }
            FsRequest::SourcePatch { path, old_text, new_text, expected_sha256 } => {
                let proof = roots.source_patch_proof(path, old_text, new_text, expected_sha256)?;
                return Self::encode_patch(call_id, json!({
                    "path":path, "old_text":old_text, "new_text":new_text, "expected_sha256":expected_sha256,
                }), proof);
            }
        };
        Self::encode(call_id, action, arguments, success, proof)
    }

    fn encode_patch(call_id: &'a str, arguments: Value, (changed, bytes, sha256): (bool, usize, String))
        -> Result<Self, &'static str>
    {
        let success = if changed { "REPLACED_LOCAL_DEV" } else { "UNCHANGED_LOCAL_DEV" };
        Self::encode(call_id, "request_source_patch_dev", arguments, success, SuccessProof::Patch { bytes, sha256 })
    }

    #[cfg(test)]
    pub(crate) fn prepare_patch_fixture(
        call_id: &'a str, path: &str, before: &str, old_text: &str, new_text: &str, expected_sha256: &str,
    ) -> Result<Self, &'static str> {
        use crate::read_files::{edit_preview::{patch_details, patch_parts_valid, source_path}, hex_digest};
        use sha2::{Digest, Sha256};

        if !lower_hex_id(call_id, 32) {
            return Err("InvalidFileRequest");
        }
        source_path(path)?;
        if !patch_parts_valid(old_text, new_text, expected_sha256) {
            return Err("PREVIEW_REJECTED");
        }
        if hex_digest(&Sha256::digest(before.as_bytes())) != expected_sha256 {
            return Err("STALE_SHA256");
        }
        let (preview, content) = patch_details(path, before, old_text, new_text, expected_sha256)?;
        let proof = (before != content, content.len(), preview["new_sha256"].as_str().unwrap().to_owned());
        Self::encode_patch(call_id, json!({
            "path":path, "old_text":old_text, "new_text":new_text, "expected_sha256":expected_sha256,
        }), proof)
    }

    fn encode(
        call_id: &'a str, action: &'static str, arguments: Value, success: &'static str,
        proof: SuccessProof,
    ) -> Result<Self, &'static str> {
        let frame = encode_frame(&json!({
            "v":VERSION, "action":action, "call_id":call_id, "arguments":arguments,
        }), MAX_REPLY).map_err(|_| "InvalidFileRequest")?;
        let message = PreparedCall { action, call_id, field: "call_id", original_id: call_id, frame };
        Ok(Self { message, success, proof })
    }

    /// Bytes are available for comparison. This type has no effect transport.
    pub fn frame(&self) -> &[u8] {
        &self.message.frame
    }

    pub fn finish(self, reply: Result<&[u8], ExchangeError>) -> Value {
        if let Err(ExchangeError::BeforeSend) = reply {
            return json!({"status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","auto_retry":false});
        }
        if let Some(result) = reply.ok().and_then(|frame| self.message.observe_reply(frame)) {
            let fields = result.len();
            let value = Value::Object(result);
            let valid = match value["status"].as_str() {
                Some(status) if status == self.success =>
                    match &self.proof {
                        SuccessProof::LocalEffect => fields == 2 && value["outcome"] == "VERIFIED_LOCAL_DEV",
                        SuccessProof::Patch { bytes, sha256 } =>
                            fields == 3 && value["bytes"].as_u64() == Some(*bytes as u64) && value["sha256"] == *sha256,
                    },
                Some("DENIED") =>
                    fields == 2 && value["outcome"] == "NOT_STARTED",
                Some("REJECTED") => value == json!({
                    "status":"REJECTED","outcome":"NOT_STARTED","error":"DevOperationFailed","retry_allowed":false,
                }),
                Some("ERROR") => value == json!({
                    "status":"ERROR","error":"ReviewUnavailable","write_outcome":"NOT_STARTED",
                    "auto_retry":false,"required_action":"REPORT_AND_WAIT",
                }),
                Some("TIMED_OUT") =>
                    fields == 7 && value["stage"] == "FILE_GUI",
                _ => false,
            };
            if valid {
                return value;
            }
        }
        json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
               "call_id":self.message.call_id,"auto_retry":false})
    }

    pub fn finish_live_submission(self, reply: Result<&[u8], ExchangeError>) -> Value {
        let mut result = self.finish(reply);
        result["auto_retry"] = json!(false);
        result
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_response_binds_proposed_digest_and_size_to_the_original_call() {
        use super::super::decode_frame;
        const CALL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const ACTION: &str = "request_source_patch_dev";
        let original = "1".repeat(64);
        let arguments = json!({
            "path":r"D:\Synthetic\sample.rs","old_text":"start","new_text":"\u{65e5}",
            "expected_sha256":original,
        });
        for (success, hash) in [("REPLACED_LOCAL_DEV", "2".repeat(64)), ("UNCHANGED_LOCAL_DEV", original.clone())] {
            let plan = || FsPlan::encode(CALL, ACTION, arguments.clone(), success,
                SuccessProof::Patch { bytes: 8, sha256: hash.clone() }).unwrap();
            assert_eq!(decode_frame(plan().frame(), MAX_REPLY).unwrap(), json!({
                "v":VERSION,"action":ACTION,"call_id":CALL,"arguments":arguments,
            }));
            let reply = |call_id, result| encode_frame(&json!({
                "v":VERSION,"action":ACTION,"call_id":call_id,"result":result,
            }), MAX_REPLY).unwrap();
            let verified = json!({"status":success,"bytes":8,"sha256":hash});
            assert_eq!(plan().finish(Ok(&reply(CALL, verified.clone()))), verified);
            for invalid in [
                reply(CALL, json!({"status":success,"bytes":7,"sha256":hash})),
                reply(CALL, json!({"status":success,"bytes":8,"sha256":"3".repeat(64)})),
                reply("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", verified.clone()),
            ] {
                let result = plan().finish(Ok(&invalid));
                assert_eq!(result["status"], "OUTCOME_UNKNOWN");
                assert_eq!(result["call_id"], CALL);
                assert_eq!(result["auto_retry"], false);
            }
        }
    }

    #[test]
    fn only_a_correlated_and_proven_file_outcome_is_accepted() {
        const CALL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let plan = || FsPlan {
            message: PreparedCall {
                action:"move_file", call_id:CALL, field:"call_id", original_id:CALL, frame:Vec::new(),
            },
            success:"MOVED_LOCAL_DEV",
            proof:SuccessProof::LocalEffect,
        };
        let reply = |action, call_id, result| encode_frame(&json!({
            "v":VERSION,"action":action,"call_id":call_id,"result":result,
        }), MAX_REPLY).unwrap();
        let timeout = |reason| json!({
            "status":"TIMED_OUT","stage":"FILE_GUI","reason":reason,"approval_state":"EXPIRED",
            "write_outcome":"NOT_STARTED","auto_retry":false,"required_action":"REPORT_AND_WAIT",
        });
        for valid in [
            json!({"status":"MOVED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"}),
            json!({"status":"DENIED","outcome":"NOT_STARTED"}),
            timeout("CLOSED"),
            timeout("EXPIRED"),
        ] {
            assert_eq!(plan().finish(Ok(&reply("move_file", CALL, valid.clone()))), valid);
        }
        let good = json!({"status":"MOVED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"});
        let mut no_proof = timeout("CLOSED");
        no_proof["write_outcome"] = json!("UNKNOWN");
        for invalid in [
            reply("create_directory", CALL, good.clone()),
            reply("move_file", OTHER, good),
            reply("move_file", CALL, json!({"status":"CREATED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"})),
            reply("move_file", CALL, json!({"status":"MOVED_LOCAL_DEV"})),
            reply("move_file", CALL, json!({"status":"DENIED","outcome":"UNKNOWN"})),
            reply("move_file", CALL, no_proof),
        ] {
            assert_eq!(plan().finish(Ok(&invalid)), json!({
                "status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed","call_id":CALL,"auto_retry":false,
            }));
        }
        assert_eq!(plan().finish(Err(ExchangeError::Unconfirmed))["status"], "OUTCOME_UNKNOWN");
        assert_eq!(plan().finish(Err(ExchangeError::BeforeSend))["status"], "UNAVAILABLE");
    }
}
