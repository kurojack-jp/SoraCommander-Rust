use super::{Descriptor, wide_z};
use crate::{broker_link::OwnerEvidence, read_files::hex_digest, windows_broker_identity::local_owner_evidence};
use sha2::{Digest, Sha256};
use std::{
    fmt, marker::PhantomData, mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
    sync::{Mutex, MutexGuard},
    thread::{self, ThreadId},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, SetLastError},
    Security::SECURITY_ATTRIBUTES,
    System::Threading::{CreateMutexW, ReleaseMutex},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseError {
    Identity,
    Held,
    WrongThread,
    System(u32),
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Identity => "Owner logon verification failed",
            Self::Held => "Owner mutex name already exists",
            Self::WrongThread => "Owner lease must close on acquiring thread",
            Self::System(_) => "Owner mutex operation failed",
        })
    }
}

impl std::error::Error for LeaseError {}

/// An initially owned, single-use mutex lease. Shared references may cross
/// threads, but the guard itself stays on the acquiring thread for cleanup.
pub struct OwnerLease {
    handle: Mutex<Option<OwnedHandle>>,
    thread: ThreadId,
    thread_bound: PhantomData<MutexGuard<'static, ()>>,
}

impl OwnerLease {
    pub fn acquire(owner: &OwnerEvidence) -> Result<Self, LeaseError> {
        verify(owner)?;
        let lease = Self::create(&lease_name(owner)?, &owner.sid)?;
        if let Err(error) = verify(owner) {
            lease.release()?;
            return Err(error);
        }
        Ok(lease)
    }


    /// Serializes the per-user receipt file across local and remote logons.
    /// This does not replace the Broker lease. Take the Broker lease first.
    pub(crate) fn acquire_command_receipts(owner: &OwnerEvidence) -> Result<Self, LeaseError> {
        verify(owner)?;
        let digest = hex_digest(&Sha256::digest(owner.sid.as_bytes()));
        let lease = Self::create(&format!(r"Global\SoraCommanderRust.CommandReceipts.v1.{digest}"), &owner.sid)?;
        if let Err(error) = verify(owner) {
            lease.release()?;
            return Err(error);
        }
        Ok(lease)
    }

    /// Serializes only the window-action receipt leaf across this user's logons.
    pub(crate) fn acquire_window_action_receipts(owner: &OwnerEvidence) -> Result<Self, LeaseError> {
        verify(owner)?;
        let digest = hex_digest(&Sha256::digest(owner.sid.as_bytes()));
        let lease = Self::create(&format!(r"Global\SoraCommanderRust.WindowActionReceipts.v1.{digest}"), &owner.sid)?;
        if let Err(error) = verify(owner) {
            lease.release()?;
            return Err(error);
        }
        Ok(lease)
    }

    pub(crate) fn acquire_startup_log(owner: &OwnerEvidence) -> Result<Self, LeaseError> {
        verify(owner)?;
        // One log under the same user's profile across Windows sessions. Separate
        // from the Broker lease and held only during one bounded record write.
        let digest = hex_digest(&Sha256::digest(owner.sid.as_bytes()));
        let lease = Self::create(&format!(r"Global\SoraCommanderRust.StartupLog.v1.{digest}"), &owner.sid)?;
        if let Err(error) = verify(owner) {
            lease.release()?;
            return Err(error);
        }
        Ok(lease)
    }

    #[cfg(test)]
    pub(crate) fn acquire_synthetic(name: &str) -> Result<Self, LeaseError> {
        let sid = super::directory::process_sid().map_err(|error| match error {
            super::StorageError::System(code) => LeaseError::System(code),
            _ => LeaseError::Identity,
        })?;
        Self::create(name, &sid)
    }

    fn create(name: &str, sid: &str) -> Result<Self, LeaseError> {
        let name = wide_z(name);
        let mut descriptor = Descriptor::from_sddl(&lease_sddl(sid)).map_err(LeaseError::System)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        // SAFETY: the descriptor, attributes and NUL-terminated name are live;
        // last error is captured before any other API or cleanup can change it.
        let (handle, status) = unsafe {
            SetLastError(0);
            let handle = CreateMutexW(&attributes, 1, name.as_ptr());
            (handle, GetLastError())
        };
        if handle.is_null() {
            return Err(LeaseError::System(status));
        }
        // SAFETY: non-null CreateMutexW success transfers one live handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        if status == ERROR_ALREADY_EXISTS {
            drop(handle);
            return Err(LeaseError::Held);
        }
        let lease = Self {
            handle: Mutex::new(Some(handle)),
            thread: thread::current().id(),
            thread_bound: PhantomData,
        };
        if status != 0 {
            lease.release()?;
            return Err(LeaseError::System(status));
        }
        descriptor.free().map_err(LeaseError::System)?;
        Ok(lease)
    }

    /// Close this lease once, on its acquiring thread.
    pub fn release(&self) -> Result<(), LeaseError> {
        let mut state = self.handle.lock().map_err(|_| LeaseError::System(0))?;
        if state.is_some() && thread::current().id() != self.thread {
            return Err(LeaseError::WrongThread);
        }
        let Some(handle) = state.take() else { return Ok(()) };
        // SAFETY: this is the initially owning thread and the live mutex handle.
        let release_error = unsafe {
            (ReleaseMutex(handle.as_raw_handle()) == 0).then(|| GetLastError())
        };
        // SAFETY: into_raw_handle transfers our one live handle to CloseHandle.
        let close_error = unsafe {
            (CloseHandle(handle.into_raw_handle()) == 0).then(|| GetLastError())
        };
        release_error.or(close_error).map_or(Ok(()), |code| Err(LeaseError::System(code)))
    }
}

impl Drop for OwnerLease {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn verify(expected: &OwnerEvidence) -> Result<(), LeaseError> {
    let observed = local_owner_evidence().map_err(|_| LeaseError::Identity)?;
    if !observed.eligible() || &observed != expected {
        return Err(LeaseError::Identity);
    }
    Ok(())
}

pub(super) fn lease_name(owner: &OwnerEvidence) -> Result<String, LeaseError> {
    if !owner.eligible() {
        return Err(LeaseError::Identity);
    }
    // Eligibility constrains the SID to ASCII characters requiring no escaping.
    let (low, high) = owner.authentication_id;
    let binding = format!(r#"["{}",{low},{high},{}]"#, owner.sid, owner.session);
    let digest = hex_digest(&Sha256::digest(binding.as_bytes()));
    Ok(format!(r"Local\SoraCommanderNext.BrokerOwnerLease.v1.{digest}"))
}

pub(super) fn lease_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})")
}
