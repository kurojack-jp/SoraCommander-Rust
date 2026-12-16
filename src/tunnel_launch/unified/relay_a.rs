//! C3/A synthetic contract only: no Windows calls, process launches, I/O or receipt storage.
#![cfg(test)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    created: u64,
    logon: u64,
    session: u32,
    alive: bool,
}
impl Process {
    fn valid(self) -> bool { self.pid != 0 && self.created != 0 && self.logon != 0 && self.alive }
    fn same_logon(self, other: Self) -> bool { self.logon == other.logon && self.session == other.session }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId { volume: u64, id: u128 }
type Digest = [u8; 32];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileProof { id: FileId, digest: Digest }

#[derive(Clone, Copy)]
struct HeldImage {
    file: FileProof,
    trusted_digest: Digest,
    opened_before_start: bool,
    read_only_share: bool,
    protected_parents: bool,
    still_held: bool,
    sharing_conflict: bool,
}
impl HeldImage {
    fn valid(self) -> bool {
        self.opened_before_start && self.read_only_share && self.protected_parents
            && self.still_held && !self.sharing_conflict && self.file.digest == self.trusted_digest
            && self.file.id.id != 0
    }
}

#[derive(Clone, Copy)]
struct Job<'a> {
    key: u64, // In the real design, identity comes from a retained Job handle, not this number.
    private_no_breakaway: bool,
    complete: bool,
    members: &'a [Process],
}
impl Job<'_> {
    fn valid(self, key: u64) -> bool { self.key == key && self.private_no_breakaway && self.complete }
    fn pair(self, a: Process, b: Process) -> bool {
        a.pid != b.pid && self.members.len() == 2 && self.members.contains(&a)
            && self.members.contains(&b)
    }
}

#[derive(Clone, Copy)]
struct HostEvidence {
    host: Process,
    job_key: u64,
    bound_before_user_code: bool,
    image_event_before_user_code: bool,
    event_owner: Process,
    event_file: Option<FileProof>,
}
#[derive(Clone, Copy)]
struct Observation<'a> {
    generation: u64,
    endpoint: u64, // Models the same retained IPC endpoint; not an auth token.
    peer: Process, // OS-observed endpoint peer, not process identity supplied by a frame.
    peer_file: FileProof,
    job: Job<'a>,
    host: HostEvidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold { BadLaunch, R1, R2, Changed, Closed, Expired, Backpressure, Eof }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding { endpoint: u64, relay: Process, host: Process }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State { Awaiting, Offered(Binding), Open(Binding), Closed }

struct Gate {
    generation: u64,
    client: Process,
    host: Process,
    relay_job: u64,
    host_job: u64,
    relay_image: HeldImage,
    host_image: HeldImage,
    deadline: u64, // One absolute test clock deadline for admission, no extension for recheck.
    state: State,
}
impl Gate {
    fn new(launch: Launch, before_client_resume: Job<'_>) -> Result<Self, Hold> {
        let Launch {generation, client, host, relay_job, host_job, relay_image, host_image, deadline} = launch;
        if generation == 0 || deadline == 0 || !client.valid() || !host.valid()
            || !client.same_logon(host) || client.pid == host.pid || relay_job == 0 || host_job == 0
            || relay_job == host_job || !before_client_resume.valid(relay_job)
            || before_client_resume.members != [client] {
            return Err(Hold::BadLaunch);
        }
        if !relay_image.valid() || !host_image.valid() { return Err(Hold::R2); }
        Ok(Self { generation, client, host, relay_job, host_job, relay_image, host_image,
            deadline, state: State::Awaiting })
    }

    fn check(&self, o: Observation<'_>) -> Result<Binding, Hold> {
        if o.generation != self.generation || o.endpoint == 0 { return Err(Hold::Changed); }
        if !o.job.valid(self.relay_job) || !o.peer.valid() || !o.peer.same_logon(self.client)
            || o.peer.pid == self.host.pid || !o.job.pair(self.client, o.peer)
            || o.peer.created < self.client.created {
            return Err(Hold::R1);
        }
        if !self.relay_image.valid() || !self.host_image.valid() || o.peer_file != self.relay_image.file {
            return Err(Hold::R2);
        }
        if o.host.host != self.host || o.host.job_key != self.host_job || !o.host.bound_before_user_code
            || !o.host.image_event_before_user_code || o.host.event_owner != self.host
            || o.host.event_file != Some(self.host_image.file) {
            return Err(Hold::R2);
        }
        Ok(Binding { endpoint: o.endpoint, relay: o.peer, host: o.host.host })
    }

    fn offer(&mut self, now: u64, obs: Observation<'_>) -> Result<(), Hold> {
        if self.state == State::Closed { return Err(Hold::Closed); }
        if self.state != State::Awaiting { return self.refuse(Hold::Changed); }
        if now >= self.deadline { return self.refuse(Hold::Expired); }
        match self.check(obs) {
            Ok(binding) => { self.state = State::Offered(binding); Ok(()) }
            Err(reason) => self.refuse(reason),
        }
    }

    fn enable(&mut self, now: u64, obs: Observation<'_>) -> Result<(), Hold> {
        let old = match self.state {
            State::Offered(binding) => binding,
            State::Closed => return Err(Hold::Closed),
            _ => return self.refuse(Hold::Changed),
        };
        if now >= self.deadline { return self.refuse(Hold::Expired); }
        match self.check(obs) {
            Ok(binding) if old == binding => { self.state = State::Open(binding); Ok(()) }
            Ok(_) => self.refuse(Hold::Changed),
            Err(reason) => self.refuse(reason),
        }
    }

    fn recheck(&mut self, obs: Observation<'_>) -> Result<(), Hold> {
        let State::Open(old) = self.state else { return Err(Hold::Closed); };
        match self.check(obs) {
            Ok(binding) if old == binding => Ok(()),
            Ok(_) => self.refuse(Hold::Changed),
            Err(reason) => self.refuse(reason),
        }
    }

    fn permit(&self) -> bool { matches!(self.state, State::Open(_)) }
    fn close(&mut self) { self.state = State::Closed; }
    fn refuse<T>(&mut self, why: Hold) -> Result<T, Hold> { self.close(); Err(why) }
}

#[derive(Clone, Copy)]
struct Launch {
    generation: u64, client: Process, host: Process, relay_job: u64, host_job: u64,
    relay_image: HeldImage, host_image: HeldImage, deadline: u64,
}

// These bounded queues stand in for independent directions, not an implementation
// of process or IPC pumping. Taking data consumes it. Any loss closes both directions.
const MAX_PENDING: usize = 16;
#[derive(Clone, Copy)]
enum Direction { ToHost, ToClient }
struct Relay {
    gate: Gate,
    to_host: Vec<u8>,
    to_client: Vec<u8>,
    first: Option<(u64, bool)>,
}
impl Relay {
    fn new(gate: Gate) -> Self {
        Self { gate, to_host: Vec::new(), to_client: Vec::new(), first: None }
    }
    fn queue(&mut self, direction: Direction) -> &mut Vec<u8> {
        match direction { Direction::ToHost => &mut self.to_host, Direction::ToClient => &mut self.to_client }
    }
    fn push(&mut self, direction: Direction, bytes: &[u8]) -> Result<(), Hold> {
        if !self.gate.permit() { return Err(Hold::Closed); }
        if bytes.is_empty() { self.close(); return Err(Hold::Eof); }
        let q = self.queue(direction);
        if bytes.len() > MAX_PENDING - q.len() { self.close(); return Err(Hold::Backpressure); }
        q.extend_from_slice(bytes);
        Ok(())
    }
    fn take(&mut self, direction: Direction) -> Result<Vec<u8>, Hold> {
        if !self.gate.permit() { return Err(Hold::Closed); }
        Ok(std::mem::take(self.queue(direction)))
    }
    fn close(&mut self) { self.gate.close(); self.to_host.clear(); self.to_client.clear(); }
    fn observe(&mut self, o: Observation<'_>) -> Result<(), Hold> {
        let result = self.gate.recheck(o);
        if result.is_err() { self.close(); }
        result
    }
    // One trial request only. Neither transport traffic nor a second handoff
    // can authorize work or upgrade the eligibility captured on first handoff.
    fn handoff(&mut self, id: u64, physical_opt_in: bool) {
        if id != 0 && self.first.is_none() { self.first = Some((id, physical_opt_in && self.gate.permit())); }
    }
    fn can_offer_receipt(&self, id: u64, broker_owner_approved: bool, broker_terminal: bool) -> bool {
        self.gate.permit() && self.first == Some((id, true)) && broker_owner_approved && broker_terminal
    }
}

const CLIENT: Process = Process { pid: 11, created: 21, logon: 12, session: 3, alive: true };
const RELAY: Process = Process { pid: 12, created: 23, ..CLIENT };
const HOST: Process = Process { pid: 13, created: 22, ..CLIENT };
const CLIENT_ONLY: &[Process] = &[CLIENT];
const CLIENT_RELAY: &[Process] = &[CLIENT, RELAY];
const HOST_FILE: FileProof = FileProof { id: FileId { volume: 1, id: 11 }, digest: [5; 32] };
const RELAY_FILE: FileProof = FileProof { id: FileId { volume: 1, id: 12 }, digest: [6; 32] };
const fn image(file: FileProof) -> HeldImage {
    HeldImage { file, trusted_digest: file.digest, opened_before_start: true, read_only_share: true,
        protected_parents: true, still_held: true, sharing_conflict: false }
}
const LAUNCH: Launch = Launch { generation: 1, client: CLIENT, host: HOST, relay_job: 10, host_job: 20,
    relay_image: image(RELAY_FILE), host_image: image(HOST_FILE), deadline: 100 };
fn job(members: &[Process]) -> Job<'_> {
    Job { key: 10, private_no_breakaway: true, complete: true, members }
}
fn observation() -> Observation<'static> {
    Observation { generation: 1, endpoint: 50, peer: RELAY, peer_file: RELAY_FILE,
        job: job(CLIENT_RELAY), host: HostEvidence { host: HOST, job_key: 20,
            bound_before_user_code: true, image_event_before_user_code: true,
            event_owner: HOST, event_file: Some(HOST_FILE) } }
}
fn gate() -> Gate { Gate::new(LAUNCH, job(CLIENT_ONLY)).unwrap() }
fn open_relay() -> Relay {
    let mut g = gate();
    g.offer(1, observation()).unwrap();
    g.enable(2, observation()).unwrap();
    Relay::new(g)
}

#[test]
fn relay_a_requires_single_pre_resume_client_and_distinct_host_job() {
    for bad in [
        job(CLIENT_RELAY), Job { key: 100, ..job(CLIENT_ONLY) },
        Job { private_no_breakaway: false, ..job(CLIENT_ONLY) },
        Job { complete: false, ..job(CLIENT_ONLY) },
    ] {
        assert!(matches!(Gate::new(LAUNCH, bad), Err(Hold::BadLaunch)));
    }
    assert!(matches!(Gate::new(Launch { host_job: 10, ..LAUNCH }, job(CLIENT_ONLY)), Err(Hold::BadLaunch)));
}

#[test]
fn relay_a_r1_refuses_wrong_peer_and_incomplete_or_extra_members() {
    let base = observation();
    for bad in [
        Observation { peer: CLIENT, ..base },
        Observation { peer: Process { pid: 90, ..RELAY }, ..base },
        Observation { peer: Process { logon: 13, ..RELAY }, ..base },
        Observation { peer: Process { session: 4, ..RELAY }, ..base },
        Observation { peer: Process { alive: false, ..RELAY }, ..base },
        Observation { job: Job { complete: false, ..base.job }, ..base },
        Observation { job: Job { private_no_breakaway: false, ..base.job }, ..base },
        Observation { job: Job { key: 999, ..base.job }, ..base },
        Observation { job: job(&[CLIENT, RELAY, HOST]), ..base },
        Observation { job: job(&[CLIENT, HOST]), ..base },
        Observation { job: job(&[Process { alive: false, ..CLIENT }, RELAY]), ..base },
    ] {
        let mut g = gate();
        assert_eq!(g.offer(1, bad), Err(Hold::R1));
        assert_eq!(g.offer(2, base), Err(Hold::Closed));
    }
}

#[test]
fn relay_a_r1_rechecks_bound_endpoint_relay_creation_and_generation() {
    let base = observation();
    let replacement = Process { created: RELAY.created + 1, ..RELAY };
    let replaced_members = [CLIENT, replacement];
    for bad in [
        Observation { peer: replacement, job: job(&replaced_members), ..base },
        Observation { endpoint: 51, ..base },
        Observation { generation: 2, ..base },
    ] {
        let mut g = gate();
        g.offer(1, base).unwrap();
        assert!(!g.permit());
        assert_eq!(g.enable(2, bad), Err(Hold::Changed));
        assert_eq!(g.enable(3, base), Err(Hold::Closed));
    }
}

#[test]
fn relay_a_r2_prelaunch_refuses_writable_conflicting_or_untrusted_sources() {
    let hold = image(RELAY_FILE);
    for bad in [
        HeldImage { sharing_conflict: true, ..hold }, HeldImage { read_only_share: false, ..hold },
        HeldImage { protected_parents: false, ..hold }, HeldImage { still_held: false, ..hold },
        HeldImage { opened_before_start: false, ..hold }, HeldImage { trusted_digest: [8; 32], ..hold },
    ] {
        assert!(matches!(Gate::new(Launch { relay_image: bad, ..LAUNCH }, job(CLIENT_ONLY)), Err(Hold::R2)));
        assert!(matches!(Gate::new(Launch { host_image: bad, ..LAUNCH }, job(CLIENT_ONLY)), Err(Hold::R2)));
    }
}

#[test]
fn relay_a_r2_refuses_null_mismatched_or_late_image_evidence() {
    let base = observation();
    let host = base.host;
    let wrong_id = FileProof { id: RELAY_FILE.id, ..HOST_FILE };
    let wrong_volume = FileProof { id: FileId { volume: 2, ..HOST_FILE.id }, ..HOST_FILE };
    let wrong_hash = FileProof { digest: [7; 32], ..HOST_FILE };
    for bad in [
        HostEvidence { event_file: None, ..host },
        HostEvidence { event_file: Some(wrong_id), ..host },
        HostEvidence { event_file: Some(wrong_volume), ..host },
        HostEvidence { event_file: Some(wrong_hash), ..host },
        HostEvidence { event_owner: RELAY, ..host },
        HostEvidence { image_event_before_user_code: false, ..host },
        HostEvidence { bound_before_user_code: false, ..host },
        HostEvidence { job_key: 10, ..host },
    ] {
        assert_eq!(gate().offer(1, Observation { host: bad, ..base }), Err(Hold::R2));
    }
    let mut g = gate();
    g.offer(1, base).unwrap();
    assert_eq!(g.enable(2, Observation { peer_file: HOST_FILE, ..base }), Err(Hold::R2));
}

#[test]
fn relay_a_duplicate_offer_and_absolute_deadline_fail_closed() {
    let mut g = gate();
    assert_eq!(g.offer(100, observation()), Err(Hold::Expired));
    assert_eq!(g.offer(101, observation()), Err(Hold::Closed));
    let mut g = gate();
    g.offer(99, observation()).unwrap();
    assert_eq!(g.enable(100, observation()), Err(Hold::Expired));
    let mut g = gate();
    g.offer(1, observation()).unwrap();
    assert_eq!(g.offer(2, observation()), Err(Hold::Changed));
    assert_eq!(g.enable(3, observation()), Err(Hold::Closed));
}

#[test]
fn relay_a_transfers_opaque_bytes_once_in_both_directions() {
    let mut a = open_relay();
    a.push(Direction::ToHost, &[0xff, 0, 10, 9]).unwrap();
    a.push(Direction::ToClient, b"ok").unwrap();
    assert_eq!(a.take(Direction::ToHost), Ok(vec![0xff, 0, 10, 9]));
    assert_eq!(a.take(Direction::ToClient), Ok(b"ok".to_vec()));
    assert_eq!(a.take(Direction::ToHost), Ok(vec![]));
    assert_eq!(a.take(Direction::ToClient), Ok(vec![]));
}

#[test]
fn relay_a_eof_and_backpressure_drop_both_queues_without_reopening() {
    for fault in [&[][..], &[7; MAX_PENDING][..]] {
        let mut a = open_relay();
        a.push(Direction::ToHost, b"queued").unwrap();
        a.push(Direction::ToClient, b"queued").unwrap();
        assert_eq!(a.push(Direction::ToHost, fault),
            Err(if fault.is_empty() { Hold::Eof } else { Hold::Backpressure }));
        assert!(a.to_host.is_empty() && a.to_client.is_empty());
        assert_eq!(a.take(Direction::ToClient), Err(Hold::Closed));
        assert_eq!(a.gate.offer(3, observation()), Err(Hold::Closed));
    }
}

#[test]
fn relay_a_host_exit_change_or_unverified_first_handoff_cannot_yield_a_receipt() {
    let mut a = open_relay();
    a.handoff(51, false);
    a.handoff(51, true);
    a.handoff(52, true);
    assert!(!a.can_offer_receipt(51, true, true));
    assert!(!a.can_offer_receipt(52, true, true));

    let base = observation();
    for lost in [
        HostEvidence { host: Process { alive: false, ..HOST }, ..base.host },
        HostEvidence { host: Process { created: HOST.created + 1, ..HOST }, ..base.host },
    ] {
        let mut a = open_relay();
        a.handoff(53, true);
        assert!(!a.can_offer_receipt(53, true, false));
        assert!(!a.can_offer_receipt(53, false, true));
        assert!(a.can_offer_receipt(53, true, true));
        assert_eq!(a.observe(Observation { host: lost, ..base }), Err(Hold::R2));
        assert!(!a.can_offer_receipt(53, true, true));
        assert_eq!(a.observe(base), Err(Hold::Closed));
    }
}

use super::super::{End, ExpectedBroker, Hold as LaunchHold, Session, CLEANUP, supervise};
use std::time::Instant;
struct Stops {
    relay: Relay,
    events: Vec<&'static str>,
    client_job_stopped: bool,
    host_job_stopped: bool,
    broker_clean: bool,
    old_published: u8,
}
impl Session for Stops {
    fn cancelled(&self) -> bool { false }
    fn spawn_broker(&mut self) -> Result<ExpectedBroker, LaunchHold> { Ok(super::CHILD) }
    fn await_app(&mut self, _: Instant) -> Result<(), LaunchHold> { Ok(()) }
    fn verify(&mut self, _: ExpectedBroker, _: Instant) -> Result<(), LaunchHold> { Ok(()) }
    fn spawn_client(&mut self, _: ExpectedBroker) -> Result<(), LaunchHold> { Ok(()) }
    fn monitor(&mut self) -> Result<End, LaunchHold> { Ok(End::Interrupted) }
    fn close_broker_input(&mut self) {
        self.relay.close();
        assert!(!self.relay.can_offer_receipt(53, true, true));
        self.events.extend(["close eligibility", "broker EOF"]);
    }
    fn stop_client(&mut self, via_ctrl: bool) -> Result<(), LaunchHold> {
        assert!(via_ctrl && !self.relay.gate.permit());
        self.events.extend(["client relay Job", "Host Job"]);
        if self.client_job_stopped && self.host_job_stopped { Ok(()) } else { Err(CLEANUP) }
    }
    fn stopped(&mut self, _: Instant) -> Result<(), LaunchHold> {
        self.events.push("Broker exit and report");
        if self.broker_clean { Ok(()) } else { Err(CLEANUP) }
    }
}

#[test]
fn relay_a_supervisor_revokes_before_eof_and_requires_both_jobs_and_broker() {
    for (client_job_stopped, host_job_stopped, broker_clean) in
        [(true, true, true), (false, true, true), (true, false, true), (true, true, false)] {
        let mut s = Stops { relay: open_relay(), events: vec![], client_job_stopped,
            host_job_stopped, broker_clean, old_published: 1 };
        s.relay.handoff(53, true);
        s.relay.push(Direction::ToHost, &[3; MAX_PENDING]).unwrap();
        s.relay.push(Direction::ToClient, &[4; MAX_PENDING]).unwrap();
        assert!(s.relay.can_offer_receipt(53, true, true));
        let outcome = supervise(&mut s, &mut |_| {});
        if client_job_stopped && host_job_stopped && broker_clean { assert!(outcome.is_ok()); }
        else { assert_eq!(outcome.err().map(|h| h.0), Some(CLEANUP.0)); }
        assert_eq!(s.events, ["close eligibility", "broker EOF", "client relay Job", "Host Job", "Broker exit and report"]);
        assert_eq!(s.old_published, 1);
        assert!(s.relay.to_host.is_empty() && s.relay.to_client.is_empty());
    }
}
