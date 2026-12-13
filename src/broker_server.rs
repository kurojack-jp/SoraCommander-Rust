//! Library-only, identity-checked pipe for the Broker command service.
use crate::{
    broker_link::OwnerEvidence,
    broker_service::Request,
    broker_wire::MAX_REPLY,
};

#[cfg(windows)]
mod identity;
#[cfg(windows)]
mod io;
#[cfg(any(windows, test))]
mod session_events;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use session_events::{ReviewBinding, SessionError, SessionOperation, SessionSnapshot, SessionWatch};
#[cfg(windows)]
pub use windows::{BrokerServer, ServerError, ServerHealth};
#[cfg(windows)]
pub(crate) use windows::valid_pipe_name;

struct VerifiedClient;

impl VerifiedClient {
    fn matches_token(owner: &OwnerEvidence, sid: &str, session: u32, authentication_id: (u32, i32)) -> bool {
        sid == owner.sid && session == owner.session && authentication_id == owner.authentication_id
    }

    fn new(owner: &OwnerEvidence, evidence: OwnerEvidence) -> Option<Self> {
        (evidence.eligible() && Self::matches_token(owner, &evidence.sid, evidence.session, evidence.authentication_id))
            .then_some(Self)
    }
}

fn body_len(header: [u8; 4]) -> Option<usize> {
    let size = u32::from_le_bytes(header) as usize;
    (1..=MAX_REPLY).contains(&size).then_some(size)
}

fn decode_request(frame: &[u8]) -> Option<Request> {
    const REPLY_OVERHEAD: usize = br#"{"action":"","call_id":"00000000000000000000000000000000","result":{"error":"ActionNotAllowed","status":"DENIED"},"v":1}"#.len();
    let request = Request::parse(frame)?;
    // Broker actions are ASCII operation names. Bounding the name also bounds
    // the correlated reply independently of the size of the arguments.
    if !(1..=MAX_REPLY - REPLY_OVERHEAD).contains(&request.action.len())
        || !request.action.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return None;
    }
    Some(request)
}

#[cfg(test)]
mod tests;
