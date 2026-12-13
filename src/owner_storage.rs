//! Process-local startup primitives for the Owner Broker.

use std::{ffi::OsStr, mem::size_of, os::windows::ffi::OsStrExt, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{GetLastError, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR,
    },
};

mod directory;
mod file;
mod leaf;
mod lease;

pub use directory::{StorageError, ensure_owner_storage, verify_owner_storage};
pub(crate) use directory::{pin_directory_chain, pin_executable_directory_chain};
pub(crate) use directory::{
    ensure_private_child, open_private_child, owner_storage_path, pin_owner_storage, verify_private_acl,
};
pub(crate) use file::{PrivateDirectory, PrivateFileError, create_private_leaf};
pub(crate) use file::rename as rename_leaf;
pub(crate) use leaf::{fixed_volume_name, native_final_name, open_plain_leaf};
pub use lease::{LeaseError, OwnerLease};

#[cfg(test)]
mod tests;

fn wide_z(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> Result<Self, u32> {
        let wide = wide_z(sddl);
        let mut ptr = null_mut();
        let mut len = 0;
        // SAFETY: wide is NUL-terminated and both outputs are writable.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(), SDDL_REVISION_1, &mut ptr, &mut len,
            )
        } == 0
        {
            // SAFETY: this reads the current thread's error from the failed call.
            return Err(unsafe { GetLastError() });
        }
        let descriptor = Self(ptr);
        if ptr.is_null() || len < size_of::<windows_sys::Win32::Security::SECURITY_DESCRIPTOR_RELATIVE>() as u32 {
            return Err(0);
        }
        Ok(descriptor)
    }

    fn free(&mut self) -> Result<(), u32> {
        let ptr = std::mem::replace(&mut self.0, null_mut());
        // SAFETY: a non-null pointer here is a LocalFree-owned allocation taken once.
        if !ptr.is_null() && !unsafe { LocalFree(ptr) }.is_null() {
            // SAFETY: this reads the current thread's error from the failed call.
            return Err(unsafe { GetLastError() });
        }
        Ok(())
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        let _ = self.free();
    }
}
