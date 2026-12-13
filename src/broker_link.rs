//! Ordering, deadlines and fail-closed decisions for a future native pipe adapter.
//! The backend supplies OS evidence. A fixture backend conveys no OS authority.
use crate::broker_wire::{ExchangeError, MAX_REPLY, Observation, PreparedCall,
    effect_plan::EffectPlan, fs_plan::FsPlan, text_review::{LiveTextPlan, SourcePlan}, window_action::WindowActionPlan};
use crate::windows_broker_pipe::{WindowsPipeBackend, verify_local_broker};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const CONNECT: Duration = Duration::from_secs(1);
const WRITE: Duration = Duration::from_secs(5);
const MAX_READ: Duration = Duration::from_secs(600);
const CHUNK: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerEvidence {
    pub sid: String,
    pub session: u32,
    pub authentication_id: (u32, i32),
    pub active: bool,
    pub unlocked: bool,
}

impl OwnerEvidence {
    pub(crate) fn eligible(&self) -> bool {
        self.active && self.unlocked && self.session != 0
            && self.sid.len() <= 184
            && !matches!(self.sid.as_str(), "S-1-5-18" | "S-1-5-19" | "S-1-5-20")
            && self.sid.strip_prefix("S-1-").is_some_and(|tail| {
                tail.split('-').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            })
    }

    pub(crate) fn pipe_name(&self) -> String {
        let digest = Sha256::digest(self.sid.as_bytes());
        let suffix = crate::read_files::hex_digest(&digest[..12]);
        format!(r"\\.\pipe\SoraCommanderNext-Broker-{}-{suffix}", self.session)
    }
}

#[derive(Debug)]
pub struct PeerEvidence {
    pub owner_sid: String,
    pub server_session: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeError {
    Unavailable,
    // The native adapter must retain any OS-referenced state if it returns this.
    CancellationPending,
}

/// Methods operate on one pinned connection. Temporary native I/O storage
/// remains owned by the adapter until Windows confirms completion.
pub trait DeadlineConnection {
    fn peer(&mut self, deadline: Instant) -> Result<PeerEvidence, PipeError>;
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<usize, PipeError>;
    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<usize, PipeError>;
}

/// The production adapter must obtain evidence locally from Windows and open
/// precisely the supplied local path. No native adapter is enabled here.
pub trait PipeBackend {
    type Connection: DeadlineConnection;

    fn now(&self) -> Instant;
    fn current_owner(&mut self, deadline: Instant) -> Result<OwnerEvidence, PipeError>;
    fn connect(&mut self, name: &str, deadline: Instant) -> Result<Self::Connection, PipeError>;
}

pub struct BrokerLink<B> {
    backend: B,
    owner: OwnerEvidence,
    reply_wait: Duration,
    quarantined: bool,
}

impl<B: PipeBackend> BrokerLink<B> {
    #[cfg(test)]
    pub(crate) fn transfer_fixture(&mut self, frame: &[u8]) -> Result<Vec<u8>, ExchangeError> {
        self.transfer(frame, None, || true)
    }

    pub fn pin(mut backend: B, reply_wait: Duration) -> Result<Self, PipeError> {
        if reply_wait.is_zero() || reply_wait > MAX_READ {
            return Err(PipeError::Unavailable);
        }
        let deadline = backend.now() + CONNECT;
        let owner = backend.current_owner(deadline)?;
        if !owner.eligible() || backend.now() >= deadline {
            return Err(PipeError::Unavailable);
        }
        Ok(Self { backend, owner, reply_wait, quarantined: false })
    }

    /// One observation uses one connection. Quarantine survives this call.
    pub fn observe(&mut self, call: PreparedCall<'_>) -> Observation {
        self.observe_if(call, || true)
    }

    /// Evaluate the caller's final admission immediately before a first write.
    pub fn observe_if(&mut self, call: PreparedCall<'_>, admit: impl FnOnce() -> bool) -> Observation {
        call.exchange_once(|frame| self.transfer(frame, None, admit))
    }

    fn observe_verified_if(
        &mut self, call: PreparedCall<'_>,
        verify: impl Fn(&mut B::Connection, Instant) -> Result<(), PipeError>,
        admit: impl FnOnce() -> bool,
    ) -> Observation {
        call.exchange_once(|frame| self.transfer(frame, Some(&verify), admit))
    }

    pub(crate) fn transfer_submission(
        &mut self,
        plan: &EffectPlan<'_>,
        verify: impl Fn(&mut B::Connection, Instant) -> Result<(), PipeError>,
        admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        if !plan.is_live_submission() {
            return Err(ExchangeError::BeforeSend);
        }
        self.transfer(plan.frame(), Some(&verify), admit)
    }

    pub(crate) fn transfer_text_submission(
        &mut self, plan: &LiveTextPlan,
        verify: impl Fn(&mut B::Connection, Instant) -> Result<(), PipeError>,
        admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer(plan.frame(), Some(&verify), admit)
    }

    fn transfer_window_action(
        &mut self, plan: &WindowActionPlan,
        verify: impl Fn(&mut B::Connection, Instant) -> Result<(), PipeError>,
        admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer(plan.frame(), Some(&verify), admit)
    }

    pub(crate) fn transfer_source_review(
        &mut self, plan: &SourcePlan,
        verify: impl Fn(&mut B::Connection, Instant) -> Result<(), PipeError>,
        admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        let verify = plan.is_effect().then_some(&verify as &dyn Fn(&mut B::Connection, Instant) -> Result<(), PipeError>);
        self.transfer(plan.frame(), verify, admit)
    }

    pub(crate) fn transfer_file_submission(
        &mut self, plan: &FsPlan<'_>,
        verify: impl Fn(&mut B::Connection, Instant) -> Result<(), PipeError>,
        admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer(plan.frame(), Some(&verify), admit)
    }

    fn refuse(&mut self, error: PipeError, attempted_write: bool) -> ExchangeError {
        if error == PipeError::CancellationPending {
            self.quarantined = true;
        }
        if attempted_write { ExchangeError::Unconfirmed } else { ExchangeError::BeforeSend }
    }

    fn verified_owner(&mut self, deadline: Instant) -> Result<(), PipeError> {
        if self.backend.now() >= deadline {
            return Err(PipeError::Unavailable);
        }
        let current = self.backend.current_owner(deadline)?;
        if current != self.owner || self.backend.now() >= deadline {
            return Err(PipeError::Unavailable);
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        frame: &[u8],
        verify: Option<&dyn Fn(&mut B::Connection, Instant) -> Result<(), PipeError>>,
        admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        if self.quarantined {
            return Err(ExchangeError::BeforeSend);
        }
        let connect_deadline = self.backend.now() + CONNECT;
        self.verified_owner(connect_deadline).map_err(|error| self.refuse(error, false))?;
        let mut conn = self.backend.connect(&self.owner.pipe_name(), connect_deadline)
            .map_err(|error| self.refuse(error, false))?;
        if self.backend.now() >= connect_deadline {
            return Err(ExchangeError::BeforeSend);
        }
        let peer = conn.peer(connect_deadline).map_err(|error| self.refuse(error, false))?;
        if peer.owner_sid != self.owner.sid || peer.server_session != self.owner.session {
            return Err(ExchangeError::BeforeSend);
        }
        if let Some(verify) = verify {
            verify(&mut conn, connect_deadline).map_err(|error| self.refuse(error, false))?;
        }
        self.verified_owner(connect_deadline).map_err(|error| self.refuse(error, false))?;

        // Reads retain their admission point. Defer effect admission and any
        // request-ID reservation to immediately before the first write.
        let mut admit = if verify.is_some() {
            Some(admit)
        } else {
            if !admit() || self.backend.now() >= connect_deadline {
                return Err(ExchangeError::BeforeSend);
            }
            None
        };
        let write_deadline = self.backend.now() + WRITE;
        let mut sent = 0;
        while sent < frame.len() {
            if self.backend.now() >= write_deadline {
                return Err(self.refuse(PipeError::Unavailable, sent != 0));
            }
            let bytes = &frame[sent..(sent + CHUNK).min(frame.len())];
            if let Some(admit) = admit.take() {
                if self.backend.now() >= connect_deadline || !admit() {
                    return Err(ExchangeError::BeforeSend);
                }
            }
            let count = conn.write(bytes, write_deadline).map_err(|error| self.refuse(error, true))?;
            if !(1..=bytes.len()).contains(&count) || self.backend.now() >= write_deadline {
                return Err(ExchangeError::Unconfirmed);
            }
            sent += count;
        }

        let deadline = self.backend.now() + self.reply_wait;
        let mut header = [0; 4];
        self.read_full(&mut conn, &mut header, deadline)?;
        let length = u32::from_le_bytes(header) as usize;
        if !(1..=MAX_REPLY).contains(&length) {
            return Err(ExchangeError::Unconfirmed);
        }
        let mut reply = vec![0; 4 + length];
        reply[..4].copy_from_slice(&header);
        self.read_full(&mut conn, &mut reply[4..], deadline)?;
        self.verified_owner(deadline).map_err(|error| self.refuse(error, true))?;
        Ok(reply)
    }

    fn read_full(
        &mut self, conn: &mut B::Connection, buffer: &mut [u8], deadline: Instant,
    ) -> Result<(), ExchangeError> {
        let mut read = 0;
        while read < buffer.len() {
            if self.backend.now() >= deadline {
                return Err(ExchangeError::Unconfirmed);
            }
            let end = (read + CHUNK).min(buffer.len());
            let count = conn.read(&mut buffer[read..end], deadline).map_err(|error| self.refuse(error, true))?;
            if !(1..=end - read).contains(&count) || self.backend.now() >= deadline {
                return Err(ExchangeError::Unconfirmed);
            }
            read += count;
        }
        Ok(())
    }
}

impl BrokerLink<WindowsPipeBackend> {
    /// Verify the Broker executable on the same connection before writing a T4 observation.
    pub fn observe_tunnel_if(&mut self, call: PreparedCall<'_>, admit: impl FnOnce() -> bool) -> Observation {
        self.observe_verified_if(call, verify_local_broker, admit)
    }

    pub fn window_action_if(&mut self, plan: &WindowActionPlan, admit: impl FnOnce() -> bool)
        -> Result<Vec<u8>, ExchangeError> {
        self.transfer_window_action(plan, verify_local_broker, admit)
    }

    /// Source review effects verify the Broker image. Status uses the pinned read path.
    pub fn source_review_if(
        &mut self, plan: &SourcePlan, admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer_source_review(plan, verify_local_broker, admit)
    }

    /// Submit a locally checked file plan once on the pinned Broker connection.
    pub fn submit_file_if(
        &mut self, plan: &FsPlan<'_>, admit: impl FnOnce() -> bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.transfer_file_submission(plan, verify_local_broker, admit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker_wire::{ReadCall, decode_frame, encode_frame, effect_plan::{CommandSubmit, EffectRequest}};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn tunnel_observation_checks_image_on_the_connected_pipe_before_any_write() {
        let fake = Fake::new();
        let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(65)).unwrap();
        let call = || PreparedCall::new(CALL, ReadCall::RequestStatus(ORIGINAL)).unwrap();
        let rejected = link.observe_verified_if(call(), |conn, _| {
            let state = conn.0.borrow();
            assert_eq!(state.connect_count, 1);
            assert!(state.sent.is_empty());
            Err(PipeError::Unavailable)
        }, || panic!("admission reached after refusal"));
        assert!(matches!(rejected, Observation::Unavailable));
        assert!(fake.0.borrow().sent.is_empty());
        let ordinary = link.observe_if(call(), || {
            assert_eq!(fake.0.borrow().connect_count, 2);
            assert!(fake.0.borrow().sent.is_empty());
            true
        });
        assert!(matches!(ordinary, Observation::Reply(_)));
        assert!(!fake.0.borrow().sent.is_empty());
    }

    const SID: &str = "S-1-5-21-100-200-300-1001";
    const CALL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ORIGINAL: &str = "11111111111111111111111111111111";

    struct State {
        now: Instant,
        owner: OwnerEvidence,
        peer_sid: String,
        peer_session: u32,
        change_at_peer: bool,
        peer_delay: Duration,
        read_delay: Duration,
        lock_after_response: bool,
        fail_write_after: Option<usize>,
        response: Vec<u8>,
        read_position: usize,
        sent: Vec<u8>,
        connect_count: usize,
        write_deadlines: Vec<Instant>,
        read_deadlines: Vec<Instant>,
    }

    #[derive(Clone)]
    struct Fake(Rc<RefCell<State>>);

    impl Fake {
        fn new() -> Self {
            let fake = Self(Rc::new(RefCell::new(State {
                now: Instant::now(),
                owner: OwnerEvidence {
                    sid: SID.into(), session: 7, authentication_id: (123, 0),
                    active: true, unlocked: true,
                },
                peer_sid: SID.into(), peer_session: 7,
                change_at_peer: false, peer_delay: Duration::ZERO, fail_write_after: None,
                read_delay: Duration::from_millis(1), lock_after_response: false,
                response: Vec::new(), read_position: 0, sent: Vec::new(), connect_count: 0,
                write_deadlines: Vec::new(), read_deadlines: Vec::new(),
            })));
            let body = format!(
                r#"{{"action":"request_status","call_id":"{CALL}","result":{{"request_id":"{ORIGINAL}","status":"UNKNOWN"}},"v":1}}"#
            );
            fake.0.borrow_mut().response = [(body.len() as u32).to_le_bytes().as_slice(), body.as_bytes()].concat();
            fake
        }
    }

    impl PipeBackend for Fake {
        type Connection = Self;

        fn now(&self) -> Instant {
            self.0.borrow().now
        }

        fn current_owner(&mut self, _deadline: Instant) -> Result<OwnerEvidence, PipeError> {
            Ok(self.0.borrow().owner.clone())
        }

        fn connect(&mut self, name: &str, _deadline: Instant) -> Result<Fake, PipeError> {
            let mut state = self.0.borrow_mut();
            let vectors: serde_json::Value = serde_json::from_str(
                include_str!("../tests/broker_link_vectors.json"),
            ).unwrap();
            assert_eq!(name, vectors["pipe_name"].as_str().unwrap());
            state.connect_count += 1;
            Ok(self.clone())
        }
    }

    impl DeadlineConnection for Fake {
        fn peer(&mut self, _deadline: Instant) -> Result<PeerEvidence, PipeError> {
            let mut state = self.0.borrow_mut();
            let delay = state.peer_delay;
            state.now += delay;
            if state.change_at_peer {
                state.owner.authentication_id.0 += 1;
            }
            Ok(PeerEvidence { owner_sid: state.peer_sid.clone(), server_session: state.peer_session })
        }

        fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<usize, PipeError> {
            let mut state = self.0.borrow_mut();
            state.write_deadlines.push(deadline);
            if state.fail_write_after.is_some_and(|limit| state.sent.len() >= limit) {
                return Err(PipeError::CancellationPending);
            }
            let count = bytes.len().min(3);
            state.sent.extend_from_slice(&bytes[..count]);
            state.now += Duration::from_millis(1);
            Ok(count)
        }

        fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> Result<usize, PipeError> {
            let mut state = self.0.borrow_mut();
            state.read_deadlines.push(deadline);
            let pos = state.read_position;
            let count = bytes.len().min(2).min(state.response.len() - pos);
            bytes[..count].copy_from_slice(&state.response[pos..pos + count]);
            state.read_position += count;
            let delay = state.read_delay;
            state.now += delay;
            if state.lock_after_response && state.read_position == state.response.len() {
                state.owner.unlocked = false;
            }
            Ok(count)
        }
    }

    fn request() -> PreparedCall<'static> {
        PreparedCall::new(CALL, ReadCall::RequestStatus(ORIGINAL)).unwrap()
    }

    fn submission() -> EffectPlan<'static> {
        EffectPlan::new(CALL, EffectRequest::CommandSubmit(CommandSubmit {
            executable: r"C:\fixture\command.exe", argv: &[], cwd: r"C:\fixture",
            timeout: 5.0, output_limit: 8192, background: true, request_id: ORIGINAL,
        })).unwrap()
    }

    #[test]
    fn file_transfer_sends_exact_patch_frames_once_and_checks_the_proof() {
        let path = r"D:\Synthetic\patch.rs";
        let before = "old\n";
        let expected = crate::read_files::hex_digest(&Sha256::digest(before));
        for (new_text, status, defect) in [
            ("new", "REPLACED_LOCAL_DEV", None),
            ("old", "UNCHANGED_LOCAL_DEV", None),
            ("new", "REPLACED_LOCAL_DEV", Some("bytes")),
            ("new", "REPLACED_LOCAL_DEV", Some("sha256")),
            ("new", "UNCHANGED_LOCAL_DEV", None),
        ] {
            let plan = FsPlan::prepare_patch_fixture(CALL, path, before, "old", new_text, &expected).unwrap();
            let frame = decode_frame(plan.frame(), MAX_REPLY).unwrap();
            assert_eq!(frame, json!({"v":1,"action":"request_source_patch_dev","call_id":CALL,
                "arguments":{"path":path,"old_text":"old","new_text":new_text,"expected_sha256":expected}}));
            let proposed = format!("{new_text}\n");
            let digest = crate::read_files::hex_digest(&Sha256::digest(&proposed));
            let mut result = json!({"status":status,"bytes":proposed.len(),"sha256":digest});
            if let Some(key) = defect {
                result[key] = if key == "bytes" { json!(0) } else { json!(&expected) };
            }
            let fake = Fake::new();
            fake.0.borrow_mut().response = encode_frame(&json!({"v":1,"action":frame["action"],"call_id":CALL,
                "result":result}), MAX_REPLY).unwrap();
            let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(270)).unwrap();
            let verified = std::cell::Cell::new(false);
            let response = link.transfer_file_submission(&plan, |_, _| {
                verified.set(true);
                Ok(())
            }, || {
                assert!(verified.get());
                true
            }).unwrap();
            assert_eq!(fake.0.borrow().connect_count, 1);
            assert_eq!(fake.0.borrow().sent, plan.frame());
            let observed = plan.finish_live_submission(Ok(&response));
            if defect.is_some() || (new_text == "new" && status == "UNCHANGED_LOCAL_DEV") {
                assert_eq!(observed, json!({"status":"OUTCOME_UNKNOWN","error":"BrokerReplyUnconfirmed",
                    "call_id":CALL,"auto_retry":false}));
            } else {
                result["auto_retry"] = json!(false);
                assert_eq!(observed, result);
            }
            assert_eq!(fake.0.borrow().connect_count, 1);
        }
    }

    #[test]
    fn command_binding_must_succeed_before_admission_and_first_write() {
        for binding in [Ok(()), Err(PipeError::Unavailable)] {
            let fake = Fake::new();
            fake.0.borrow_mut().response = encode_frame(&json!({"v":1,"action":"run_command","call_id":CALL,
                "result":{"status":"DENY","request_id":ORIGINAL}}), MAX_REPLY).unwrap();
            let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(2)).unwrap();
            let verified = std::cell::Cell::new(false);
            let admitted = std::cell::Cell::new(false);
            let plan = submission();
            let result = link.transfer_submission(&plan, |_, _| {
                verified.set(true);
                binding
            }, || {
                assert!(verified.get());
                admitted.set(true);
                true
            });
            assert!(verified.get());
            let state = fake.0.borrow();
            assert_eq!(state.connect_count, 1);
            if binding.is_ok() {
                assert!(admitted.get());
                assert_eq!(state.sent, plan.frame());
                assert_eq!(plan.finish(Ok(&result.unwrap()))["status"], "DENY");
            } else {
                assert!(!admitted.get());
                assert!(state.write_deadlines.is_empty());
                assert_eq!(plan.finish(Err(result.unwrap_err())), json!({
                    "status":"UNAVAILABLE","error":"ProtectedBrokerUnavailable","request_id":ORIGINAL
                }));
            }
        }
    }

    #[test]
    fn window_action_checks_broker_image_on_the_only_connection_before_admission() {
        use crate::broker_wire::window_action::{WindowAction, tests::args};
        for action in [WindowAction::Request, WindowAction::Status] {
            let arguments = if action == WindowAction::Request { args(ORIGINAL) } else { json!({"action_id":ORIGINAL}) };
            let plan = WindowActionPlan::new(action,CALL.into(),arguments.as_object().unwrap().clone()).unwrap();
            for valid in [true,false] {
                let fake = Fake::new();
                fake.0.borrow_mut().response = encode_frame(&json!({"v":1,"action":action.name(),"call_id":CALL,
                    "result":{"status":"PENDING","action_id":ORIGINAL,"auto_retry":false}}),MAX_REPLY).unwrap();
                let mut link = BrokerLink::pin(fake.clone(),Duration::from_secs(65)).unwrap();
                let verified = std::cell::Cell::new(false);
                let result = link.transfer_window_action(&plan,|_,_| {
                    assert_eq!(fake.0.borrow().connect_count,1);
                    assert!(fake.0.borrow().sent.is_empty());
                    assert!(!verified.replace(true));
                    if valid { Ok(()) } else { Err(PipeError::Unavailable) }
                },|| { assert!(valid && verified.get()); true });
                assert!(verified.get());
                assert_eq!(fake.0.borrow().connect_count,1);
                if valid { assert_eq!(plan.finish(&result.unwrap()).unwrap()["status"],"PENDING"); }
                else { assert_eq!(result,Err(ExchangeError::BeforeSend)); }
                assert_eq!(fake.0.borrow().sent.as_slice(),if valid {plan.frame()} else {&[]});
            }
        }
    }

    #[test]
    fn command_retains_peer_owner_and_deadline_checks_around_the_binding() {
        for case in ["sid", "session", "owner", "deadline"] {
            let fake = Fake::new();
            let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(2)).unwrap();
            if case == "sid" {
                fake.0.borrow_mut().peer_sid = "S-1-5-1".into();
            } else if case == "session" {
                fake.0.borrow_mut().peer_session += 1;
            }
            let result = link.transfer_submission(&submission(), |_, _| {
                match case {
                    "sid" | "session" => panic!("unverified peer reached executable binding"),
                    "owner" => fake.0.borrow_mut().owner.unlocked = false,
                    "deadline" => fake.0.borrow_mut().now += CONNECT,
                    _ => unreachable!(),
                }
                Ok(())
            }, || panic!("stale evidence reached admission"));
            assert_eq!(result, Err(ExchangeError::BeforeSend), "{case}");
            assert!(fake.0.borrow().write_deadlines.is_empty());
        }
    }

    #[test]
    fn command_attempt_begins_even_when_the_first_write_fails() {
        let fake = Fake::new();
        fake.0.borrow_mut().fail_write_after = Some(0);
        let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(2)).unwrap();
        let admitted = std::cell::Cell::new(false);
        let result = link.transfer_submission(&submission(), |_, _| Ok(()), || {
            admitted.set(true);
            true
        });
        assert!(admitted.get());
        assert_eq!(result, Err(ExchangeError::Unconfirmed));
        assert_eq!(fake.0.borrow().write_deadlines.len(), 1);
        assert!(fake.0.borrow().sent.is_empty());
        assert_eq!(link.transfer_submission(&submission(), |_, _| panic!("quarantined link bound"),
            || panic!("quarantined link admitted")), Err(ExchangeError::BeforeSend));
        assert_eq!(fake.0.borrow().connect_count, 1);
    }

    #[test]
    fn follows_python_name_and_transfers_once_with_phase_deadlines() {
        let fake = Fake::new();
        let expected = std::cell::RefCell::new(Vec::new());
        request().exchange_once(|frame| {
            expected.borrow_mut().extend_from_slice(frame);
            Err(ExchangeError::BeforeSend)
        });
        let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(150)).unwrap();
        assert!(matches!(link.observe(request()), Observation::Reply(_)));
        let state = fake.0.borrow();
        assert_eq!(state.connect_count, 1);
        assert_eq!(state.sent, *expected.borrow());
        assert!(state.write_deadlines.len() > 1 && state.read_deadlines.len() > 1);
        assert!(state.write_deadlines.windows(2).all(|pair| pair[0] == pair[1]));
        assert!(state.read_deadlines.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn refuses_mismatch_changes_and_expired_connection_before_write() {
        for mode in 0..4 {
            let fake = Fake::new();
            let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(150)).unwrap();
            match mode {
                0 => fake.0.borrow_mut().peer_sid = "S-1-5-32-544".into(),
                1 => fake.0.borrow_mut().peer_session += 1,
                2 => fake.0.borrow_mut().change_at_peer = true,
                _ => fake.0.borrow_mut().peer_delay = CONNECT,
            }
            assert_eq!(link.observe(request()), Observation::Unavailable, "case {mode}");
            assert!(fake.0.borrow().sent.is_empty());
            assert!(fake.0.borrow().write_deadlines.is_empty());
        }
    }

    #[test]
    fn refuses_a_cancelled_call_at_the_final_boundary() {
        let fake = Fake::new();
        let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(150)).unwrap();
        assert_eq!(link.observe_if(request(), || false), Observation::Unavailable);
        let state = fake.0.borrow();
        assert_eq!(state.connect_count, 1);
        assert!(state.write_deadlines.is_empty());
        assert!(state.sent.is_empty());
    }

    #[test]
    fn blocks_new_connections_after_unconfirmed_cancel() {
        let fake = Fake::new();
        fake.0.borrow_mut().fail_write_after = Some(3);
        let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(150)).unwrap();
        assert_eq!(link.observe(request()), Observation::OutcomeUnknown);
        assert_eq!(link.observe(request()), Observation::Unavailable);
        let state = fake.0.borrow();
        assert_eq!(state.connect_count, 1);
        assert_eq!(state.sent.len(), 3);
    }

    #[test]
    fn refuses_late_reply_or_owner_lock_after_send() {
        let waiting = Duration::from_secs(150);
        for late in [true, false] {
            let fake = Fake::new();
            if late {
                fake.0.borrow_mut().read_delay = waiting;
            } else {
                fake.0.borrow_mut().lock_after_response = true;
            }
            let mut link = BrokerLink::pin(fake.clone(), waiting).unwrap();
            assert_eq!(link.observe(request()), Observation::OutcomeUnknown);
            let state = fake.0.borrow();
            assert_eq!(state.connect_count, 1);
            assert!(!state.sent.is_empty());
            assert_eq!(state.read_position, if late { 2 } else { state.response.len() });
        }
    }

    #[test]
    fn malformed_frame_after_send_stays_unconfirmed() {
        let fake = Fake::new();
        fake.0.borrow_mut().response = vec![0xff; 8];
        let mut link = BrokerLink::pin(fake.clone(), Duration::from_secs(150)).unwrap();
        assert_eq!(link.observe(request()), Observation::OutcomeUnknown);
        assert_eq!(fake.0.borrow().read_position, 4);
        assert_eq!(fake.0.borrow().connect_count, 1);
    }
}
