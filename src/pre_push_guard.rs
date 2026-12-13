//! Offline evaluation of the records Git supplies to a pre-push hook.
use std::io::Read;

const MAX_INPUT: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum GuardError {
    ProtectedBranch,
    InvalidInput,
}

fn object_id(value: &[u8]) -> bool {
    matches!(value.len(), 40 | 64)
        && value.iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn check(input: impl Read) -> Result<(), GuardError> {
    use GuardError::{InvalidInput, ProtectedBranch};
    let mut bytes = Vec::new();
    input.take((MAX_INPUT + 1) as u64).read_to_end(&mut bytes).map_err(|_| InvalidInput)?;
    if bytes.is_empty() {
        return Ok(());
    }
    if bytes.len() > MAX_INPUT {
        return Err(InvalidInput);
    }
    let rows = bytes.strip_suffix(b"\n").ok_or(InvalidInput)?;
    let mut protected = false;
    for row in rows.split(|&byte| byte == b'\n') {
        let row = row.strip_suffix(b"\r").unwrap_or(row);
        let mut fields = row.split(|byte| matches!(byte, b' ' | b'\t')).filter(|field| !field.is_empty());
        let [Some(local), Some(local_oid), Some(remote), Some(remote_oid), None] =
            std::array::from_fn(|_| fields.next())
        else {
            return Err(InvalidInput);
        };
        if local.iter().chain(remote).any(u8::is_ascii_control)
            || !object_id(local_oid) || !object_id(remote_oid) || local_oid.len() != remote_oid.len()
        {
            return Err(InvalidInput);
        }
        protected |= remote.eq_ignore_ascii_case(b"refs/heads/main")
            || remote.eq_ignore_ascii_case(b"refs/heads/master");
    }
    if protected { Err(ProtectedBranch) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::{GuardError, MAX_INPUT, check};

    fn row(local: &str, remote: &str) -> String {
        format!("{local} {} {remote} {}\n", "0".repeat(40), "f".repeat(40))
    }

    #[test]
    fn refuses_protected_destinations_including_mixed_updates_and_deletion() {
        let safe = row("refs/heads/main", "refs/tags/main");
        assert_eq!(check(safe.as_bytes()), Ok(()));
        for protected in ["refs/heads/main", "REFS/HEADS/MaSTeR"] {
            let batch = format!("{safe}{}", row("(delete)", protected));
            assert_eq!(check(batch.as_bytes()), Err(GuardError::ProtectedBranch));
        }
    }

    #[test]
    fn refuses_incomplete_malformed_and_oversized_evidence() {
        let safe = row("HEAD~1", "refs/heads/topic");
        assert_eq!(check(&b""[..]), Ok(()));
        assert_eq!(check(safe.trim_end().as_bytes()), Err(GuardError::InvalidInput));
        assert_eq!(check(&b"HEAD branch\n"[..]), Err(GuardError::InvalidInput));
        assert_eq!(check(&vec![b'x'; MAX_INPUT + 1][..]), Err(GuardError::InvalidInput));
    }
}
