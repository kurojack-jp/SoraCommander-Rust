//! Local Windows evidence for the Broker connection boundary.
//! A matching Owner SID and session do not attest the Broker executable.
use crate::broker_link::{OwnerEvidence, PeerEvidence, PipeError};
use std::{
    mem::{size_of, size_of_val},
    os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    ptr::{null_mut, read_unaligned},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_TOKEN, GetLastError, HANDLE, LocalFree},
    Security::{
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, TOKEN_QUERY, TOKEN_STATISTICS,
        TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_USER, TokenElevation, TokenIntegrityLevel,
        TokenPrimary, TokenSessionId, TokenStatistics, TokenUser,
        Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT},
    },
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    System::{
        Pipes::GetNamedPipeServerSessionId,
        RemoteDesktop::{
            ProcessIdToSessionId, WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW,
            WTSQuerySessionInformationW, WTSSessionInfoEx,
        },
        Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, OpenProcessToken, OpenThreadToken},
    },
};

const REFUSED: PipeError = PipeError::Unavailable;
const TOKEN_CAP: usize = 64 * 1024;
const MAX_SID_TEXT: usize = 184;

struct LocalMemory(*mut core::ffi::c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        // SAFETY: allocated by a Windows API that transfers LocalFree ownership.
        unsafe { LocalFree(self.0); }
    }
}

struct WtsMemory(*mut core::ffi::c_void);

impl Drop for WtsMemory {
    fn drop(&mut self) {
        // SAFETY: returned from a successful WTSQuerySessionInformationW call.
        unsafe { WTSFreeMemory(self.0); }
    }
}

fn owner_token() -> Result<OwnedHandle, PipeError> {
    let mut handle = null_mut();
    // SAFETY: current thread pseudo-handle and a writable HANDLE output.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut handle) } != 0 {
        if !handle.is_null() {
            // SAFETY: the successful OpenThreadToken transferred a handle.
            drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        }
        return Err(REFUSED);
    }
    // SAFETY: queried immediately after the failed Windows call.
    if unsafe { GetLastError() } != ERROR_NO_TOKEN {
        return Err(REFUSED);
    }
    // SAFETY: valid current process pseudo-handle and writable output.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 || handle.is_null() {
        return Err(REFUSED);
    }
    // SAFETY: the successful OpenProcessToken transferred a valid handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(crate) fn process_elevated() -> Result<bool, PipeError> {
    let token = owner_token()?;
    token_elevated(token.as_raw_handle())
}

fn token_elevated(token: HANDLE) -> Result<bool, PipeError> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut bytes = 0;
    // SAFETY: the live token has TOKEN_QUERY; both outputs are writable.
    if unsafe { GetTokenInformation(token, TokenElevation,
                                    (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                                    size_of::<TOKEN_ELEVATION>() as u32, &mut bytes) } == 0
        || bytes as usize != size_of::<TOKEN_ELEVATION>()
    {
        return Err(REFUSED);
    }
    Ok(elevation.TokenIsElevated != 0)
}

/// Read-only checks on the already-opened, query-limited window process.
pub(crate) fn check_screen_process_token(process: HANDLE, owner: &OwnerEvidence) -> Result<(), PipeError> {
    let mut handle = null_mut();
    // SAFETY: caller owns the query-limited process handle and output is writable.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle) } == 0 || handle.is_null() {
        return Err(REFUSED);
    }
    // SAFETY: successful OpenProcessToken transferred a handle.
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let raw = token.as_raw_handle();
    let mut session = 0u32;
    let mut bytes = 0u32;
    // SAFETY: token has TOKEN_QUERY and output buffers are correctly sized.
    if unsafe { GetTokenInformation(raw, TokenSessionId, (&mut session as *mut u32).cast(),
                                    size_of::<u32>() as u32, &mut bytes) } == 0
        || bytes as usize != size_of::<u32>() || session != owner.session
        || token_user(raw)? != owner.sid || token_elevated(raw)?
        || integrity_rid(raw)? > integrity_rid(owner_token()?.as_raw_handle())?
    {
        return Err(REFUSED);
    }
    Ok(())
}

fn integrity_rid(token: HANDLE) -> Result<u32, PipeError> {
    let mut bytes = 0u32;
    // SAFETY: Windows documents the null/zero size query.
    if unsafe { GetTokenInformation(token, TokenIntegrityLevel, null_mut(), 0, &mut bytes) } != 0
        || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
        || !(size_of::<TOKEN_MANDATORY_LABEL>()..=TOKEN_CAP).contains(&(bytes as usize))
    {
        return Err(REFUSED);
    }
    let mut data = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    let cap = size_of_val(data.as_slice());
    // SAFETY: the allocation is aligned and valid for cap bytes.
    if unsafe { GetTokenInformation(token, TokenIntegrityLevel, data.as_mut_ptr().cast(), cap as u32, &mut bytes) } == 0
        || !(size_of::<TOKEN_MANDATORY_LABEL>()..=cap).contains(&(bytes as usize))
    { return Err(REFUSED); }
    // SAFETY: the structure fits the initialized buffer as checked above.
    let sid = unsafe { (*data.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid } as usize;
    let base = data.as_ptr() as usize;
    let end = base + bytes as usize;
    if sid < base || sid.checked_add(12).is_none_or(|n| n > end) { return Err(REFUSED); }
    // SAFETY: this slice is confined to the kernel-returned allocation.
    let sid = unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>().add(sid - base), end - sid) };
    // Mandatory Label Authority S-1-16, with one integrity RID.
    if sid[..8] != [1, 1, 0, 0, 0, 0, 0, 16] { return Err(REFUSED); }
    Ok(u32::from_le_bytes(sid[8..12].try_into().map_err(|_| REFUSED)?))
}

pub(crate) fn token_user(token: HANDLE) -> Result<String, PipeError> {
    let mut bytes = 0;
    // SAFETY: this sizing call is documented to accept a null buffer of length zero.
    if unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut bytes) } != 0
        || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
        || !(size_of::<TOKEN_USER>()..=TOKEN_CAP).contains(&(bytes as usize))
    {
        return Err(REFUSED);
    }
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    let cap = size_of_val(buffer.as_slice());
    // SAFETY: live aligned storage and a writable byte-count output.
    if unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), cap as u32, &mut bytes) } == 0
        || !(size_of::<TOKEN_USER>()..=cap).contains(&(bytes as usize))
    {
        return Err(REFUSED);
    }
    // SAFETY: Windows initialized at least TOKEN_USER bytes in this aligned buffer.
    let user = unsafe { buffer.as_ptr().cast::<TOKEN_USER>().read() };
    let start = buffer.as_ptr() as usize;
    let end = start + bytes as usize;
    let sid = user.User.Sid as usize;
    if sid < start || sid.checked_add(8).is_none_or(|last| last > end) {
        return Err(REFUSED);
    }
    // SAFETY: the SID header and its subauthority count are inside the buffer.
    let subauthorities = unsafe { user.User.Sid.cast::<u8>().add(1).read() } as usize;
    if subauthorities > 15 || sid.checked_add(8 + 4 * subauthorities).is_none_or(|last| last > end) {
        return Err(REFUSED);
    }
    sid_to_string(user.User.Sid)
}

fn token_statistics(token: HANDLE) -> Result<TOKEN_STATISTICS, PipeError> {
    let mut stats = TOKEN_STATISTICS::default();
    let mut bytes = 0;
    // SAFETY: stats and bytes are correctly typed writable buffers.
    if unsafe { GetTokenInformation(token, TokenStatistics, (&mut stats as *mut TOKEN_STATISTICS).cast(),
                                    size_of::<TOKEN_STATISTICS>() as u32, &mut bytes) } == 0
        || bytes as usize != size_of::<TOKEN_STATISTICS>() || stats.TokenType != TokenPrimary
    {
        return Err(REFUSED);
    }
    Ok(stats)
}

fn process_session(token: HANDLE) -> Result<u32, PipeError> {
    let mut process_session = 0;
    let mut token_session = 0u32;
    let mut bytes = 0;
    // SAFETY: valid process ID, token, and writable u32 outputs.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut process_session) } == 0
        || unsafe { GetTokenInformation(token, TokenSessionId, (&mut token_session as *mut u32).cast(),
                                        size_of::<u32>() as u32, &mut bytes) } == 0
        || bytes as usize != size_of::<u32>() || process_session == 0 || process_session != token_session
    {
        return Err(REFUSED);
    }
    Ok(process_session)
}

fn sid_to_string(sid: PSID) -> Result<String, PipeError> {
    let mut text = null_mut();
    // SAFETY: the caller supplies a live bounded token SID or a SID in a
    // Windows-owned security descriptor, retained for this conversion.
    if sid.is_null() || unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
        return Err(REFUSED);
    }
    let _allocation = LocalMemory(text.cast());
    let mut units = Vec::new();
    for offset in 0..=MAX_SID_TEXT {
        // SAFETY: the successful API returns a NUL-terminated UTF-16 string.
        let unit = unsafe { text.add(offset).read() };
        if unit == 0 {
            return String::from_utf16(&units).map_err(|_| REFUSED);
        }
        units.push(unit);
    }
    Err(REFUSED)
}

fn session_state(info: WTSINFOEXW, expected: u32) -> Result<(bool, bool), PipeError> {
    if info.Level != 1 {
        return Err(REFUSED);
    }
    // SAFETY: Windows defines level 1 as this union variant.
    let data = unsafe { info.Data.WTSInfoExLevel1 };
    if data.SessionId != expected {
        return Err(REFUSED);
    }
    Ok((data.SessionState == WTSActive, data.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32))
}

pub(crate) fn query_session(session: u32) -> Result<(bool, bool), PipeError> {
    let mut pointer = null_mut();
    let mut bytes = 0u32;
    // SAFETY: local server and writable pointer and byte-count outputs.
    if unsafe { WTSQuerySessionInformationW(null_mut(), session, WTSSessionInfoEx, &mut pointer, &mut bytes) } == 0
        || pointer.is_null()
    {
        return Err(REFUSED);
    }
    let _allocation = WtsMemory(pointer.cast());
    if (bytes as usize) < size_of::<WTSINFOEXW>() {
        return Err(REFUSED);
    }
    // SAFETY: the successful API supplied at least WTSINFOEXW readable bytes.
    let info = unsafe { read_unaligned(pointer.cast::<WTSINFOEXW>()) };
    session_state(info, session)
}

/// Observe the current primary process token and its exact local WTS session.
/// BrokerLink rejects snapshots that are locked, inactive or service identities.
pub fn local_owner_evidence() -> Result<OwnerEvidence, PipeError> {
    let token = owner_token()?;
    let stats = token_statistics(token.as_raw_handle())?;
    let session = process_session(token.as_raw_handle())?;
    let sid = token_user(token.as_raw_handle())?;
    let (active, unlocked) = query_session(session)?;
    Ok(OwnerEvidence {
        sid, session, authentication_id: (stats.AuthenticationId.LowPart, stats.AuthenticationId.HighPart),
        active, unlocked,
    })
}

/// Read owner and session from the same already-open Windows pipe handle.
pub fn pipe_peer_evidence(pipe: BorrowedHandle<'_>) -> Result<PeerEvidence, PipeError> {
    let handle = pipe.as_raw_handle();
    let mut session = 0;
    // SAFETY: the borrowed handle remains valid for both Windows queries.
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE
        || unsafe { GetNamedPipeServerSessionId(handle, &mut session) } == 0 || session == 0
    {
        return Err(REFUSED);
    }
    let mut sid: PSID = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: valid kernel object handle plus writable output pointers.
    if unsafe { GetSecurityInfo(handle, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION,
                                &mut sid, null_mut(), null_mut(), null_mut(), &mut descriptor) } != 0
        || descriptor.is_null()
    {
        return Err(REFUSED);
    }
    let _allocation = LocalMemory(descriptor);
    Ok(PeerEvidence { owner_sid: sid_to_string(sid)?, server_session: session })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::RemoteDesktop::{WTSDisconnected, WTSINFOEX_LEVEL1_W, WTSINFOEX_LEVEL_W};

    #[test]
    fn reads_current_process_elevation() {
        assert!(process_elevated().is_ok());
    }

    #[test]
    fn reads_only_the_expected_wts_session_and_level() {
        let mut level = WTSINFOEX_LEVEL1_W::default();
        level.SessionId = 7;
        level.SessionState = WTSActive;
        level.SessionFlags = WTS_SESSIONSTATE_UNLOCK as i32;
        let info = |number, level| WTSINFOEXW {
            Level: number, Data: WTSINFOEX_LEVEL_W { WTSInfoExLevel1: level },
        };
        assert_eq!(session_state(info(1, level), 7), Ok((true, true)));
        assert_eq!(session_state(info(2, level), 7), Err(REFUSED));
        assert_eq!(session_state(info(1, level), 8), Err(REFUSED));
        level.SessionFlags = 0;
        assert_eq!(session_state(info(1, level), 7), Ok((true, false)));
        level.SessionState = WTSDisconnected;
        assert_eq!(session_state(info(1, level), 7), Ok((false, false)));
    }
}
