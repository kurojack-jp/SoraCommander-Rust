use std::{
    fs::OpenOptions,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::GENERIC_WRITE,
    Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
    System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_MOUNT_POINT},
};

use super::*;
use crate::read_files::{ReadRoots, broker_file_boundary::{ReplaceFailure, TextReplacement}};

use super::patch_cases::digest;

fn path(value: &Path) -> &str { value.to_str().expect("synthetic Unicode Windows path") }

fn scope(full: &Scratch, read_only: &[String]) -> FullAccessRoots {
    FullAccessRoots::from_paths(&[path(&full.root).into()], read_only).expect("synthetic file roots")
}

fn approved() -> ReviewFixture { ReviewFixture::new(|_| Ok(DialogDecision::Approve)) }

#[test]
#[ignore = "native staged replacement on an isolated file with its inherited ACL"]
fn staged_replace_verifies_hash_and_changes_the_file_identity() {
    let scratch = Scratch::new();
    let target = scratch.expect_file("Patch.rs");
    let before = "old\r\n";
    let after = "new & 合成\r\n";
    fs::write(&target, before).unwrap();
    let roots = scope(&scratch, &[]);
    let write_path = WritePath::parse(path(&target)).unwrap();
    let reviewed = roots.snapshot_text(&write_path).unwrap();
    assert_eq!(reviewed.content, before);
    let old = digest(before);
    let new = digest(after);
    let replacement = TextReplacement { content: after.as_bytes(), old_sha256: &old, new_sha256: &new };

    let wrong_hash = TextReplacement { new_sha256: &old, ..replacement };
    assert_eq!(roots.replace_text(&write_path, &reviewed.version, &wrong_hash, || true), Err(ReplaceFailure::NotStarted));
    assert_eq!(fs::read(&target).unwrap(), before.as_bytes());
    assert_eq!(fs::read_dir(&scratch.root).unwrap().count(), 1);

    assert_eq!(roots.replace_text(&write_path, &reviewed.version, &replacement, || true), Ok(()));
    let replaced = roots.snapshot_text(&write_path).unwrap();
    assert_eq!(replaced.content.as_bytes(), after.as_bytes());
    assert_eq!(digest(&replaced.content), new);
    assert!(!reviewed.version.same_file(&replaced.version));
    assert_eq!(fs::read_dir(&scratch.root).unwrap().count(), 1);

    let review = ReviewFixture::new(|_| panic!("source preview under target reached a fake dialog"));
    assert_eq!(apply_patch(&roots, &review.review, path(&target), "new", "other", &new), expected_rejection());
    assert_eq!(fs::read(&target).unwrap(), after.as_bytes());
}

#[test]
#[ignore = "native exclusive create and staged edit of an isolated disposable text file"]
fn text_pilot_boundary_creates_and_replaces_verified_bytes() {
    let scratch = Scratch::new();
    let target = scratch.expect_file("owner-edit-pilot-native.txt");
    let write_path = WritePath::parse(path(&target)).unwrap();
    let roots = scope(&scratch, &[]);
    let before = "old\t合成\r\n";
    let old_sha256 = digest(before);
    let (held, _) = roots.absent_file_target(&write_path).unwrap();
    held.create_file(before.as_bytes(), &old_sha256).unwrap();
    drop(held);
    assert!(roots.absent_file_target(&write_path).is_err());
    let original = roots.snapshot_text(&write_path).unwrap();
    assert_eq!(original.content, before);
    assert_eq!(digest(&original.content), old_sha256);

    let after = "new\t合成\r\n";
    let new_sha256 = digest(after);
    let replacement = TextReplacement { content: after.as_bytes(), old_sha256: &old_sha256, new_sha256: &new_sha256 };
    assert_eq!(roots.replace_text(&write_path, &original.version, &replacement, || true), Ok(()));
    let replaced = roots.snapshot_text(&write_path).unwrap();
    assert_eq!(replaced.content.as_bytes(), after.as_bytes());
    assert_eq!(digest(&replaced.content), new_sha256);
    assert!(!original.version.same_file(&replaced.version));
    assert_eq!(fs::read_dir(&scratch.root).unwrap().count(), 1);
}

#[test]
#[ignore = "native identity change while the sibling is staged on an isolated root"]
fn destination_swapped_before_final_handle_check_is_refused_and_stage_is_removed() {
    let scratch = Scratch::new();
    let target = scratch.expect_file("Target.rs");
    let original = scratch.expect_file("Original.rs");
    let other = scratch.expect_file("Other.rs");
    fs::write(&target, "reviewed").unwrap();
    fs::write(&other, "substitute").unwrap();
    let roots = scope(&scratch, &[]);
    let write_path = WritePath::parse(path(&target)).unwrap();
    let reviewed = roots.snapshot_text(&write_path).unwrap();
    let replacement = TextReplacement {
        content: b"new", old_sha256: &digest("reviewed"), new_sha256: &digest("new"),
    };
    let calls = std::cell::Cell::new(0);
    assert_eq!(roots.replace_text(&write_path, &reviewed.version, &replacement, || {
        assert_eq!(calls.replace(1), 0);
        fs::rename(&target, &original).unwrap();
        fs::rename(&other, &target).unwrap();
        true
    }), Err(ReplaceFailure::NotStarted));
    assert_eq!(calls.get(), 1);
    assert_eq!(fs::read(&original).unwrap(), b"reviewed");
    assert_eq!(fs::read(&target).unwrap(), b"substitute");
    assert_eq!(fs::read_dir(&scratch.root).unwrap().count(), 2);
}

#[test]
#[ignore = "native replacement refused by a held destination on an isolated root"]
fn failed_rename_removes_the_verified_stage_and_preserves_the_destination() {
    let scratch = Scratch::new();
    let target = scratch.expect_file("Target.rs");
    let before = "reviewed";
    let after = "replacement";
    fs::write(&target, before).unwrap();
    let roots = scope(&scratch, &[]);
    let write_path = WritePath::parse(path(&target)).unwrap();
    let reviewed = roots.snapshot_text(&write_path).unwrap();
    let replacement = TextReplacement {
        content: after.as_bytes(), old_sha256: &digest(before), new_sha256: &digest(after),
    };
    let blocker = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&target)
        .expect("open synthetic destination without delete sharing");
    let result = roots.replace_text(&write_path, &reviewed.version, &replacement, || true);
    drop(blocker);

    assert_eq!(result, Err(ReplaceFailure::OutcomeUnknown),
        "expected Windows to refuse rename while the destination was held without delete sharing");
    assert_eq!(fs::read(&target).unwrap(), before.as_bytes());
    assert!(!fs::read_dir(&scratch.root).unwrap().any(|entry| {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        name.starts_with(".sora-next-") && name.ends_with(".tmp")
    }), "staged sibling remained after the failed rename");
}

#[test]
#[ignore = "native junction rejection on isolated fixtures"]
fn text_snapshot_refuses_a_junction() {
    let scratch = Scratch::new();
    let outside = Scratch::new();
    let junction = scratch.record("Junction", Entry::Junction);
    fs::create_dir(&junction).unwrap();
    fs::write(outside.expect_file("Other.rs"), "untouched").unwrap();
    make_junction(&junction, &outside.root).expect("create synthetic junction");
    let roots = scope(&scratch, &[]);
    assert!(roots.check_cwd(path(&junction)).is_err());
    let through_junction = WritePath::parse(path(&junction.join("Other.rs"))).unwrap();
    assert!(roots.snapshot_text(&through_junction).is_err());
    assert_eq!(fs::read(outside.root.join("Other.rs")).unwrap(), b"untouched");
    assert_eq!(fs::read_dir(&scratch.root).unwrap().count(), 1);
}

#[test]
#[ignore = "native file effects on isolated fixtures with a fake Owner dialog"]
fn creates_and_verifies_utf8_and_renames_within_and_between_directories() {
    let files = Scratch::new();
    let roots = scope(&files, &[]);
    let review = approved();
    let dir = files.expect_directory("NewDir");
    let original = files.expect_file("New.txt");
    let first_move = files.expect_file("Renamed.txt");
    let second_move = files.expect_file(r"NewDir\Moved.txt");
    let text = "合成 & 😀";
    let created = json!({"status":"CREATED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"});
    let moved = json!({"status":"MOVED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"});

    assert_eq!(apply(&roots, &review.review, Operation::Directory(path(&dir))), created);
    assert!(fs::symlink_metadata(&dir).unwrap().is_dir());
    assert_eq!(apply(&roots, &review.review, Operation::Create { path: path(&original), content: text }), created);
    let read = ReadRoots::from_args(["--read-root".into(), path(&files.root).into()]).unwrap();
    assert_eq!(read.read_text(path(&original), MAX_READ_BYTES).unwrap(),
        json!({"content":text,"bytes":text.len(),"sha256":hex_digest(&Sha256::digest(text.as_bytes()))}));
    let identity = roots.inspect_move_source(&WritePath::parse(path(&original)).unwrap()).unwrap();

    for (source, destination) in [(&original, &first_move), (&first_move, &second_move)] {
        assert_eq!(apply(&roots, &review.review, Operation::Move {
            source: path(source), destination: path(destination),
        }), moved, "relative rename must succeed with the verified destination parent");
        assert_eq!(fs::symlink_metadata(source).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(roots.inspect_move_source(&WritePath::parse(path(destination)).unwrap()).is_ok_and(|value| value == identity));
        assert_eq!(fs::read(destination).unwrap(), text.as_bytes());
    }
}

struct Collision<'a> {
    roots: &'a FullAccessRoots,
    destination: &'a Path,
    attempts: AtomicUsize,
}

impl Files for Collision<'_> {
    type Identity = Fingerprint;
    type Target = HeldTarget;
    type Source = HeldSource;

    fn absent(&self, path: &WritePath) -> Result<(HeldTarget, Fingerprint), &'static str> { self.roots.absent(path) }
    fn inspect_source(&self, path: &WritePath) -> Result<Fingerprint, &'static str> { self.roots.inspect_source(path) }
    fn hold_source(&self, path: &WritePath) -> Result<(HeldSource, Fingerprint), &'static str> { self.roots.hold_source(path) }
    fn create_directory(&self, _: &HeldTarget) -> Result<(), &'static str> { panic!("unexpected directory create") }
    fn create_file(&self, _: &HeldTarget, _: &[u8], _: &str) -> Result<(), &'static str> { panic!("unexpected file create") }

    fn move_file(&self, target: &HeldTarget, source: HeldSource, identity: &Fingerprint) -> Rename {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        // Introduce the entry after the approved absence recheck and just
        // before the live rename. This reaches ReplaceIfExists = FALSE.
        let mut destination = OpenOptions::new().write(true).create_new(true).open(self.destination).unwrap();
        std::io::Write::write_all(&mut destination, b"existing fixture").unwrap();
        drop(destination);
        self.roots.move_file(target, source, identity)
    }
}

#[test]
#[ignore = "native rename collision on isolated fixtures with a fake Owner dialog"]
fn a_destination_created_after_absence_check_survives_the_rename() {
    let files = Scratch::new();
    let roots = scope(&files, &[]);
    let review = approved();
    let source = files.expect_file("Source.txt");
    let destination = files.expect_file("Destination.txt");
    fs::write(&source, b"source fixture").unwrap();
    let original = roots.inspect_move_source(&WritePath::parse(path(&source)).unwrap()).unwrap();
    let collision = Collision { roots: &roots, destination: &destination, attempts: AtomicUsize::new(0) };
    assert_eq!(run(&collision, &review.review, Operation::Move {
        source: path(&source), destination: path(&destination),
    }), expected_rejection());
    assert_eq!(collision.attempts.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read(&source).unwrap(), b"source fixture");
    assert_eq!(fs::read(&destination).unwrap(), b"existing fixture");
    assert!(roots.inspect_move_source(&WritePath::parse(path(&source)).unwrap()).is_ok_and(|value| value == original));
}

#[test]
#[ignore = "native local root and junction checks on isolated fixtures"]
fn rejects_unwritable_roots_missing_parents_existing_entries_and_junctions() {
    let files = Scratch::new();
    let read_only = Scratch::new();
    let outside = Scratch::new();
    let roots = scope(&files, &[path(&read_only.root).into()]);
    let windows = Arc::new(AtomicUsize::new(0));
    let opened = windows.clone();
    let review = ReviewFixture::new(move |_| {
        opened.fetch_add(1, Ordering::Relaxed);
        Ok(DialogDecision::Deny)
    });

    let junction = files.record("Junction", Entry::Junction);
    fs::create_dir(&junction).unwrap();
    make_junction(&junction, &outside.root).expect("create synthetic junction");
    let existing = files.expect_file("Existing.txt");
    fs::write(&existing, b"existing fixture").unwrap();
    for target in [
        read_only.root.join("New.txt"), outside.root.join("New.txt"), files.root.join(r"Missing\New.txt"),
        junction.join("New.txt"), existing.clone(), files.root.join("existing.txt"),
    ] {
        assert_eq!(apply(&roots, &review.review, Operation::Directory(path(&target))), expected_rejection());
    }
    assert_eq!(windows.load(Ordering::Relaxed), 0);
    assert_eq!(fs::read(&existing).unwrap(), b"existing fixture");
    assert_eq!(fs::symlink_metadata(outside.root.join("New.txt")).unwrap_err().kind(), io::ErrorKind::NotFound);
}

fn make_junction(junction: &Path, target: &Path) -> io::Result<()> {
    let directory = OpenOptions::new().access_mode(GENERIC_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(junction)?;
    let print: Vec<_> = target.as_os_str().encode_wide().collect();
    let substitute: Vec<_> = r"\??\".encode_utf16().chain(print.iter().copied()).collect();
    let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
    let print_len = u16::try_from(print.len() * 2).unwrap();
    let print_offset = substitute_len + 2;
    let data_len = 8 + print_offset + print_len + 2;
    let mut buffer = Vec::new();
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for field in [data_len, 0, 0, substitute_len, print_offset, print_len] {
        buffer.extend(field.to_le_bytes());
    }
    for unit in substitute.into_iter().chain(Some(0)).chain(print).chain(Some(0)) {
        buffer.extend(unit.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: the isolated fixture handle, exact mount-point record and output
    // count remain live for this synchronous call.
    if unsafe {
        DeviceIoControl(directory.as_raw_handle(), FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(), buffer.len() as u32, null_mut(), 0, &mut returned, null_mut())
    } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
