use std::{fmt::Write, ptr::null_mut};

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_HMAC_SHA256_ALG_HANDLE, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptGenRandom, BCryptHashData,
};

use super::LedgerError;

pub(super) fn random<const N: usize>() -> Result<[u8; N], LedgerError> {
    let mut bytes = [0; N];
    let size = u32::try_from(N).map_err(|_| LedgerError::CryptoFailed)?;
    // SAFETY: the system RNG takes no provider and receives a writable N-byte buffer.
    check(unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), size, BCRYPT_USE_SYSTEM_PREFERRED_RNG) })?;
    Ok(bytes)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("string write");
    }
    encoded
}

pub(super) fn command_key(salt: &[u8; 32], command: &[u8]) -> Result<String, LedgerError> {
    let mut hash = null_mut();
    // SAFETY: CNG supplies the object buffer and receives a readable 32-byte key and handle output.
    check(unsafe {
        BCryptCreateHash(BCRYPT_HMAC_SHA256_ALG_HANDLE, &mut hash, null_mut(), 0,
            salt.as_ptr(), salt.len() as u32, 0)
    })?;
    if hash.is_null() {
        return Err(LedgerError::CryptoFailed);
    }
    let result = hash_command(hash, command);
    // SAFETY: the successful creation transferred this handle and it is released exactly once.
    check(unsafe { BCryptDestroyHash(hash) })?;
    result.map(|digest| hex(&digest))
}

fn hash_command(hash: BCRYPT_HASH_HANDLE, command: &[u8]) -> Result<[u8; 32], LedgerError> {
    for chunk in command.chunks(u32::MAX as usize) {
        // SAFETY: the live hash receives a readable buffer with a length that fits in u32.
        check(unsafe { BCryptHashData(hash, chunk.as_ptr(), chunk.len() as u32, 0) })?;
    }
    let mut digest = [0; 32];
    // SAFETY: the live SHA-256 hash writes exactly 32 bytes to the supplied buffer.
    check(unsafe { BCryptFinishHash(hash, digest.as_mut_ptr(), digest.len() as u32, 0) })?;
    Ok(digest)
}

fn check(status: i32) -> Result<(), LedgerError> {
    if status == 0 { Ok(()) } else { Err(LedgerError::CryptoFailed) }
}
