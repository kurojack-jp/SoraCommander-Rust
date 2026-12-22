//! F1: pure, bounded command receipt format and lookup logic.
//! No file, clock, process, Broker or MCP access. A caller must separately
//! establish authorization and the provenance of any receipt before using this.
use serde::{Deserialize, Serialize};

pub const RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;
pub const MAX_RECORDS: usize = 256;
pub const MAX_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TIMESTAMP: u64 = 253_402_300_799;
pub(crate) const VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Outcome {
    Completed, Failed, OutputLimit, Timeout, Cancelled, OutputIncomplete,
    Denied, ReviewExpired, ReviewClosed, NotStarted, OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind { CommandRequest }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    version: u8,
    kind: Kind,
    request_id: String,
    outcome: Outcome,
    // Whole Unix seconds, UTC. A trusted clock is a later integration concern.
    observed_at_utc: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    InvalidFormat, InvalidId, InvalidClock, TooLarge, TooManyRecords,
    DuplicateId, ConflictingOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordResult { Inserted, AlreadyRecorded, NotRetained }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    // A match is evidence for that recorded outcome only, not retry permission.
    Found { outcome: Outcome, observed_at_utc: u64 },
    // Missing/expired records never establish that the request did not start.
    NotFound,
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Receipt {
    pub fn new(id: &str, outcome: Outcome, observed_at_utc: u64) -> Result<Self, Hold> {
        if !valid_id(id) { return Err(Hold::InvalidId); }
        if observed_at_utc > MAX_TIMESTAMP { return Err(Hold::InvalidClock); }
        Ok(Self { version: VERSION, kind: Kind::CommandRequest, request_id: id.into(),
            outcome, observed_at_utc })
    }

    pub(crate) fn outcome(&self) -> Outcome { self.outcome }
    pub(crate) fn observed_at_utc(&self) -> u64 { self.observed_at_utc }

    fn validate_at(&self, now_utc: u64) -> Result<(), Hold> {
        if self.version != VERSION { return Err(Hold::InvalidFormat); }
        if !valid_id(&self.request_id) { return Err(Hold::InvalidId); }
        if self.observed_at_utc > now_utc { return Err(Hold::InvalidClock); }
        Ok(())
    }

}

/// Shared, bounded snapshot envelope. The row type fixes the on-disk kind and keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipts<R = Receipt> {
    records: Vec<R>,
}

impl<R> Default for Receipts<R> {
    fn default() -> Self { Self { records: Vec::new() } }
}

pub(crate) trait ReceiptRow: Clone + Serialize + serde::de::DeserializeOwned {
    fn validate_wire_shape(_bytes: &[u8]) -> Result<(), Hold> { Ok(()) }
    fn id(&self) -> &str;
    fn timestamp(&self) -> u64;
    fn validate_at(&self, now_utc: u64) -> Result<(), Hold>;
    fn same_result(&self, other: &Self) -> bool;
}

impl ReceiptRow for Receipt {
    fn id(&self) -> &str { &self.request_id }
    fn timestamp(&self) -> u64 { self.observed_at_utc }
    fn validate_at(&self, now_utc: u64) -> Result<(), Hold> { Receipt::validate_at(self, now_utc) }
    fn same_result(&self, other: &Self) -> bool { self.outcome == other.outcome }
}

#[allow(private_bounds)] // The public command API below remains concrete.
impl<R: ReceiptRow> Receipts<R> {
    fn validate_at(&self, now_utc: u64) -> Result<(), Hold> {
        if now_utc > MAX_TIMESTAMP { return Err(Hold::InvalidClock); }
        if self.records.len() > MAX_RECORDS { return Err(Hold::TooManyRecords); }
        let mut seen = std::collections::BTreeSet::new();
        for row in &self.records {
            row.validate_at(now_utc)?;
            if !seen.insert(row.id()) { return Err(Hold::DuplicateId); }
        }
        Ok(())
    }

    pub(crate) fn decode_rows(bytes: &[u8], now_utc: u64) -> Result<Self, Hold> {
        if bytes.len() > MAX_BYTES { return Err(Hold::TooLarge); }
        R::validate_wire_shape(bytes)?;
        let value: Self = serde_json::from_slice(bytes).map_err(|_| Hold::InvalidFormat)?;
        value.validate_at(now_utc)?;
        Ok(value)
    }

    pub(crate) fn encode_rows(&self, now_utc: u64) -> Result<Vec<u8>, Hold> {
        self.validate_at(now_utc)?;
        let bytes = serde_json::to_vec(self).map_err(|_| Hold::InvalidFormat)?;
        if bytes.len() > MAX_BYTES { return Err(Hold::TooLarge); }
        Ok(bytes)
    }

    pub(crate) fn find_row(&self, original_id: &str, now_utc: u64) -> Result<Option<&R>, Hold> {
        if !valid_id(original_id) { return Err(Hold::InvalidId); }
        self.validate_at(now_utc)?;
        // Validation above rejects all future timestamps.
        Ok(self.records.iter().find(|row| row.id() == original_id
            && now_utc - row.timestamp() < RETENTION_SECONDS))
    }

    pub(crate) fn insert_row(&mut self, row: R, now_utc: u64) -> Result<RecordResult, Hold> {
        self.validate_at(now_utc)?;
        row.validate_at(now_utc)?;
        if let Some(old) = self.records.iter().find(|old| old.id() == row.id()) {
            return if old.same_result(&row) { Ok(RecordResult::AlreadyRecorded) }
                else { Err(Hold::ConflictingOutcome) };
        }
        if now_utc - row.timestamp() >= RETENTION_SECONDS { return Ok(RecordResult::NotRetained); }

        let mut next = self.clone();
        next.records.retain(|old| now_utc - old.timestamp() < RETENTION_SECONDS);
        let id = row.id().to_owned();
        next.records.push(row);
        // Oldest observation first; ties break by ID for deterministic pruning.
        next.records.sort_unstable_by(|a,b| a.timestamp().cmp(&b.timestamp())
            .then_with(|| a.id().cmp(b.id())));
        if next.records.len() > MAX_RECORDS { next.records.remove(0); }
        while !next.records.is_empty() && next.encode_rows(now_utc) == Err(Hold::TooLarge) {
            next.records.remove(0);
        }
        next.encode_rows(now_utc)?; // Fail closed before replacing the prior snapshot.
        if !next.records.iter().any(|row| row.id() == id) {
            return Ok(RecordResult::NotRetained);
        }
        *self = next;
        Ok(RecordResult::Inserted)
    }
}

impl Receipts {
    pub fn from_bytes(bytes: &[u8], now_utc: u64) -> Result<Self, Hold> { Self::decode_rows(bytes, now_utc) }

    /// Serialize to bytes only. The caller owns any file I/O and its gates.
    pub fn to_bytes(&self, now_utc: u64) -> Result<Vec<u8>, Hold> { self.encode_rows(now_utc) }

    pub fn lookup(&self, original_id: &str, now_utc: u64) -> Result<Lookup, Hold> {
        Ok(self.find_row(original_id, now_utc)?.map_or(Lookup::NotFound, |row| Lookup::Found {
            outcome: row.outcome, observed_at_utc: row.observed_at_utc,
        }))
    }

    pub fn record(&mut self, row: Receipt, now_utc: u64) -> Result<RecordResult, Hold> {
        self.insert_row(row, now_utc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 1_795_000_000;
    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn command_receipts_round_trip_preserves_only_exact_outcomes_after_restart() {
        for outcome in [Outcome::Completed, Outcome::Failed, Outcome::Denied, Outcome::ReviewExpired,
            Outcome::ReviewClosed, Outcome::Timeout, Outcome::Cancelled, Outcome::OutputLimit,
            Outcome::OutputIncomplete, Outcome::NotStarted, Outcome::OutcomeUnknown]
        {
            let mut before = Receipts::default();
            assert_eq!(before.record(Receipt::new(ID,outcome,START).unwrap(),START), Ok(RecordResult::Inserted));
            let bytes = before.to_bytes(START).unwrap();
            let restored = Receipts::from_bytes(&bytes,START+1).unwrap();
            assert_eq!(restored.lookup(ID,START+1), Ok(Lookup::Found{outcome,observed_at_utc:START}));
            assert_eq!(restored.lookup(OTHER,START+1), Ok(Lookup::NotFound));
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["records"][0].as_object().unwrap().len(),5);
        }
    }

    #[test]
    fn command_receipts_missing_or_unpublished_snapshot_is_never_not_started() {
        let published = Receipts::default();
        let mut staged = published.clone();
        staged.record(Receipt::new(ID,Outcome::Completed,START).unwrap(),START).unwrap();
        let old = Receipts::from_bytes(&published.to_bytes(START).unwrap(),START+1).unwrap();
        assert_eq!(old.lookup(ID,START+1), Ok(Lookup::NotFound));
        assert_eq!(staged.lookup(ID,START+1), Ok(Lookup::Found{
            outcome:Outcome::Completed,observed_at_utc:START}));
    }

    #[test]
    fn command_receipts_duplicate_never_extends_retention_or_changes_outcome() {
        let mut records = Receipts::default();
        records.record(Receipt::new(ID,Outcome::Denied,START).unwrap(),START).unwrap();
        let copy = records.clone();
        let later = START + RETENTION_SECONDS - 1;
        assert_eq!(records.record(Receipt::new(ID,Outcome::Denied,later).unwrap(),later),
            Ok(RecordResult::AlreadyRecorded));
        assert_eq!(records.record(Receipt::new(ID,Outcome::Completed,later).unwrap(),later),
            Err(Hold::ConflictingOutcome));
        assert_eq!(records, copy);
        assert_eq!(records.lookup(ID,later+1), Ok(Lookup::NotFound));
        assert_eq!(records.record(Receipt::new(OTHER,Outcome::Failed,START).unwrap(),later+1),
            Ok(RecordResult::NotRetained));
    }

    #[test]
    fn command_receipts_bad_clock_and_id_are_rejected() {
        let mut records = Receipts::default();
        let row = Receipt::new(ID,Outcome::Completed,START).unwrap();
        assert_eq!(records.record(row.clone(),START-1),Err(Hold::InvalidClock));
        records.record(row,START).unwrap();
        assert_eq!(records.lookup(ID,START-1),Err(Hold::InvalidClock));
        assert_eq!(records.lookup("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",START),Err(Hold::InvalidId));
        assert_eq!(Receipt::new(ID,Outcome::Completed,MAX_TIMESTAMP+1),Err(Hold::InvalidClock));
    }

    #[test]
    fn command_receipts_refuses_leaky_extra_fields_bad_status_and_duplicate_keys() {
        let row = r#"{"version":1,"kind":"command_request","request_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","outcome":"COMPLETED","observed_at_utc":1795000000}"#;
        for invalid in [row.replace("COMPLETED","RUNNING"),row.replace("COMPLETED","TERMINAL"),
            row.replace("COMPLETED","RESOLVED"),
            row.replace("\"version\":1","\"version\":1,\"version\":1"),
            row.replace("\"version\":1","\"version\":1,\"stdout\":\"secret\"")]
        {
            let raw = format!("{{\"records\":[{invalid}]}}");
            assert_eq!(Receipts::from_bytes(raw.as_bytes(),START),Err(Hold::InvalidFormat));
        }
        let duplicate = format!("{{\"records\":[{row},{row}]}}");
        assert_eq!(Receipts::from_bytes(duplicate.as_bytes(),START),Err(Hold::DuplicateId));
        let oversized = vec![b' ';MAX_BYTES+1];
        assert_eq!(Receipts::from_bytes(&oversized,START),Err(Hold::TooLarge));
    }

    #[test]
    fn command_receipts_capacity_evicts_oldest_without_treating_it_as_not_started() {
        let mut records = Receipts::default();
        for i in 0..=MAX_RECORDS {
            let id = format!("{i:032x}");
            records.record(Receipt::new(&id,Outcome::Failed,START+i as u64).unwrap(),START+i as u64)
                .unwrap();
        }
        let now = START + MAX_RECORDS as u64;
        assert_eq!(records.records.len(),MAX_RECORDS);
        assert_eq!(records.lookup(&format!("{:032x}",0),now),Ok(Lookup::NotFound));
        let mut oversized = records.clone();
        oversized.records.push(Receipt::new(ID,Outcome::Failed,now).unwrap());
        let encoded = serde_json::to_vec(&oversized).unwrap();
        assert_eq!(Receipts::from_bytes(&encoded,now),Err(Hold::TooManyRecords));
        assert!(records.to_bytes(now).unwrap().len() <= MAX_BYTES);
    }
}

// F2: a local persistence boundary. No production caller. The F3 disclosure
// gate and the synthetic trial do not enable production writes. Not a replay
// ledger. In particular, a missing snapshot or row never proves non-execution.
#[cfg(windows)]
#[allow(dead_code)] // Also hosts synthetic and off-line viewer code.
mod storage {
    pub(crate) mod live { include!("command_receipt_live.rs"); }
    use super::*;
    use crate::owner_storage::{OwnerLease, PrivateDirectory, PrivateFileError};
    use std::{io::Read, path::Path, sync::mpsc::{self, Receiver, SyncSender, TrySendError}};

    mod viewer { include!("command_receipt_viewer.rs"); }

    #[cfg(test)]
    pub(crate) mod synthetic { include!("command_receipt_synthetic.rs"); }

    #[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
    pub(super) fn run_trial(persisted: bool) -> bool { viewer::run_trial(persisted) }

    const LEAF: &str = "command-receipts-v1.json";
    const QUEUE: usize = 32;

    #[derive(Debug, PartialEq, Eq)]
    enum StoreError {
        Format(Hold),
        Storage(PrivateFileError),
    }

    impl From<Hold> for StoreError {
        fn from(error: Hold) -> Self { Self::Format(error) }
    }

    impl From<PrivateFileError> for StoreError {
        fn from(error: PrivateFileError) -> Self { Self::Storage(error) }
    }

    trait Snapshot {
        fn read_published(&self) -> Result<Option<Vec<u8>>,StoreError>;
        fn publish(&mut self, bytes: &[u8]) -> Result<(),StoreError>;
    }

    struct NativeSnapshot<'a> {
        directory: PrivateDirectory,
        leaf: &'static str,
        // The caller must hold the corresponding exclusive Owner lease for
        // the full read/modify/publish transaction. Opening never creates.
        _lease: &'a OwnerLease,
    }

    impl<'a> NativeSnapshot<'a> {
        fn open(path: &Path, lease: &'a OwnerLease) -> Result<Self,StoreError> {
            Self::open_leaf(path, lease, LEAF)
        }

        fn open_leaf(path: &Path, lease: &'a OwnerLease, leaf: &'static str) -> Result<Self,StoreError> {
            Ok(Self { directory: PrivateDirectory::open(path)?, leaf, _lease: lease })
        }
    }

    impl Snapshot for NativeSnapshot<'_> {
        fn read_published(&self) -> Result<Option<Vec<u8>>,StoreError> {
            let Some(file) = self.directory.read(self.leaf)? else { return Ok(None); };
            let mut bytes = Vec::new();
            file.take((MAX_BYTES+1) as u64).read_to_end(&mut bytes)
                .map_err(PrivateFileError::from)?;
            if bytes.len() > MAX_BYTES { return Err(Hold::TooLarge.into()); }
            Ok(Some(bytes))
        }

        fn publish(&mut self, bytes: &[u8]) -> Result<(),StoreError> {
            if bytes.len() > MAX_BYTES { return Err(Hold::TooLarge.into()); }
            // Existing Owner storage stages in the pinned directory, flushes,
            // verifies the leaf, and publishes by same-directory atomic rename.
            Ok(self.directory.replace(self.leaf,bytes)?)
        }
    }

    fn load(store: &impl Snapshot, now_utc: u64) -> Result<Receipts,StoreError> {
        match store.read_published()? {
            Some(bytes) => Ok(Receipts::from_bytes(&bytes,now_utc)?),
            None => Ok(Receipts::default()),
        }
    }

    fn recover(store: &impl Snapshot, id: &str, now_utc: u64) -> Result<Lookup,StoreError> {
        if !valid_id(id) { return Err(Hold::InvalidId.into()); }
        Ok(load(store,now_utc)?.lookup(id,now_utc)?)
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Offer { Queued, Full, Closed }

    fn queue() -> (SyncSender<Receipt>,Receiver<Receipt>) { mpsc::sync_channel(QUEUE) }

    fn offer(tx: &SyncSender<Receipt>, receipt: Receipt) -> Offer {
        match tx.try_send(receipt) {
            Ok(()) => Offer::Queued,
            Err(TrySendError::Full(_)) => Offer::Full,
            Err(TrySendError::Disconnected(_)) => Offer::Closed,
        }
    }


    // Internal F3 policy. Only the separate synthetic trial can reach it.
    // Unknown observations are represented by None. They never grant access.
    struct Presence {
        owner: crate::broker_link::OwnerEvidence,
        local_interactive_desktop: Option<bool>,
        elevated: Option<bool>,
        broker_present: Option<bool>,
        viewer_foreground: Option<bool>,
        capture_excluded: Option<bool>,
        private_output_only: Option<bool>,
        outside_job: Option<bool>,
    }

    impl Presence {
        fn eligible(&self, owner: &crate::broker_link::OwnerEvidence) -> bool {
            self.owner == *owner && self.owner.eligible()
                && self.local_interactive_desktop == Some(true) && self.elevated == Some(false)
                && self.broker_present == Some(false) && self.viewer_foreground == Some(true)
                && self.capture_excluded == Some(true) && self.private_output_only == Some(true)
                && self.outside_job == Some(true)
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum InputOrigin { Hardware, Injected, Unknown }

    #[derive(Debug, PartialEq, Eq)]
    enum ViewerResult { Hidden, Visible }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum DisplayReceipt { Result(Lookup), Hold }

    // A controller only opens a receipt after the local reveal gesture. It
    // never returns a receipt to its caller; only the in-window paint callback
    // may consume the fixed status/time. The native adapter must keep the same
    // lease and window through both observations and while visible.
    fn reveal_to_viewer(
        owner: &crate::broker_link::OwnerEvidence, id: &str, origin: InputOrigin,
        mut observe: impl FnMut() -> Option<Presence>,
        lookup: impl FnOnce(&str) -> Result<Lookup,StoreError>,
        paint: impl FnOnce(DisplayReceipt),
    ) -> ViewerResult {
        if origin != InputOrigin::Hardware || !valid_id(id) ||
            !observe().is_some_and(|presence| presence.eligible(owner))
        {
            return ViewerResult::Hidden;
        }
        let receipt = match lookup(id) {
            Ok(receipt) => DisplayReceipt::Result(receipt),
            Err(_) => DisplayReceipt::Hold, // Never disclose error details or a path.
        };
        if !observe().is_some_and(|presence| presence.eligible(owner)) {
            return ViewerResult::Hidden;
        }
        paint(receipt);
        ViewerResult::Visible
    }
    // Called off the command execution path. Consumes at most one bounded
    // batch; no retries on storage/format error and no waiting for more work.
    // A consumed batch with Err is expressly not a confirmed save.
    fn drain(store: &mut impl Snapshot, queue: &Receiver<Receipt>, now_utc: u64)
        -> Result<usize,StoreError>
    {
        publish_batch(store,queue.try_iter().take(QUEUE),now_utc)
    }

    fn publish_batch(store:&mut impl Snapshot,rows:impl Iterator<Item=Receipt>,now_utc:u64)
        -> Result<usize,StoreError>
    {
        let mut rows = rows.peekable();
        if rows.peek().is_none() { return Ok(0); }
        let mut receipts = load(store,now_utc)?;
        let mut inserted = 0;
        for row in rows {
            if receipts.record(row,now_utc)? == RecordResult::Inserted { inserted += 1; }
        }
        if inserted > 0 { store.publish(&receipts.to_bytes(now_utc)?)?; }
        Ok(inserted)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::Cell;
        const NOW: u64 = 1_795_000_000;
        const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        #[derive(Default)]
        struct Fake {
            bytes: Option<Vec<u8>>,
            writes: usize,
            reads: Cell<usize>,
            fail: Option<PrivateFileError>,
        }

        impl Snapshot for Fake {
            fn read_published(&self) -> Result<Option<Vec<u8>>,StoreError> {
                self.reads.set(self.reads.get()+1);
                Ok(self.bytes.clone())
            }
            fn publish(&mut self, bytes: &[u8]) -> Result<(),StoreError> {
                self.writes += 1;
                if let Some(error) = self.fail { return Err(error.into()); }
                self.bytes=Some(bytes.to_vec());
                Ok(())
            }
        }

        fn row(id: &str, outcome: Outcome) -> Receipt { Receipt::new(id,outcome,NOW).unwrap() }

        fn viewer_owner() -> crate::broker_link::OwnerEvidence {
            crate::broker_link::OwnerEvidence { sid:"S-1-5-21-100-200-300-1001".into(),
                session:4,authentication_id:(123,0),active:true,unlocked:true }
        }

        fn viewer_presence() -> Presence {
            Presence { owner:viewer_owner(), local_interactive_desktop:Some(true),
                elevated:Some(false), broker_present:Some(false), viewer_foreground:Some(true),
                capture_excluded:Some(true), private_output_only:Some(true), outside_job:Some(true) }
        }

        #[test]
        fn command_receipts_viewer_refuses_before_lookup_when_evidence_is_missing() {
            for case in 0..16 {
                let origin=match case { 0=>InputOrigin::Injected,1=>InputOrigin::Unknown,_=>InputOrigin::Hardware };
                let id=if case==2 {"not an id"} else {ID};
                let result=reveal_to_viewer(&viewer_owner(),id,origin,|| {
                    let mut state=viewer_presence();
                    match case {
                        3=>state.owner.sid.push('2'),
                        4=>state.owner.session+=1,
                        5=>state.owner.authentication_id.0+=1,
                        6=>state.owner.unlocked=false,
                        7=>state.local_interactive_desktop=Some(false),
                        8=>state.elevated=Some(true),
                        9=>state.broker_present=Some(true),
                        10=>state.viewer_foreground=Some(false),
                        11=>state.capture_excluded=None,
                        12=>state.private_output_only=Some(false),
                        13=>return None,
                        14=>state.outside_job=Some(false),
                        15=>state.outside_job=None,
                        _=>panic!("invalid gesture or ID must not reach observation"),
                    }
                    Some(state)
                }, |_| panic!("no read"), |_| panic!("no paint"));
                assert_eq!(result,ViewerResult::Hidden,"case {case}");
            }
        }

        #[test]
        fn command_receipts_viewer_rechecks_before_rendering_one_fixed_result() {
            for lost in [false,true] {
                let count=Cell::new(0);
                let mut store=Fake::default();
                let (tx,rx)=queue();
                assert_eq!(offer(&tx,row(ID,Outcome::OutcomeUnknown)),Offer::Queued);
                assert_eq!(offer(&tx,row(OTHER,Outcome::Completed)),Offer::Queued);
                assert_eq!(drain(&mut store,&rx,NOW),Ok(2));
                let painted=Cell::new(None);
                let result=reveal_to_viewer(&viewer_owner(),ID,InputOrigin::Hardware,|| {
                    let mut state=viewer_presence();
                    state.owner.unlocked=!(lost && count.get()==1);
                    count.set(count.get()+1);
                    Some(state)
                },|id| recover(&store,id,NOW+1),|receipt| painted.set(Some(receipt)));
                assert_eq!(count.get(),2);
                assert_eq!(store.reads.get(),2);
                if lost {
                    assert_eq!(result,ViewerResult::Hidden);
                    assert_eq!(painted.get(),None);
                } else {
                    assert_eq!(result,ViewerResult::Visible);
                    assert_eq!(painted.get(),Some(DisplayReceipt::Result(Lookup::Found{
                        outcome:Outcome::OutcomeUnknown,observed_at_utc:NOW})));
                }
            }
        }

        #[test]
        fn command_receipts_viewer_only_shows_generic_hold_after_rechecking_presence() {
            for loss in [false,true] {
                let count=Cell::new(0);
                let painted=Cell::new(None);
                let result=reveal_to_viewer(&viewer_owner(),ID,InputOrigin::Hardware,|| {
                    let mut state=viewer_presence();
                    state.viewer_foreground=Some(!(loss && count.get()==1));
                    count.set(count.get()+1);
                    Some(state)
                },|id| recover(&Fake { bytes:Some(b"invalid".to_vec()),..Default::default() },id,NOW),
                |receipt| painted.set(Some(receipt)));
                assert_eq!(count.get(),2);
                assert_eq!(painted.get(),if loss {None} else {Some(DisplayReceipt::Hold)});
                assert_eq!(result,if loss {ViewerResult::Hidden} else {ViewerResult::Visible});
            }
        }

        #[test]
        fn command_receipts_storage_failure_does_not_publish_or_retry() {
            for error in [PrivateFileError::Io(112), PrivateFileError::Io(29), PrivateFileError::Changed] {
                let (tx,rx)=queue();
                let mut store=Fake::default();
                assert_eq!(offer(&tx,row(ID,Outcome::Denied)),Offer::Queued);
                assert_eq!(drain(&mut store,&rx,NOW),Ok(1));
                let published=store.bytes.clone();
                store.fail=Some(error);
                assert_eq!(offer(&tx,row(OTHER,Outcome::Completed)),Offer::Queued);
                assert_eq!(drain(&mut store,&rx,NOW),Err(error.into()));
                assert_eq!(store.bytes,published);
                assert_eq!(recover(&store,OTHER,NOW+1),Ok(Lookup::NotFound));
                assert_eq!(recover(&store,ID,NOW+1),Ok(Lookup::Found{
                    outcome:Outcome::Denied,observed_at_utc:NOW}));
                assert_eq!(drain(&mut store,&rx,NOW),Ok(0));
                assert_eq!(store.writes,2);
            }
        }

        #[test]
        fn command_receipts_storage_no_io_without_work_and_queue_is_bounded() {
            let (tx,rx)=queue();
            let mut store=Fake::default();
            assert_eq!(drain(&mut store,&rx,NOW),Ok(0));
            assert_eq!(recover(&store,"invalid",NOW),Err(Hold::InvalidId.into()));
            assert_eq!(store.reads.get(),0);
            for _ in 0..QUEUE { assert_eq!(offer(&tx,row(ID,Outcome::Completed)),Offer::Queued); }
            assert_eq!(offer(&tx,row(OTHER,Outcome::Failed)),Offer::Full);
            assert_eq!(drain(&mut store,&rx,NOW),Ok(1));
            assert_eq!(store.writes,1);
            drop(rx);
            assert_eq!(offer(&tx,row(OTHER,Outcome::Failed)),Offer::Closed);
        }

        #[test]
        fn command_receipts_storage_conflict_and_invalid_snapshot_preserve_published_file() {
            let (tx,rx)=queue();
            let mut store=Fake::default();
            assert_eq!(offer(&tx,row(ID,Outcome::Denied)),Offer::Queued);
            assert_eq!(drain(&mut store,&rx,NOW),Ok(1));
            let published=store.bytes.clone();
            assert_eq!(offer(&tx,row(OTHER,Outcome::Failed)),Offer::Queued);
            assert_eq!(offer(&tx,row(ID,Outcome::Completed)),Offer::Queued);
            assert_eq!(drain(&mut store,&rx,NOW),Err(Hold::ConflictingOutcome.into()));
            assert_eq!(store.bytes,published);
            for (bytes,error) in [(b"{".to_vec(),Hold::InvalidFormat),(vec![0;MAX_BYTES+1],Hold::TooLarge)] {
                store.bytes=Some(bytes.clone());
                assert_eq!(offer(&tx,row(OTHER,Outcome::Failed)),Offer::Queued);
                assert_eq!(drain(&mut store,&rx,NOW),Err(error.into()));
                assert_eq!(store.bytes,Some(bytes));
            }
            assert_eq!(store.writes,1);
        }

        #[test]
        #[ignore = "uses only a synthetic private directory and lease under target"]
        fn command_receipts_storage_native_reopens_without_creating_or_accepting_hard_links() {
            use crate::{broker_runner::tests::fixture,owner_storage::{ensure_owner_storage,LeaseError}};
            use std::fs;
            let parent=fixture();
            let storage=ensure_owner_storage(&parent).unwrap();
            let file=storage.join(LEAF);
            let link=storage.join("synthetic-duplicate.bin");
            let name=format!(r"Local\SoraCommanderReceiptTest.{}",parent.file_name().unwrap().to_string_lossy());
            let lease=OwnerLease::acquire_synthetic(&name).unwrap();
            assert!(matches!(OwnerLease::acquire_synthetic(&name),Err(LeaseError::Held)));
            let mut first=NativeSnapshot::open(&storage,&lease).unwrap();
            assert_eq!(recover(&first,ID,NOW),Ok(Lookup::NotFound));
            assert!(!file.exists());
            let (tx,rx)=queue();
            assert_eq!(offer(&tx,row(ID,Outcome::OutcomeUnknown)),Offer::Queued);
            assert_eq!(drain(&mut first,&rx,NOW),Ok(1));
            drop(first);
            drop(lease);

            let lease=OwnerLease::acquire_synthetic(&name).unwrap();
            let mut reopened=NativeSnapshot::open(&storage,&lease).unwrap();
            assert_eq!(recover(&reopened,ID,NOW+1),Ok(Lookup::Found{
                outcome:Outcome::OutcomeUnknown,observed_at_utc:NOW}));
            assert_eq!(recover(&reopened,OTHER,NOW+1),Ok(Lookup::NotFound));
            fs::hard_link(&file,&link).unwrap();
            assert!(matches!(recover(&reopened,ID,NOW+1),Err(StoreError::Storage(_))));
            assert_eq!(offer(&tx,row(OTHER,Outcome::Completed)),Offer::Queued);
            assert!(matches!(drain(&mut reopened,&rx,NOW+1),Err(StoreError::Storage(_))));
            // These exact leaves were created by this isolated fixture.
            fs::remove_file(&link).unwrap();
            assert_eq!(recover(&reopened,OTHER,NOW+1),Ok(Lookup::NotFound));
            drop(reopened);
            fs::remove_file(&file).unwrap();
            fs::remove_dir(&storage).unwrap();
            fs::remove_dir(&parent).unwrap();
        }
    }
}


#[cfg(all(windows,test))]
pub(crate) use storage::synthetic;

/// Opens the synthetic-only viewer. Never selects the production storage path.
#[cfg(all(windows, feature = "receipt-viewer-trial", debug_assertions))]
#[doc(hidden)]
pub fn run_synthetic_receipt_viewer_trial(persisted: bool) -> bool { storage::run_trial(persisted) }

#[cfg(windows)]
pub(crate) use storage::live;
