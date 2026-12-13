//! ZIP32/DEFLATE writer and read-back verifier for the fixed Builder package.
use flate2::{Compression, Crc, read::DeflateDecoder, write::DeflateEncoder};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Seek, SeekFrom, Write};

const LOCAL: u32 = 0x04034b50;
const CENTRAL: u32 = 0x02014b50;
const END: u32 = 0x06054b50;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "ZIP contents or bounds differ from the manifest")
}

fn u16_field(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

fn u32_field(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

struct Member {
    name: &'static str,
    offset: u32,
    uncompressed: u32,
    compressed: u32,
    crc: u32,
    digest: String,
}

impl Member {
    fn common_header(&self, bytes: &mut Vec<u8>) {
        for field in [20, 0x0800, 8, 0, 0x0021] {
            // Version 2.0, UTF-8 names, raw DEFLATE, 1980-01-01.
            u16_field(bytes, field);
        }
        for field in [self.crc, self.compressed, self.uncompressed] {
            u32_field(bytes, field);
        }
        u16_field(bytes, self.name.len() as u16);
        u16_field(bytes, 0); // Extra fields.
    }

    fn local_header(&self) -> Vec<u8> {
        let mut bytes = LOCAL.to_le_bytes().to_vec();
        self.common_header(&mut bytes);
        bytes.extend_from_slice(self.name.as_bytes());
        bytes
    }

    fn central_header(&self) -> Vec<u8> {
        let mut bytes = CENTRAL.to_le_bytes().to_vec();
        u16_field(&mut bytes, 20);
        self.common_header(&mut bytes);
        for field in [0, 0, 0] { // Comment, disk number, internal attributes.
            u16_field(&mut bytes, field);
        }
        u32_field(&mut bytes, 0);
        u32_field(&mut bytes, self.offset);
        bytes.extend_from_slice(self.name.as_bytes());
        bytes
    }
}

fn stream_member(input: &mut dyn Read, output: &mut dyn Write, size: usize) -> io::Result<(String, u32)> {
    let mut buffer = [0u8; 64 * 1024];
    let mut length = 0;
    let mut digest = Sha256::new();
    let mut crc = Crc::new();
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        length += count;
        if length > size {
            return Err(invalid());
        }
        let chunk = &buffer[..count];
        output.write_all(chunk)?;
        digest.update(chunk);
        crc.update(chunk);
    }
    if length != size {
        return Err(invalid());
    }
    Ok((super::hex_digest(&digest.finalize()), crc.sum()))
}

pub(super) struct Archive<'a, W> {
    file: &'a mut W,
    members: Vec<Member>,
}

impl<'a, W: Write + Seek> Archive<'a, W> {
    pub(super) fn new(file: &'a mut W) -> Self {
        Self { file, members: Vec::new() }
    }

    pub(super) fn add(&mut self, name: &'static str, input: &mut dyn Read, size: usize) -> io::Result<&str> {
        let offset = u32::try_from(self.file.stream_position()?).map_err(|_| invalid())?;
        let uncompressed = u32::try_from(size).map_err(|_| invalid())?;
        let mut member = Member {
            name, offset, uncompressed, compressed: 0, crc: 0, digest: String::new(),
        };
        self.file.write_all(&member.local_header())?;
        let data_start = self.file.stream_position()?;
        let mut encoder = DeflateEncoder::new(&mut *self.file, Compression::default());
        (member.digest, member.crc) = stream_member(input, &mut encoder, size)?;
        encoder.finish()?;
        let end = self.file.stream_position()?;
        member.compressed = u32::try_from(end - data_start).map_err(|_| invalid())?;
        self.file.seek(SeekFrom::Start(u64::from(offset)))?;
        self.file.write_all(&member.local_header())?;
        self.file.seek(SeekFrom::Start(end))?;
        self.members.push(member);
        Ok(&self.members.last().unwrap().digest)
    }

    pub(super) fn finish(self) -> io::Result<ArchiveProof> {
        let offset = u32::try_from(self.file.stream_position()?).map_err(|_| invalid())?;
        let mut directory = Vec::new();
        let count = u16::try_from(self.members.len()).map_err(|_| invalid())?;
        for member in &self.members {
            directory.extend_from_slice(&member.central_header());
        }
        let size = u32::try_from(directory.len()).map_err(|_| invalid())?;
        u32_field(&mut directory, END);
        for field in [0, 0, count, count] {
            u16_field(&mut directory, field);
        }
        u32_field(&mut directory, size);
        u32_field(&mut directory, offset);
        u16_field(&mut directory, 0);
        self.file.write_all(&directory)?;
        self.file.flush()?;
        Ok(ArchiveProof { members: self.members, offset, directory })
    }
}

pub(super) struct ArchiveProof {
    members: Vec<Member>,
    offset: u32,
    directory: Vec<u8>,
}

fn expect_bytes(file: &mut impl Read, expected: &[u8]) -> io::Result<()> {
    let mut observed = vec![0; expected.len()];
    file.read_exact(&mut observed)?;
    if observed != expected {
        return Err(invalid());
    }
    Ok(())
}

impl ArchiveProof {
    pub(super) fn verify(&self, file: &mut (impl Read + Seek)) -> io::Result<()> {
        if file.seek(SeekFrom::End(0))? != u64::from(self.offset) + self.directory.len() as u64 {
            return Err(invalid());
        }
        for member in &self.members {
            file.seek(SeekFrom::Start(u64::from(member.offset)))?;
            expect_bytes(file, &member.local_header())?;
            let mut decoder = DeflateDecoder::new((&mut *file).take(u64::from(member.compressed)));
            let (digest, crc) = stream_member(&mut decoder, &mut io::sink(), member.uncompressed as usize)?;
            if digest != member.digest || crc != member.crc || decoder.total_in() != u64::from(member.compressed) {
                return Err(invalid());
            }
        }
        file.seek(SeekFrom::Start(u64::from(self.offset)))?;
        expect_bytes(file, &self.directory)
    }
}

#[cfg(test)]
mod tests {
    use super::Archive;
    use std::io::Cursor;

    #[test]
    fn reads_back_deflate_and_refuses_corruption_and_extra_bytes() {
        let mut file = Cursor::new(Vec::new());
        let mut archive = Archive::new(&mut file);
        let source = b"deterministic fixture payload";
        archive.add("tools/file.txt", &mut source.as_slice(), source.len()).unwrap();
        let proof = archive.finish().unwrap();
        proof.verify(&mut file).unwrap();
        let corrupt_at = 30 + "tools/file.txt".len();
        file.get_mut()[corrupt_at] ^= 0x40;
        assert!(proof.verify(&mut file).is_err());
        file.get_mut()[corrupt_at] ^= 0x40;
        file.get_mut().push(0);
        assert!(proof.verify(&mut file).is_err());
    }
}
