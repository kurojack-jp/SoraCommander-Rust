//! Fixed, bounded startup receipts; never tee the console or command arguments.
use crate::{commander_log_level::Level, owner_review::write_diagnostic, owner_storage::{ensure_owner_storage,OwnerLease,PrivateDirectory}};
use serde::{Deserialize,Serialize};
use std::{collections::VecDeque, io::Read, time::{SystemTime,UNIX_EPOCH}};
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom,BCRYPT_USE_SYSTEM_PREFERRED_RNG};

const NAME: &str = "commander-startup-log.jsonl";
const COUNT: usize = 256;
const MAX: usize = 64*1024;

#[derive(Serialize,Deserialize,PartialEq,Eq,Debug)]
#[serde(deny_unknown_fields)]
struct Row {
    unix_ms: u64,
    launch: String,
    event: Event,
    exit_code: Option<u8>,
    reason: Option<Reason>,
    #[serde(default,skip_serializing_if="Option::is_none")]
    level: Option<Level>,
}

#[derive(Clone,Copy,Serialize,Deserialize,PartialEq,Eq,Debug)]
#[serde(rename_all="SCREAMING_SNAKE_CASE")]
pub(super) enum Event { Starting, Preflight, Connected, Exited, Hold }

#[derive(Clone,Copy,Serialize,Deserialize,PartialEq,Eq,Debug)]
#[serde(rename_all="SCREAMING_SNAKE_CASE")]
pub(super) enum Reason {
    AdminOrIdentity, Checkout, Busy, Probe, BrokerIdentity, HostIdentity, ClientPinOrSetting,
    Roots, ScreenSetting, Confirmation, TunnelId, TunnelKey, ClientStart, ClientWait,
    BrokerReady, BrokerExited, Cleanup, Other,
}

fn severity(event:Event,exit_code:Option<u8>,reason:Option<Reason>) -> Level {
    match event {
        Event::Preflight => Level::Debug,
        Event::Hold if matches!(reason,Some(Reason::Busy | Reason::Confirmation)) => Level::Warn,
        Event::Hold => Level::Error,
        Event::Exited if exit_code.is_some_and(|code|code!=0) => Level::Error,
        _ => Level::Info,
    }
}

impl Row {
    fn valid(&self) -> bool {
        self.launch.len()==16 && self.launch.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && self.level.is_none_or(|level| level==severity(self.event,self.exit_code,self.reason))
            && match self.event {
                Event::Starting | Event::Preflight | Event::Connected => self.exit_code.is_none() && self.reason.is_none(),
                Event::Exited => self.exit_code.is_some() && self.reason.is_none(),
                Event::Hold => self.exit_code.is_some_and(|c| c!=0) && self.reason.is_some(),
            }
    }
}

fn add(previous: &[u8], row: Row) -> Option<Vec<u8>> {
    if previous.len()>MAX || (!previous.is_empty() && !previous.ends_with(b"\n")) || !row.valid() {
        return None;
    }
    let mut rows = VecDeque::new();
    for line in previous.split_inclusive(|&b| b==b'\n') {
        if rows.len()==COUNT { return None; }
        let record:Row=serde_json::from_slice(line).ok()?;
        if !record.valid() { return None; }
        rows.push_back(record);
    }
    if rows.len()==COUNT { rows.pop_front(); }
    rows.push_back(row);
    let mut bytes=Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes,&row).ok()?;
        bytes.push(b'\n');
    }
    (bytes.len()<=MAX).then_some(bytes)
}

pub(super) struct LaunchLog { id:String, available:bool, level:Level }

impl LaunchLog {
    pub(super) fn start(level:Level) -> Option<Self> {
        let mut nonce=[0u8;8];
        // SAFETY: live bounded buffer and the system-preferred generator.
        let status=unsafe{ BCryptGenRandom(std::ptr::null_mut(),nonce.as_mut_ptr(),8,BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status!=0 {
            warn();
            return None;
        }
        let mut log=Self{id:crate::read_files::hex_digest(&nonce),available:true,level};
        log.event(Event::Starting,None,None);
        Some(log)
    }

    pub(super) fn event(&mut self,event:Event,exit_code:Option<u8>,reason:Option<Reason>) {
        let level=severity(event,exit_code,reason);
        if self.available && self.level.allows(level) && self.write(event,exit_code,reason,level).is_none() {
            self.available=false;
            warn();
        }
    }

    fn write(&self,event:Event,exit_code:Option<u8>,reason:Option<Reason>,level:Level) -> Option<()> {
        let owner=crate::windows_broker_identity::local_owner_evidence().ok()?;
        let _lease=OwnerLease::acquire_startup_log(&owner).ok()?;
        let local=std::env::var_os("LOCALAPPDATA")?;
        let dir=PrivateDirectory::open(&ensure_owner_storage(&local).ok()?).ok()?;
        let mut previous=Vec::new();
        if let Some(file)=dir.read(NAME).ok()? {
            file.take((MAX+1) as u64).read_to_end(&mut previous).ok()?;
        }
        let unix_ms=SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis().try_into().ok()?;
        let bytes=add(&previous,Row{unix_ms,launch:self.id.clone(),event,exit_code,reason,level:Some(level)})?;
        dir.replace(NAME,&bytes).ok()
    }
}

fn warn() { write_diagnostic("[WARN] Commander startup log unavailable. Console messages remain available."); }

#[cfg(test)]
mod tests {
    use super::*;
    fn row(at:u64,event:Event,exit_code:Option<u8>,reason:Option<Reason>) -> Row {
        Row{unix_ms:at, launch:"0123456789abcdef".into(),event,exit_code,reason,level:None}
    }
    #[test]
    fn startup_log_keeps_start_and_hold_for_same_launch_and_rotates() {
        assert_eq!(severity(Event::Preflight,None,None),Level::Debug);
        assert_eq!(severity(Event::Starting,None,None),Level::Info);
        assert_eq!(severity(Event::Hold,Some(18),Some(Reason::Confirmation)),Level::Warn);
        assert_eq!(severity(Event::Hold,Some(17),Some(Reason::ScreenSetting)),Level::Error);
        assert_eq!(severity(Event::Exited,Some(12),None),Level::Error);
        let mut bytes=Vec::new();
        for n in 0..257 { bytes=add(&bytes,row(n,Event::Starting,None,None)).unwrap(); }
        bytes=add(&bytes,row(258,Event::Hold,Some(16),Some(Reason::HostIdentity))).unwrap();
        let rows=bytes.split_inclusive(|b| *b==b'\n')
            .map(|line|serde_json::from_slice::<Row>(line).unwrap()).collect::<Vec<_>>();
        assert_eq!(rows.len(),256);
        assert_eq!(rows[0].unix_ms,2);
        assert_eq!(rows[254].event,Event::Starting);
        assert_eq!(rows[255],row(258,Event::Hold,Some(16),Some(Reason::HostIdentity)));
        assert_eq!(rows[254].launch,rows[255].launch);
        assert!(add(b"not a complete log",row(259,Event::Starting,None,None)).is_none());
        assert!(add(&bytes,row(259,Event::Hold,None,None)).is_none());
    }
}

