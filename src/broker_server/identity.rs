//! Client tokens must match the Owner's SID, session and logon LUID.
//! A different logon is refused, including elevated UAC linked-token clients
//! of a non-elevated Broker and the reverse pairing.

use super::VerifiedClient;
use crate::{
    broker_link::OwnerEvidence,
    windows_broker_identity::{query_session, token_user},
    windows_broker_pipe::owned,
};
use std::{
    mem::{size_of, size_of_val},
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, WAIT_TIMEOUT},
    Security::{
        GetTokenInformation, RevertToSelf, TOKEN_QUERY,
        TOKEN_STATISTICS, TokenImpersonation, TokenSessionId, TokenStatistics,
    },
    Storage::FileSystem::SYNCHRONIZE,
    System::{Pipes::{GetNamedPipeClientProcessId, ImpersonateNamedPipeClient},
        Threading::{GetCurrentThread, OpenProcess, OpenThreadToken, PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject}},
};

struct Impersonation;

impl Drop for Impersonation {
    fn drop(&mut self) {
        // SAFETY: this guard runs on the same thread that successfully impersonated the pipe client.
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
    }
}

fn client_token(pipe: HANDLE) -> Option<(String, u32, (u32, i32))> {
    // SAFETY: this is a live server handle after successfully reading the client's frame.
    if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
        return None;
    }
    let _revert = Impersonation;
    let mut handle = null_mut();
    // SAFETY: the live current-thread pseudo-handle and writable token output stay valid for the call.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut handle) } == 0 {
        return None;
    }
    let token = owned(handle).ok()?;
    let handle = token.as_raw_handle();
    let mut session = 0u32;
    let mut stats = TOKEN_STATISTICS::default();
    let mut size = 0;
    // SAFETY: the live token and correctly typed writable session and statistics outputs are bounded.
    let valid = unsafe {
        GetTokenInformation(handle, TokenSessionId, (&mut session as *mut u32).cast(),
                            size_of::<u32>() as u32, &mut size) != 0
            && size as usize == size_of::<u32>()
            && GetTokenInformation(handle, TokenStatistics, (&mut stats as *mut TOKEN_STATISTICS).cast(),
                                   size_of_val(&stats) as u32, &mut size) != 0
            && size as usize == size_of::<TOKEN_STATISTICS>()
    };
    if !valid || stats.TokenType != TokenImpersonation {
        return None;
    }
    let sid = token_user(handle).ok()?;
    Some((sid, session, (stats.AuthenticationId.LowPart, stats.AuthenticationId.HighPart)))
}

/// Called only after authenticating the connected pipe client.
pub(super) fn hold_window_action_client(pipe: HANDLE) -> Option<OwnedHandle> {
    let read_pid = || {
        let mut pid=0;
        // SAFETY: caller owns an authenticated, connected pipe and pid is writable.
        (unsafe {GetNamedPipeClientProcessId(pipe,&mut pid)}!=0 && pid!=0).then_some(pid)
    };
    let pid=read_pid()?;
    // SAFETY: query and wait rights only, with no inheritance.
    let client=owned(unsafe{OpenProcess(SYNCHRONIZE|PROCESS_QUERY_LIMITED_INFORMATION,0,pid)}).ok()?;
    if unsafe {WaitForSingleObject(client.as_raw_handle(),0)}!=WAIT_TIMEOUT || read_pid()!=Some(pid) {return None;}
    Some(client)
}

pub(super) fn verify_client(pipe: HANDLE, owner: &OwnerEvidence) -> Option<VerifiedClient> {
    let (sid, session, authentication_id) = client_token(pipe)?;
    // client_token has reverted before any WTS query or dispatch can run.
    if !VerifiedClient::matches_token(owner, &sid, session, authentication_id) {
        return None;
    }
    let (active, unlocked) = query_session(owner.session).ok()?;
    VerifiedClient::new(owner, OwnerEvidence { sid, session, authentication_id, active, unlocked })
}
