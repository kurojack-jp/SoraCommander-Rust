//! Decoder for the bounded SHA-1 Git index subset used by the snapshot migration.
//! Returned paths are Git byte strings. Opening a working-tree path requires a
//! separate authorization and Windows path check.

use crate::sha1_matches;

pub const MAX_INDEX_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_ENTRIES: usize = 16_384;
pub(crate) const MAX_PATH_BYTES: usize = 4096;
const HEADER_BYTES: usize = 12;
const ENTRY_BYTES: usize = 62;
const OID_BYTES: usize = 20;
const NAME_MASK: u16 = 0x0fff;

#[derive(Debug, PartialEq, Eq)]
pub enum IndexError {
    Invalid,
    Unsupported,
    LimitExceeded,
}

#[derive(Debug, PartialEq, Eq)]
pub struct IndexEntry<'a> {
    pub path: &'a [u8],
    pub executable: bool,
    pub oid: [u8; OID_BYTES],
}

pub(crate) fn valid_component(part: &[u8]) -> bool {
    !part.is_empty() && part != b"." && part != b".." && !part.eq_ignore_ascii_case(b".git")
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("fixed-width index field"))
}

fn split_entry(bytes: &[u8]) -> Result<(IndexEntry<'_>, &[u8]), IndexError> {
    let (fields, names) = bytes.split_at_checked(ENTRY_BYTES).ok_or(IndexError::Invalid)?;
    let executable = match be_u32(&fields[24..28]) {
        0o100644 => false,
        0o100755 => true,
        _ => return Err(IndexError::Unsupported),
    };
    let oid: [u8; OID_BYTES] = fields[40..60].try_into().expect("fixed-width object ID");
    let flags = u16::from_be_bytes([fields[60], fields[61]]);
    if flags & !NAME_MASK != 0 || oid == [0; OID_BYTES] {
        return Err(IndexError::Unsupported);
    }
    let path_len = names.iter().take(MAX_PATH_BYTES + 1).position(|&byte| byte == 0)
        .ok_or(if names.len() > MAX_PATH_BYTES { IndexError::LimitExceeded } else { IndexError::Invalid })?;
    let path = &names[..path_len];
    if usize::from(flags) != path_len.min(usize::from(NAME_MASK))
        || path.split(|&byte| byte == b'/').any(|part| !valid_component(part))
    {
        return Err(IndexError::Invalid);
    }
    let full_len = (ENTRY_BYTES + path_len + 1).next_multiple_of(8);
    let (entry_bytes, rest) = bytes.split_at_checked(full_len).ok_or(IndexError::Invalid)?;
    if entry_bytes[ENTRY_BYTES + path_len..].iter().any(|&byte| byte != 0) {
        return Err(IndexError::Invalid);
    }
    Ok((IndexEntry { path, executable, oid }, rest))
}

fn check_extensions(mut tail: &[u8]) -> Result<(), IndexError> {
    while !tail.is_empty() {
        let (header, data) = tail.split_at_checked(8).ok_or(IndexError::Invalid)?;
        if !header[0].is_ascii_uppercase() {
            return Err(IndexError::Unsupported);
        }
        tail = data.get(be_u32(&header[4..8]) as usize..).ok_or(IndexError::Invalid)?;
    }
    Ok(())
}

/// Decode a version 2 SHA-1 index containing ordinary stage-zero files.
/// The full checksum, entry framing, byte ordering and extension bounds must
/// all pass before any entries are returned.
pub fn decode_v2_sha1(bytes: &[u8]) -> Result<Vec<IndexEntry<'_>>, IndexError> {
    if bytes.len() > MAX_INDEX_BYTES {
        return Err(IndexError::LimitExceeded);
    }
    if bytes.len() < HEADER_BYTES + OID_BYTES || &bytes[..4] != b"DIRC" {
        return Err(IndexError::Invalid);
    }
    if be_u32(&bytes[4..8]) != 2 {
        return Err(IndexError::Unsupported);
    }
    let count = be_u32(&bytes[8..12]) as usize;
    if count > MAX_ENTRIES {
        return Err(IndexError::LimitExceeded);
    }
    let (body, checksum) = bytes.split_at(bytes.len() - OID_BYTES);
    let mut tail = &body[HEADER_BYTES..];
    if count > tail.len() / 64 {
        return Err(IndexError::Invalid);
    }
    if !sha1_matches(body, checksum) {
        return Err(IndexError::Invalid);
    }

    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let (entry, rest) = split_entry(tail)?;
        if entries.last().is_some_and(|previous: &IndexEntry<'_>| previous.path >= entry.path) {
            return Err(IndexError::Invalid);
        }
        entries.push(entry);
        tail = rest;
    }
    check_extensions(tail)?;
    Ok(entries)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sha1_checked::Sha1;

    // Git update-index --add --cacheinfo, with three synthetic paths and the
    // empty-blob SHA-1. These bytes came from Git, independently of the decoder.
    const ORACLE: &str = concat!(
        "444952430000000200000003",
        "000000000000000000000000000000000000000000000000000081a4000000000000000000000000",
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c539100014100",
        "000000000000000000000000000000000000000000000000000081ed000000000000000000000000",
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391000261620000000000000000",
        "000000000000000000000000000000000000000000000000000081a4000000000000000000000000",
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c53910003642f7a00000000000000",
        "5bfc5ff1c501c8d83480fd548262b922f2886ed3",
    );
    const END: usize = 220;

    pub(crate) fn git_index() -> Vec<u8> {
        (0..ORACLE.len()).step_by(2)
            .map(|index| u8::from_str_radix(&ORACLE[index..index + 2], 16).unwrap())
            .collect()
    }

    fn signed(body: &[u8]) -> Vec<u8> {
        let mut bytes = body.to_vec();
        bytes.extend_from_slice(Sha1::try_digest(body).hash());
        bytes
    }

    #[test]
    fn decodes_git_generated_index() {
        let bytes = git_index();
        assert_eq!(bytes.len(), END + OID_BYTES);
        let entries = decode_v2_sha1(&bytes).unwrap();
        let paths: Vec<_> = entries.iter().map(|entry| (entry.path, entry.executable)).collect();
        assert_eq!(paths, [(b"A".as_slice(), false), (b"ab", true), (b"d/z", false)]);
        for entry in entries {
            assert_eq!(entry.oid, [
                0xe6, 0x9d, 0xe2, 0x9b, 0xb2, 0xd1, 0xd6, 0x43, 0x4b, 0x8b,
                0x29, 0xae, 0x77, 0x5a, 0xd8, 0xc2, 0xe4, 0x8c, 0x53, 0x91,
            ]);
        }
    }

    #[test]
    fn supports_empty_index_and_bounds_optional_extensions() {
        let bytes = signed(b"DIRC\0\0\0\x02\0\0\0\0");
        let header = &bytes[..HEADER_BYTES];
        assert_eq!(decode_v2_sha1(&bytes), Ok(Vec::new()));
        let optional = [header, b"TREE\0\0\0\x01\0"].concat();
        assert_eq!(decode_v2_sha1(&signed(&optional)), Ok(Vec::new()));
        assert_eq!(decode_v2_sha1(&signed(&optional[..optional.len() - 1])), Err(IndexError::Invalid));
        let split = [header, b"link\0\0\0\0"].concat();
        assert_eq!(decode_v2_sha1(&signed(&split)), Err(IndexError::Unsupported));
    }

    #[test]
    fn refuses_checksum_damage_and_truncation() {
        let mut bytes = git_index();
        bytes[END] ^= 1;
        assert_eq!(decode_v2_sha1(&bytes), Err(IndexError::Invalid));
        let bytes = git_index();
        for end in 0..bytes.len() {
            assert!(decode_v2_sha1(&bytes[..end]).is_err(), "prefix at {end}");
        }
    }

    #[test]
    fn refuses_invalid_entry_framing_and_order() {
        let bytes = git_index();
        for (offset, value) in [(73, 2), (75, b'x'), (140, 1), (141, b'A')] {
            let mut body = bytes[..END].to_vec();
            body[offset] = value;
            assert_eq!(decode_v2_sha1(&signed(&body)), Err(IndexError::Invalid), "offset {offset}");
        }
        let mut body = bytes[..END].to_vec();
        body[74] = b'z';
        assert_eq!(decode_v2_sha1(&signed(&body)), Err(IndexError::Invalid));
        let first = &bytes[12..76];
        let duplicate = [&bytes[..12], first, first, &bytes[148..END]].concat();
        assert_eq!(decode_v2_sha1(&signed(&duplicate)), Err(IndexError::Invalid));
        let short_padding = &bytes[..END - 1];
        assert_eq!(decode_v2_sha1(&signed(short_padding)), Err(IndexError::Invalid));
    }

    #[test]
    fn refuses_nonstandard_modes_flags_and_version() {
        let bytes = git_index();
        for (offset, value) in [(7, 4), (38, 0xa0), (72, 0x10), (72, 0x40), (72, 0x80)] {
            let mut body = bytes[..END].to_vec();
            body[offset] = value;
            assert_eq!(decode_v2_sha1(&signed(&body)), Err(IndexError::Unsupported));
        }
    }

    #[test]
    fn refuses_excessive_declared_counts_and_file_sizes() {
        let bytes = git_index();
        for (count, error) in [(u32::MAX, IndexError::LimitExceeded), (4, IndexError::Invalid)] {
            let mut body = bytes[..END].to_vec();
            body[8..12].copy_from_slice(&count.to_be_bytes());
            assert_eq!(decode_v2_sha1(&signed(&body)), Err(error));
        }
        assert_eq!(decode_v2_sha1(&vec![0; MAX_INDEX_BYTES + 1]), Err(IndexError::LimitExceeded));
    }
}
