//! Return bounded local PNG/JPEG data without decoding it.
use super::{BoundaryResult, EntryKind, ReadRoots, hex_digest, read_all, stamp};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8192;
const MAX_PIXELS: u64 = 16_000_000;
const NOT_IMAGE: &str = "NOT_IMAGE";
const IMAGE_TOO_LARGE: &str = "IMAGE_TOO_LARGE";
const IMAGE_DIMENSIONS: &str = "IMAGE_DIMENSIONS_EXCEEDED";

fn dims(width: u32, height: u32) -> BoundaryResult<(u32, u32)> {
    if width == 0 || height == 0 {
        return Err(NOT_IMAGE);
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(IMAGE_DIMENSIONS);
    }
    Ok((width, height))
}

fn png_dimensions(data: &[u8]) -> BoundaryResult<(u32, u32)> {
    let mut chunks = &data[8..];
    let mut dimensions = None;
    let mut seen_data = false;
    let mut ended_data = false;
    while chunks.len() >= 12 {
        let len = u32::from_be_bytes(chunks[..4].try_into().unwrap()) as usize;
        if len > chunks.len() - 12 {
            return Err(NOT_IMAGE);
        }
        let kind = &chunks[4..8];
        if dimensions.is_none() && kind != b"IHDR" {
            return Err(NOT_IMAGE);
        }
        if kind != b"IDAT" && seen_data {
            ended_data = true;
        }
        match kind {
            b"IHDR" if dimensions.is_none() && len == 13 => {
                let width = u32::from_be_bytes(chunks[8..12].try_into().unwrap());
                let height = u32::from_be_bytes(chunks[12..16].try_into().unwrap());
                dimensions = Some(dims(width, height)?);
            }
            b"IDAT" if !ended_data => seen_data = true,
            b"IEND" if len == 0 && seen_data && chunks.len() == 12 => {
                return dimensions.ok_or(NOT_IMAGE);
            }
            b"IHDR" | b"IDAT" | b"IEND" | b"acTL" | b"fcTL" | b"fdAT" => return Err(NOT_IMAGE),
            _ => (),
        }
        chunks = &chunks[12 + len..];
    }
    Err(NOT_IMAGE)
}

fn jpeg_dimensions(data: &[u8]) -> BoundaryResult<(u32, u32)> {
    let mut pos = 2;
    let mut inside_scan = false;
    let mut saw_scan = false;
    let mut dimensions = None;
    let mut components = 0;
    while pos < data.len() {
        if inside_scan {
            let next = data[pos..].iter().position(|&byte| byte == 0xff).ok_or(NOT_IMAGE)?;
            pos += next;
        }
        if data.get(pos) != Some(&0xff) {
            return Err(NOT_IMAGE);
        }
        while data.get(pos) == Some(&0xff) {
            pos += 1;
        }
        let marker = *data.get(pos).ok_or(NOT_IMAGE)?;
        pos += 1;
        if inside_scan && matches!(marker, 0x00 | 0xd0..=0xd7) {
            continue;
        }
        inside_scan = false;
        if marker == 0xd9 {
            return if saw_scan && pos == data.len() { dimensions.ok_or(NOT_IMAGE) } else { Err(NOT_IMAGE) };
        }
        if matches!(marker, 0x00 | 0x01 | 0xd0..=0xd8 | 0xdc | 0xde | 0xdf) {
            return Err(NOT_IMAGE);
        }
        let length = data.get(pos..pos + 2).ok_or(NOT_IMAGE)?;
        let length = u16::from_be_bytes(length.try_into().unwrap()) as usize;
        if length < 2 || length > data.len() - pos {
            return Err(NOT_IMAGE);
        }
        let segment = &data[pos + 2..pos + length];
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if dimensions.is_some() || segment.len() < 6 {
                return Err(NOT_IMAGE);
            }
            components = usize::from(segment[5]);
            if !(1..=4).contains(&components) || 6 + 3 * components != segment.len() {
                return Err(NOT_IMAGE);
            }
            let width = u16::from_be_bytes(segment[3..5].try_into().unwrap());
            let height = u16::from_be_bytes(segment[1..3].try_into().unwrap());
            dimensions = Some(dims(u32::from(width), u32::from(height))?);
        } else if marker == 0xda {
            let count = usize::from(*segment.first().ok_or(NOT_IMAGE)?);
            if dimensions.is_none() || count == 0 || count > components || 4 + 2 * count != segment.len() {
                return Err(NOT_IMAGE);
            }
            saw_scan = true;
            inside_scan = true;
        }
        pos += length;
    }
    Err(NOT_IMAGE)
}

impl ReadRoots {
    pub fn read_image(&self, path: &str) -> BoundaryResult<(Value, Vec<u8>, &'static str)> {
        // Match the reference image tool's explicit short-name exclusion.
        if path.as_bytes().windows(2).any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit()) {
            return Err("PATH_NOT_ALLOWED");
        }
        let (walk, file) = self.open_target(path, EntryKind::File).map_err(|_| "PATH_NOT_ALLOWED")?;
        let (size, _) = stamp(&file).map_err(|_| "PATH_NOT_ALLOWED")?;
        if size > MAX_IMAGE_BYTES as u64 {
            return Err(IMAGE_TOO_LARGE);
        }
        let (raw, _, _) = Self::read_opened(walk, file, MAX_IMAGE_BYTES, IMAGE_TOO_LARGE, read_all)
            .map_err(|error| if error == IMAGE_TOO_LARGE { error } else {
                "FILE_CHANGED"
            })?;
        let (format, mime, (width, height)) = if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
            ("PNG", "image/png", png_dimensions(&raw)?)
        } else if raw.starts_with(b"\xff\xd8\xff") {
            ("JPEG", "image/jpeg", jpeg_dimensions(&raw)?)
        } else {
            return Err(NOT_IMAGE);
        };
        Ok((json!({
            "path": path, "bytes": raw.len(), "sha256": hex_digest(&Sha256::digest(&raw)),
            "format": format, "width": width, "height": height,
            "view": "Call image(item) on the image element of content_items to see it."
        }), raw, mime))
    }
}
