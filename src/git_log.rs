use super::{child, read, oid, NOT_REPO, PACKED_REFS_CAP};
use super::super::{BoundaryResult, EntryKind, ReadRoots, hex_digest};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use flate2::{Decompress, FlushDecompress, Status};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fs::File};

const OBJECT_LIMIT: usize = 512 * 1024;
const TOTAL_LIMIT: usize = 8 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 65536;
const BAD_OBJECT: &str = "INVALID_GIT_COMMIT_OBJECT";
const HIST_UNSUPPORTED: &str = "UNSUPPORTED_GIT_HISTORY";

fn existing(parent: &File, name: &str, kind: EntryKind) -> BoundaryResult<File> {
    child(parent, name, kind)?.ok_or(NOT_REPO)
}

fn deny_marker(directory: &File, name: &str) -> BoundaryResult<()> {
    if child(directory, name, EntryKind::Either)?.is_some() {
        return Err(HIST_UNSUPPORTED);
    }
    Ok(())
}

fn verify_object(raw: &[u8], id: &str) -> BoundaryResult<()> {
    let digest = match id.len() {
        40 => match sha1_checked::Sha1::try_digest(raw) {
            sha1_checked::CollisionResult::Ok(hash) => hex_digest(&hash),
            _ => return Err(BAD_OBJECT),
        },
        64 => hex_digest(&Sha256::digest(raw)),
        _ => return Err(BAD_OBJECT),
    };
    if digest != id {
        return Err(BAD_OBJECT);
    }
    Ok(())
}

pub(super) fn loose_commit(
    objects: &File, id: &str, compressed_budget: &mut usize, decoded_budget: &mut usize,
) -> BoundaryResult<Vec<u8>> {
    if oid(id).as_deref() != Some(id) {
        return Err(BAD_OBJECT);
    }
    let fanout = child(objects, &id[..2], EntryKind::Directory)?.ok_or("GIT_OBJECT_NOT_LOOSE")?;
    let file = child(&fanout, &id[2..], EntryKind::File)?.ok_or("GIT_OBJECT_NOT_LOOSE")?;
    let compressed = read(&file, OBJECT_LIMIT.min(*compressed_budget))?;
    *compressed_budget -= compressed.len();
    let limit = OBJECT_LIMIT.min(*decoded_budget);
    let mut data = vec![0; limit + 1];
    let mut decoder = Decompress::new(true);
    let status = decoder.decompress(&compressed, &mut data, FlushDecompress::Finish)
        .map_err(|_| BAD_OBJECT)?;
    if status != Status::StreamEnd || decoder.total_in() != compressed.len() as u64 {
        return Err(BAD_OBJECT);
    }
    let size = decoder.total_out() as usize;
    if size > limit {
        return Err("GIT_HISTORY_BYTE_LIMIT");
    }
    data.truncate(size);
    *decoded_budget -= size;
    verify_object(&data, id)?;
    Ok(data)
}

pub(super) struct Commit<'a> {
    parent: Option<String>,
    author: &'a str,
    date: String,
    pub(super) subject: String,
}

fn parse_identity(line: &str) -> BoundaryResult<(&str, String)> {
    let (identity, time) = line.rsplit_once("> ").ok_or(BAD_OBJECT)?;
    let (name, email) = identity.rsplit_once(" <").ok_or(BAD_OBJECT)?;
    let (time, tz) = time.split_once(' ').ok_or(BAD_OBJECT)?;
    let tz = tz.as_bytes();
    if tz.len() != 5 || !matches!(tz[0], b'+' | b'-')
        || !tz[1..].iter().all(u8::is_ascii_digit)
        || name.chars().any(char::is_control) || email.chars().any(char::is_control)
    {
        return Err(BAD_OBJECT);
    }
    let h = i32::from(tz[1] - b'0') * 10 + i32::from(tz[2] - b'0');
    let m = i32::from(tz[3] - b'0') * 10 + i32::from(tz[4] - b'0');
    if h > 23 || m > 59 {
        return Err(BAD_OBJECT);
    }
    let seconds = (h * 3600 + m * 60) * if tz[0] == b'-' { -1 } else { 1 };
    let offset = FixedOffset::east_opt(seconds).ok_or(BAD_OBJECT)?;
    let unix = time.parse::<i64>().map_err(|_| BAD_OBJECT)?;
    if !(-62_135_596_800..=253_402_300_799).contains(&unix) {
        return Err(BAD_OBJECT);
    }
    let date = DateTime::from_timestamp(unix, 0).ok_or(BAD_OBJECT)?
        .with_timezone(&offset);
    // Bound the supported year range before formatting to avoid calendar overflow.
    use chrono::Datelike;
    if !(1..=9999).contains(&date.year()) {
        return Err(BAD_OBJECT);
    }
    Ok((name.trim_ascii(), date.to_rfc3339_opts(SecondsFormat::Secs, true)))
}

fn commit(raw: &[u8], oid_len: usize) -> BoundaryResult<Commit<'_>> {
    let separator = raw.iter().position(|&b| b == 0).ok_or(BAD_OBJECT)?;
    let header = std::str::from_utf8(&raw[..separator]).map_err(|_| BAD_OBJECT)?;
    let declared = header.strip_prefix("commit ").ok_or(BAD_OBJECT)?;
    let payload = &raw[separator + 1..];
    if declared != payload.len().to_string() || payload.contains(&0) {
        return Err(BAD_OBJECT);
    }
    let body = std::str::from_utf8(payload).map_err(|_| BAD_OBJECT)?;
    let (headers, message) = body.split_once("\n\n").ok_or(BAD_OBJECT)?;
    let mut tree = false;
    let mut parent = None;
    let mut author = None;
    let mut committer = false;
    for line in headers.split('\n') {
        let (name, value) = line.split_once(' ').ok_or(BAD_OBJECT)?;
        match name {
            "tree" if !tree && value.len() == oid_len && oid(value).as_deref() == Some(value) => tree = true,
            "parent" if parent.is_none() && value.len() == oid_len => {
                parent = Some(oid(value).filter(|normalized| normalized == value).ok_or(BAD_OBJECT)?);
            }
            "parent" => return Err(HIST_UNSUPPORTED),
            "author" if author.is_none() => author = Some(parse_identity(value)?),
            "committer" if !committer => {
                parse_identity(value)?;
                committer = true;
            }
            "encoding" if value.eq_ignore_ascii_case("utf-8") => (),
            _ => return Err(HIST_UNSUPPORTED),
        }
    }
    let (author, date) = author.ok_or(BAD_OBJECT)?;
    if !tree || !committer {
        return Err(BAD_OBJECT);
    }
    let mut subject = String::new();
    for line in message.split('\n').map(|line| line.trim_ascii_end()) {
        if line.is_empty() {
            if subject.is_empty() {
                continue;
            }
            break;
        }
        if line.chars().any(|c| c.is_control() && c != '\t') {
            return Err(BAD_OBJECT);
        }
        if !subject.is_empty() {
            subject.push(' ');
        }
        subject.push_str(line);
    }
    Ok(Commit { parent, author, date, subject })
}

pub(super) fn linear_parent(raw: &[u8], oid_len: usize) -> BoundaryResult<Option<String>> {
    Ok(commit(raw, oid_len)?.parent)
}

pub(super) fn history_objects(git: &File) -> BoundaryResult<File> {
    for marker in ["shallow", "commondir", "gitdir", "reftable"] {
        deny_marker(git, marker)?;
    }
    let refs = existing(git, "refs", EntryKind::Directory)?;
    deny_marker(&refs, "replace")?;
    if let Some(packed) = child(git, "packed-refs", EntryKind::File)? {
        let data = read(&packed, PACKED_REFS_CAP)?;
        let refs = std::str::from_utf8(&data).map_err(|_| HIST_UNSUPPORTED)?;
        if refs.lines().any(|line| {
            line.split_once(' ').is_some_and(|(_, name)| name.starts_with("refs/replace/"))
        }) {
            return Err(HIST_UNSUPPORTED);
        }
    }
    if let Some(info) = child(git, "info", EntryKind::Directory)? {
        deny_marker(&info, "grafts")?;
    }
    let objects = existing(git, "objects", EntryKind::Directory)?;
    if let Some(info) = child(&objects, "info", EntryKind::Directory)? {
        deny_marker(&info, "alternates")?;
        deny_marker(&info, "http-alternates")?;
    }
    Ok(objects)
}

pub(super) fn history_rows(
    objects: &File, head: &str, limit: usize,
    mut format_row: impl FnMut(&str, &Commit<'_>) -> BoundaryResult<String>,
) -> BoundaryResult<String> {
    let mut current = head.to_owned();
    let mut seen = HashSet::with_capacity(limit);
    let mut output = String::new();
    let (mut raw_left, mut expanded_left) = (TOTAL_LIMIT, TOTAL_LIMIT);
    for _ in 0..limit {
        if !seen.insert(current.clone()) {
            return Err(BAD_OBJECT);
        }
        let raw = loose_commit(objects, &current, &mut raw_left, &mut expanded_left)?;
        let record = commit(&raw, current.len())?;
        let row = format_row(&current, &record)?;
        if output.len() + row.len() > OUTPUT_LIMIT {
            return Err("GIT_HISTORY_OUTPUT_LIMIT");
        }
        output.push_str(&row);
        let Some(parent) = record.parent else { break };
        current = parent;
    }
    Ok(output)
}

impl ReadRoots {
    pub fn git_log(&self, path: &str, limit: usize, paths: Option<&[String]>) -> BoundaryResult<Value> {
        if !(1..=200).contains(&limit) {
            return Err("INVALID_GIT_LOG_LIMIT");
        }
        if paths.is_some_and(|paths| !paths.is_empty()) {
            return Err("GIT_PATH_FILTER_UNSUPPORTED");
        }
        let (_walk, worktree) = self.open_target(path, EntryKind::Directory).map_err(|_| "PATH_NOT_ALLOWED")?;
        let git = existing(&worktree, ".git", EntryKind::Directory)?;
        let objects = history_objects(&git)?;
        let head = self.git_head(path)?;
        let id = head["head"].as_str().ok_or("GIT_HEAD_UNRESOLVED")?;
        let output = history_rows(&objects, id, limit, |current, record| {
            Ok(format!("{current}\t{}\t{}\t{}\n", record.author, record.date, record.subject))
        })?;
        if self.git_head(path)? != head {
            return Err(super::RACE);
        }
        Ok(json!({"content": output}))
    }
}
