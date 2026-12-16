//! Owner-only rolling receipt for window actions. Never capture payloads or pixels.
use crate::{commander_log_level::Level, owner_review::write_diagnostic, owner_storage::{PrivateDirectory,PrivateFileError}};
use serde::{Deserialize,Serialize};
use std::{
    collections::VecDeque, io::Read, path::PathBuf,
    sync::{Arc, atomic::{AtomicBool,Ordering}, mpsc::{self,Receiver,SyncSender,RecvTimeoutError}},
    thread::{self,JoinHandle}, time::{Duration,SystemTime,UNIX_EPOCH},
};

const LEAF: &str = "window-action-log.jsonl";
const LIMIT: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
const QUEUE: usize = 32;

#[derive(Serialize,Deserialize,Debug,PartialEq,Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    unix_ms: u64,
    action: String,
    status: String,
    reason: Option<String>,
    site: String,
    #[serde(default,skip_serializing_if="Option::is_none")]
    level: Option<Level>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    debug: Option<DebugTiming>,
}

#[derive(Default,Serialize,Deserialize,Debug,PartialEq,Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct DebugTiming {
    pub(crate) raised:bool,
    pub(crate) attempts:u8,
    pub(crate) elapsed_ms:u32,
}

fn severity(status:&str,reason:Option<&str>) -> Level {
    match (status,reason) {
        ("OUTCOME_UNKNOWN",_) | ("NOT_STARTED",Some("UNAVAILABLE" | "REVIEW_UNAVAILABLE")) => Level::Error,
        ("NOT_STARTED" | "TIMED_OUT",_) => Level::Warn,
        _ => Level::Info,
    }
}

impl Record {
    fn valid(&self) -> bool {
        self.action.len() == 8 && self.action.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && matches!(self.status.as_str(),"SENT" | "NOT_STARTED" | "OUTCOME_UNKNOWN" | "DENIED" | "TIMED_OUT")
            && self.reason.as_deref().is_none_or(|r| matches!(r,
                "TARGET_CHANGED" | "OTHER_WINDOW" | "NOT_IN_FRONT" | "POINT_REFUSED" |
                "NOT_SUPPORTED" | "TEXT_REFUSED" | "TIMEOUT" | "UNAVAILABLE" |
                "STOPPED" | "EXPIRED" | "CLOSED" | "REVIEW_UNAVAILABLE"))
            && self.level.is_none_or(|level| level==severity(&self.status,self.reason.as_deref()))
            && self.debug.as_ref().is_none_or(|details| details.attempts<=1 && self.level.is_some())
            && !self.site.is_empty() && self.site.len() <= 48
            && self.site.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
    }

    fn new(id: &str, status: &str, reason: Option<&str>, site: &'static str,
        debug: Option<DebugTiming>,
    ) -> Option<Self> {
        let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis().try_into().ok()?;
        let record = Self { unix_ms, action:id.get(..8)?.to_owned(), status:status.to_owned(),
            reason:reason.map(str::to_owned), site:site.to_owned(),
            level:Some(severity(status,reason)), debug };
        record.valid().then_some(record)
    }
}

#[derive(Default)]
struct Ring(VecDeque<Record>);

impl Ring {
    fn load(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_BYTES || (!bytes.is_empty() && !bytes.ends_with(b"\n")) { return None; }
        let mut ring = Self::default();
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if ring.0.len() >= LIMIT { return None; }
            let record: Record = serde_json::from_slice(line).ok()?;
            if !record.valid() { return None; }
            ring.0.push_back(record);
        }
        Some(ring)
    }

    fn push(&mut self, record: Record) {
        if self.0.len() == LIMIT { self.0.pop_front(); }
        self.0.push_back(record);
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut ends = Vec::new();
        for record in &self.0 {
            serde_json::to_writer(&mut bytes,record).ok()?;
            bytes.push(b'\n');
            ends.push(bytes.len());
        }
        let remove=bytes.len().saturating_sub(MAX_BYTES);
        if remove!=0 {
            let first=ends.into_iter().find(|&end| end>=remove)?;
            bytes.drain(..first);
        }
        Some(bytes)
    }
}

pub(crate) struct Sink { tx:SyncSender<Record>, level:Level }
impl Sink {
    pub(crate) fn terminal(&self, id: &str, status: &str, reason: Option<&str>, site: &'static str,
        debug: DebugTiming,
    ) {
        if !self.level.allows(severity(status,reason)) { return; }
        let debug=(self.level==Level::Debug).then_some(debug);
        if let Some(record) = Record::new(id,status,reason,site,debug) {
            // The caller may hold the action state lock. Never wait for disk or queue space.
            let _ = self.tx.try_send(record);
        }
    }
}

pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn start(path: PathBuf, level:Level) -> std::io::Result<(Sink,Self)> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let (tx,rx) = mpsc::sync_channel(QUEUE);
        let thread = thread::Builder::new().name("window-action-log".into()).spawn(move || {
            if run(path,rx,&stopping).is_err() {
                // One fixed warning; no file paths, raw OS failures, or action data.
                write_diagnostic("[WARN] Window action file logging stopped. Console diagnostics are still available.");
            }
        })?;
        Ok((Sink{tx,level},Self{stop,thread:Some(thread)}))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true,Ordering::Release);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

fn run(path: PathBuf, rx: Receiver<Record>, stop: &AtomicBool) -> Result<(),PrivateFileError> {
    let directory = PrivateDirectory::open(&path)?;
    let mut bytes = Vec::new();
    if let Some(file) = directory.read(LEAF)? {
        file.take((MAX_BYTES+1) as u64).read_to_end(&mut bytes)?;
    } else {
        // Visible from the first Broker start, even when there are no actions.
        directory.replace(LEAF,b"")?;
    }
    // A malformed or oversized existing file is evidence, not a rotation candidate.
    let mut ring = Ring::load(&bytes).ok_or(PrivateFileError::InvalidFile)?;
    loop {
        let stopping = stop.load(Ordering::Acquire);
        let first = if stopping {
            match rx.try_recv() { Ok(record)=>record, Err(_)=>return Ok(()) }
        } else {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(record)=>record,
                Err(RecvTimeoutError::Timeout)=>continue,
                Err(RecvTimeoutError::Disconnected)=>return Ok(()),
            }
        };
        ring.push(first);
        for _ in 1..QUEUE {
            match rx.try_recv() { Ok(record)=>ring.push(record), Err(_)=>break }
        }
        let bytes = ring.bytes().ok_or(PrivateFileError::InvalidFile)?;
        directory.replace(LEAF,&bytes)?;
        if stopping { return Ok(()); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n:u64) -> Record {
        Record {unix_ms:n,action:"12abc678".into(),status:"NOT_STARTED".into(),
            reason:Some("NOT_SUPPORTED".into()),site:"deliver_facts".into(),level:None,debug:None}
    }

    #[test]
    fn window_action_log_rotates_oldest_and_round_trips_across_restart() {
        let mut ring=Ring::default();
        for n in 0..(LIMIT+12) { ring.push(row(n as u64)); }
        let bytes=ring.bytes().unwrap();
        assert!(bytes.len() <= MAX_BYTES);
        let mut resumed=Ring::load(&bytes).unwrap();
        assert_eq!(resumed.0.len(),LIMIT);
        assert_eq!(resumed.0.front(),Some(&row(12)));
        resumed.push(row(999));
        assert_eq!(resumed.0.front(),Some(&row(13)));
        assert_eq!(resumed.0.back(),Some(&row(999)));
        assert!(String::from_utf8(bytes).unwrap().lines().all(|line| {
            let json:serde_json::Value=serde_json::from_str(line).unwrap();
            json.as_object().unwrap().len()==5 && json["action"]=="12abc678"
        }));
    }

    #[test]
    fn window_action_log_refuses_unknown_fields_overflow_and_partial_input() {
        assert!(Ring::load(&vec![b'a';MAX_BYTES+1]).is_none());
        assert!(Ring::load(br#"{"unix_ms":1}"#).is_none());
        let invalid=br#"{"unix_ms":1,"action":"12abc678","status":"SENT","reason":null,"site":"deliver","text":"secret"}
"#;
        assert!(Ring::load(invalid).is_none());
        assert!(Record::new("12345678","SENT",Some("SECRET"),"deliver",None).is_none());
        assert!(Record::new("12345678","SENT",None,"not a fixed site\n",None).is_none());
    }


    #[test]
    #[ignore = "Windows private file integration using only a synthetic target directory"]
    fn window_action_log_native_persists_and_rolls_without_real_settings() {
        use crate::{broker_runner::tests::fixture,owner_storage::ensure_owner_storage};
        let folder=fixture();
        let storage=ensure_owner_storage(&folder).expect("synthetic private directory");
        let path=storage.join(LEAF);
        let mut seed=Ring::default();
        for n in 0..LIMIT { seed.push(row(n as u64)); }
        let private=PrivateDirectory::open(&storage).unwrap();
        private.replace(LEAF,&seed.bytes().unwrap()).unwrap();
        drop(private);
        let (sink,worker)=Worker::start(storage.clone(),Level::Info).unwrap();
        sink.terminal("fedcba98123456789abcdef000000000","DENIED",None,"review",DebugTiming::default());
        drop(sink);
        drop(worker);
        let private=PrivateDirectory::open(&storage).unwrap();
        let mut content=Vec::new();
        private.read(LEAF).unwrap().unwrap().take((MAX_BYTES+1) as u64).read_to_end(&mut content).unwrap();
        let restored=Ring::load(&content).unwrap();
        assert_eq!(restored.0.len(),LIMIT);
        assert_eq!(restored.0.front(),Some(&row(1)));
        assert_eq!(restored.0.back().unwrap().action,"fedcba98");
        drop(private);
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_file());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(storage).unwrap();
        std::fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn window_action_log_levels_filter_and_debug_adds_only_bounded_timing() {
        let (tx,rx)=mpsc::sync_channel(4);
        let mut sink=Sink{tx,level:Level::Warn};
        sink.terminal("11111111","SENT",None,"deliver",DebugTiming::default());
        assert!(rx.try_recv().is_err());
        sink.terminal("22222222","NOT_STARTED",Some("TARGET_CHANGED"),"deliver_patch_no_raise",
            DebugTiming{raised:true,attempts:1,elapsed_ms:273});
        let event=rx.try_recv().unwrap();
        assert_eq!(event.level,Some(Level::Warn));
        assert_eq!(event.debug,None);
        sink.level=Level::Debug;
        sink.terminal("33333333","OUTCOME_UNKNOWN",None,"deliver",
            DebugTiming{raised:false,attempts:1,elapsed_ms:28});
        let event=rx.try_recv().unwrap();
        assert_eq!(event.level,Some(Level::Error));
        assert_eq!(event.debug,Some(DebugTiming{raised:false,attempts:1,elapsed_ms:28}));

        let mut ring=Ring::default();
        for n in 0..LIMIT {
            ring.push(Record{unix_ms:u64::MAX,action:format!("{n:08x}"),status:"NOT_STARTED".into(),
                reason:Some("REVIEW_UNAVAILABLE".into()),site:"x".repeat(48),level:Some(Level::Error),
                debug:Some(DebugTiming{raised:false,attempts:1,elapsed_ms:u32::MAX})});
        }
        let bytes=ring.bytes().unwrap();
        assert!(bytes.len() <= MAX_BYTES);
        let saved=Ring::load(&bytes).unwrap();
        assert_eq!(saved.0.back().unwrap().action,format!("{:08x}",LIMIT-1));
    }

    #[test]
    fn window_action_log_queue_is_bounded_and_never_waits() {
        let (tx,rx)=mpsc::sync_channel(1);
        let sink=Sink{tx,level:Level::Info};
        sink.terminal("11111111","SENT",None,"deliver",DebugTiming::default());
        sink.terminal("22222222","DENIED",None,"review",DebugTiming::default());
        assert_eq!(rx.try_recv().unwrap().action,"11111111");
        assert!(rx.try_recv().is_err());
    }
}

