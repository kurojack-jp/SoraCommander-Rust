use std::{mem::{offset_of, size_of}, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
        GetSecurityDescriptorDacl, INHERITED_ACE, IsValidAcl, IsValidSecurityDescriptor, IsValidSid,
        PSECURITY_DESCRIPTOR, SID,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
    },
    System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
};

use super::{File, ReplaceFailure, raw};

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the Windows API that populated the descriptor transferred this allocation.
            unsafe { LocalFree(self.0) };
        }
    }
}

pub(super) fn require_inherited(file: &File) -> Result<(), ReplaceFailure> {
    let mut descriptor = Descriptor(null_mut());
    let mut dacl = null_mut();
    // SAFETY: this live file has READ_CONTROL and both return pointers are writable.
    let status = unsafe {
        GetSecurityInfo(raw(file), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
            null_mut(), null_mut(), &mut dacl, null_mut(), &mut descriptor.0)
    };
    if status != 0 {
        return Err(ReplaceFailure::NotStarted);
    }
    descriptor.require_inherited()
}

impl Descriptor {
    fn dacl(&self) -> Result<*mut ACL, ReplaceFailure> {
        // SAFETY: a non-null descriptor was allocated by the Windows security API and is live.
        if self.0.is_null() || unsafe { IsValidSecurityDescriptor(self.0) } == 0 {
            return Err(ReplaceFailure::NotStarted);
        }
        let mut present = 0;
        let mut defaulted = 0;
        let mut acl = null_mut();
        // SAFETY: the validated descriptor is live and all output slots are writable.
        if unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut acl, &mut defaulted) } == 0
            || present == 0 || acl.is_null()
        {
            return Err(ReplaceFailure::NotStarted);
        }
        Ok(acl)
    }

    fn require_inherited(&self) -> Result<(), ReplaceFailure> {
        let acl = self.dacl()?;
        // SAFETY: the ACL remains in the descriptor's live allocation during inspection.
        unsafe { inspect_dacl(acl) }
    }
}

// The caller keeps the descriptor backing this non-null ACL alive.
unsafe fn inspect_dacl(dacl: *mut ACL) -> Result<(), ReplaceFailure> {
    // SAFETY: the ACL points into the caller's live descriptor.
    if unsafe { IsValidAcl(dacl) == 0 } {
        return Err(ReplaceFailure::NotStarted);
    }
    // SAFETY: the validated ACL has an initialized header.
    let count = u32::from(unsafe { (*dacl).AceCount });
    // Replacing an empty DACL could turn no discretionary access into inherited access.
    if count == 0 {
        return Err(ReplaceFailure::NotStarted);
    }
    for index in 0..count {
        let mut ace = null_mut();
        // SAFETY: the index is less than AceCount and the result slot is writable.
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 || ace.is_null() {
            return Err(ReplaceFailure::NotStarted);
        }
        // SAFETY: GetAce returned an ACE in the valid live ACL.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if !matches!(u32::from(header.AceType), ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE)
            || header.AceFlags & INHERITED_ACE as u8 == 0 || header.AceFlags & !0x1f != 0
        {
            return Err(ReplaceFailure::NotStarted);
        }

        const SID_OFFSET: usize = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        const SID_HEADER_BYTES: usize = offset_of!(SID, SubAuthority);
        let ace_bytes = usize::from(header.AceSize);
        if ace_bytes < SID_OFFSET + SID_HEADER_BYTES {
            return Err(ReplaceFailure::NotStarted);
        }
        // SAFETY: the ACE contains the complete fixed-length SID header.
        let sid = unsafe { ace.cast::<u8>().add(SID_OFFSET) };
        // SAFETY: the count byte is inside the established SID header.
        let count = usize::from(unsafe { *sid.add(offset_of!(SID, SubAuthorityCount)) });
        if ace_bytes < SID_OFFSET + SID_HEADER_BYTES + count * size_of::<u32>() {
            return Err(ReplaceFailure::NotStarted);
        }
        // SAFETY: the SID header and every declared subauthority fit this live ACE.
        if unsafe { IsValidSid(sid.cast()) } == 0 {
            return Err(ReplaceFailure::NotStarted);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};

    fn parse(sddl: &[u16]) -> Descriptor {
        let mut descriptor = Descriptor(null_mut());
        assert_eq!(sddl.last(), Some(&0));
        // SAFETY: the SDDL is terminated and the output receives a LocalFree allocation.
        let parsed = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1,
                &mut descriptor.0, null_mut())
        };
        assert_ne!(parsed, 0, "{}", std::io::Error::last_os_error());
        descriptor
    }

    #[test]
    fn accepts_inherited_allow_and_deny_aces() {
        let sddl = "D:(D;ID;FW;;;WD)(A;ID;FR;;;WD)\0".encode_utf16().collect::<Vec<_>>();
        assert_eq!(parse(&sddl).require_inherited(), Ok(()));
    }

    #[test]
    fn explicit_missing_empty_and_unsupported_dacls_fail_before_replace() {
        for sddl in ["D:(A;;FR;;;WD)", "D:(D;;FW;;;WD)", "D:NO_ACCESS_CONTROL", "D:",
            "D:(OA;ID;FR;7deb48f2-13e0-4865-9365-ae369ef51c50;;WD)"]
        {
            let terminated = sddl.encode_utf16().chain([0]).collect::<Vec<_>>();
            assert_eq!(parse(&terminated).require_inherited(), Err(ReplaceFailure::NotStarted), "{sddl}");
        }
    }

    #[test]
    fn unexpected_ace_flags_fail_before_replace() {
        let descriptor = parse(&"D:(A;ID;FR;;;WD)\0".encode_utf16().collect::<Vec<_>>());
        let dacl = descriptor.dacl().unwrap();
        let mut ace = null_mut();
        // SAFETY: the owned descriptor is live, its DACL has one ACE, and the output is writable.
        assert_ne!(unsafe { GetAce(dacl, 0, &mut ace) }, 0);
        assert!(!ace.is_null());
        // SAFETY: GetAce returned a header inside this test's exclusively owned descriptor.
        unsafe { (*ace.cast::<ACE_HEADER>()).AceFlags |= 0x40 };
        assert_eq!(descriptor.require_inherited(), Err(ReplaceFailure::NotStarted));
    }
}
