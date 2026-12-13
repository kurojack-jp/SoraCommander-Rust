use std::{
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}},
    time::{Duration, Instant},
};

use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

use super::*;
use crate::{
    broker_runner::{JobManager, tests::fixture},
    broker_server::SessionWatch,
    launch_ledger::{LEDGER_NAME, LaunchLedger},
    owner_review::{DialogDecision, DialogError, DialogInput, FileDialogInput, OwnerDialog, PendingReviews},
};

#[path = "native_tests.rs"]
mod native;
#[path = "patch_tests.rs"]
mod patch_cases;
#[path = "pilot_tests.rs"]
mod pilot_cases;

const PATH: &str = r"D:\Synthetic\New.txt";
const SOURCE: &str = r"D:\Synthetic\Source.txt";
const TARGET: &str = r"D:\Synthetic\Other\Moved.txt";

struct FakeDialog<F>(F);

impl<F> OwnerDialog for FakeDialog<F>
where F: Fn(FileDialogInput<'_>) -> Result<DialogDecision, DialogError> + Send + Sync
{
    fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
        panic!("unexpected command dialog")
    }

    fn show_file(&self, input: FileDialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send))
        -> Result<DialogDecision, DialogError>
    {
        assert!(keep_open());
        (self.0)(input)
    }
}

struct ReviewFixture {
    review: OwnerReview,
    _scratch: Scratch,
}

impl ReviewFixture {
    fn new(respond: impl Fn(FileDialogInput<'_>) -> Result<DialogDecision, DialogError> + Send + Sync + 'static) -> Self {
        Self::with_watch(SessionWatch::ready_for_test(7), respond)
    }

    fn with_watch(
        watch: SessionWatch, respond: impl Fn(FileDialogInput<'_>) -> Result<DialogDecision, DialogError> + Send + Sync + 'static,
    ) -> Self {
        let scratch = Scratch::new();
        let ledger = LaunchLedger::open(scratch.expect_file(LEDGER_NAME)).expect("synthetic review fixture");
        let review = OwnerReview::for_test(
            Arc::new(PendingReviews::default()), JobManager::new(ledger), watch, FakeDialog(respond),
        );
        Self { review, _scratch: scratch }
    }
}

// The existing allocator makes a fresh ordinary directory under target. Each
// test registers exact fixture paths in parent-before-child order for cleanup.
struct Scratch {
    root: PathBuf,
    entries: Mutex<Vec<(PathBuf, Entry)>>,
}

#[derive(Clone, Copy)]
enum Entry { File, Directory, Junction }

impl Scratch {
    fn new() -> Self { Self { root: fixture(), entries: Mutex::default() } }

    fn record(&self, name: &str, entry: Entry) -> PathBuf {
        let path = self.root.join(name);
        assert!(path.starts_with(&self.root) && path != self.root);
        assert!(Path::new(name).components().all(|component| matches!(component, std::path::Component::Normal(_))));
        self.entries.lock().unwrap().push((path.clone(), entry));
        path
    }

    fn expect_file(&self, name: &str) -> PathBuf { self.record(name, Entry::File) }
    fn expect_directory(&self, name: &str) -> PathBuf { self.record(name, Entry::Directory) }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let root = fs::symlink_metadata(&self.root).expect("inspect synthetic fixture directory");
        assert!(root.is_dir() && root.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
        for (path, kind) in self.entries.get_mut().unwrap().iter().rev() {
            for parent in path.ancestors().skip(1).take_while(|parent| *parent != self.root) {
                let meta = fs::symlink_metadata(parent).expect("inspect synthetic fixture ancestor");
                assert!(meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0);
            }
            let meta = match fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => panic!("inspect synthetic fixture entry: {error}"),
            };
            let is_reparse = meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            match kind {
                Entry::File if meta.is_file() && !is_reparse => fs::remove_file(path),
                Entry::Directory if meta.is_dir() && !is_reparse => fs::remove_dir(path),
                Entry::Junction if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 && is_reparse =>
                    fs::remove_dir(path),
                _ => panic!("unexpected synthetic fixture entry type"),
            }.expect("remove registered synthetic fixture entry");
        }
        fs::remove_dir(&self.root).expect("remove empty synthetic fixture directory");
    }
}

#[derive(Clone)]
struct MemoryFiles(Arc<Mutex<MemoryState>>);

struct MemoryState {
    parent: u8,
    source: u8,
    allow_target: bool,
    target_exists: bool,
    fail_verification: bool,
    rename_refused: bool,
    effects: usize,
    saved: Vec<u8>,
    during_hold: Option<Box<dyn FnOnce() + Send>>,
}

impl MemoryFiles {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(MemoryState {
            parent: 1, source: 1, allow_target: true, target_exists: false, fail_verification: false,
            rename_refused: false, effects: 0, saved: Vec::new(), during_hold: None,
        })))
    }

    fn with<R>(&self, f: impl FnOnce(&mut MemoryState) -> R) -> R { f(&mut self.0.lock().unwrap()) }
}

impl Files for MemoryFiles {
    type Identity = u8;
    type Target = ();
    type Source = ();

    fn absent(&self, _: &WritePath) -> Result<((), u8), &'static str> {
        self.with(|s| if s.allow_target && !s.target_exists { Ok(((), s.parent)) } else { Err("fixture refusal") })
    }

    fn inspect_source(&self, _: &WritePath) -> Result<u8, &'static str> { Ok(self.with(|s| s.source)) }
    fn hold_source(&self, _: &WritePath) -> Result<((), u8), &'static str> {
        let (source, during_hold) = self.with(|s| (s.source, s.during_hold.take()));
        if let Some(during_hold) = during_hold { during_hold(); }
        Ok(((), source))
    }

    fn create_directory(&self, _: &()) -> Result<(), &'static str> {
        self.with(|s| {
            s.effects += 1;
            s.target_exists = true;
            if s.fail_verification { Err("synthetic private detail") } else { Ok(()) }
        })
    }

    fn create_file(&self, target: &(), bytes: &[u8], sha256: &str) -> Result<(), &'static str> {
        assert_eq!(sha256, hex_digest(&Sha256::digest(bytes)));
        self.with(|s| s.saved.extend_from_slice(bytes));
        self.create_directory(target)
    }

    fn move_file(&self, _: &(), _: (), _: &u8) -> Rename {
        self.with(|s| {
            s.effects += 1;
            if s.fail_verification {
                Rename::Uncertain
            } else if s.rename_refused {
                Rename::RefusedInPlace
            } else {
                Rename::Verified
            }
        })
    }
}

fn expected_rejection() -> Value {
    json!({"status":"REJECTED","outcome":"NOT_STARTED","error":"DevOperationFailed","retry_allowed":false})
}

fn expected_unknown() -> Value {
    json!({"status":"OUTCOME_UNKNOWN","outcome":"UNKNOWN","error":"DevOperationFailed","retry_allowed":false})
}

fn expected_review_error() -> Value {
    json!({"status":"ERROR","error":"ReviewUnavailable","write_outcome":"NOT_STARTED",
        "auto_retry":false,"required_action":"REPORT_AND_WAIT"})
}

fn expected_timeout(reason: &str) -> Value {
    json!({"status":"TIMED_OUT","stage":"FILE_GUI","reason":reason,"approval_state":"EXPIRED",
        "write_outcome":"NOT_STARTED","auto_retry":false,"required_action":"REPORT_AND_WAIT"})
}

#[test]
fn non_approvals_return_exact_replies_without_an_effect() {
    for (reply, evidence, expected) in [
        (Ok(DialogDecision::Deny), false, json!({"status":"DENIED","outcome":"NOT_STARTED"})),
        (Ok(DialogDecision::Closed), false, expected_timeout("CLOSED")),
        (Ok(DialogDecision::Expired), true, expected_timeout("EXPIRED")),
        (Ok(DialogDecision::Expired), false, expected_review_error()),
        (Ok(DialogDecision::Approve), true, expected_review_error()),
        (Err(DialogError::Unavailable), false, expected_review_error()),
        (Err(DialogError::Invalidated), false, expected_review_error()),
    ] {
        let files = MemoryFiles::new();
        let now = Instant::now();
        let advance = Arc::new(AtomicUsize::new(0));
        let dialog_clock = Arc::clone(&advance);
        let fixture = ReviewFixture::new(move |input: FileDialogInput<'_>| {
            assert_eq!(input.proposal, &FileProposal::Directory { path: PATH.into() });
            assert_eq!(input.deadline, now + Duration::from_secs(45));
            assert_eq!(input.review_id.len(), 16);
            if evidence { dialog_clock.store(45, Ordering::Release); }
            reply
        });
        let review = fixture.review.with_file_test_clock(move || {
            now + Duration::from_secs(advance.load(Ordering::Acquire) as u64)
        });
        assert_eq!(run(&files, &review, Operation::Directory(PATH)), expected);
        assert_eq!(files.with(|s| s.effects), 0);
        drop(review);
    }
}

#[test]
fn approve_uses_the_exact_reviewed_utf8_and_reports_each_success() {
    let content = "新規 & 😀\rsecond\n\tthird\r\nfourth";
    let files = MemoryFiles::new();
    let fixture = ReviewFixture::new(move |input: FileDialogInput<'_>| {
        assert_eq!(input.proposal, &FileProposal::Create {
            path: PATH.into(), content: content.into(), sha256: hex_digest(&Sha256::digest(content.as_bytes())),
        });
        Ok(DialogDecision::Approve)
    });
    assert_eq!(run(&files, &fixture.review, Operation::Create { path: PATH, content }),
        json!({"status":"CREATED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"}));
    assert!(files.with(|s| s.effects == 1 && s.saved == content.as_bytes()));

    let approved = ReviewFixture::new(|_| Ok(DialogDecision::Approve));
    assert_eq!(run(&MemoryFiles::new(), &approved.review, Operation::Directory(PATH)),
        json!({"status":"CREATED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"}));
    assert_eq!(run(&MemoryFiles::new(), &approved.review, Operation::Move { source: SOURCE, destination: TARGET }),
        json!({"status":"MOVED_LOCAL_DEV","outcome":"VERIFIED_LOCAL_DEV"}));
}

#[test]
fn create_review_accepts_the_complete_multiline_body_at_the_input_cap() {
    let content = "\n\t".repeat(MAX_READ_BYTES / 2);
    let expected = content.clone();
    let fixture = ReviewFixture::new(move |input| {
        let FileProposal::Create { content, .. } = input.proposal else { panic!("create proposal") };
        assert_eq!(content, &expected);
        Ok(DialogDecision::Deny)
    });
    let files = MemoryFiles::new();
    assert_eq!(run(&files, &fixture.review, Operation::Create { path: PATH, content: &content }),
        json!({"status":"DENIED","outcome":"NOT_STARTED"}));
    assert_eq!(files.with(|s| s.effects), 0);
}

#[test]
fn changes_after_approval_reject_and_leave_effects_unstarted() {
    for change in [
        (|state: &mut MemoryState| state.target_exists = true) as fn(&mut MemoryState),
        |state| state.parent += 1,
        |state| state.source += 1,
    ] {
        let files = MemoryFiles::new();
        let during = files.clone();
        let fixture = ReviewFixture::new(move |_| {
            during.with(change);
            Ok(DialogDecision::Approve)
        });
        assert_eq!(run(&files, &fixture.review, Operation::Move { source: SOURCE, destination: TARGET }),
            expected_rejection());
        assert_eq!(files.with(|s| s.effects), 0);
    }
}

#[test]
fn revocation_before_the_effect_rejects_approval_and_refuses_unverified_close() {
    for (decision, expected) in [
        (DialogDecision::Approve, expected_rejection()),
        (DialogDecision::Closed, expected_review_error()),
    ] {
        let watch = SessionWatch::ready_for_test(7);
        let invalidated = watch.clone();
        let fixture = ReviewFixture::with_watch(watch, move |_| {
            invalidated.close_for_test();
            Ok(decision)
        });
        let files = MemoryFiles::new();
        assert_eq!(run(&files, &fixture.review, Operation::Directory(PATH)), expected);
        assert_eq!(files.with(|s| s.effects), 0);
    }
}

#[test]
fn an_exclusive_source_open_cannot_outlast_the_move_approval() {
    for retire_session in [false, true] {
        let files = MemoryFiles::new();
        let now = Instant::now();
        let elapsed = Arc::new(AtomicUsize::new(0));
        let clock = Arc::clone(&elapsed);
        let watch = SessionWatch::ready_for_test(7);
        let during_hold = watch.clone();
        files.with(|state| state.during_hold = Some(Box::new(move || {
            if retire_session {
                during_hold.close_for_test();
            } else {
                elapsed.store(45, Ordering::Release);
            }
        })));
        let fixture = ReviewFixture::with_watch(watch, |_| Ok(DialogDecision::Approve));
        let review = fixture.review.with_file_test_clock(move || {
            now + Duration::from_secs(clock.load(Ordering::Acquire) as u64)
        });
        assert_eq!(run(&files, &review, Operation::Move { source: SOURCE, destination: TARGET }),
            expected_rejection());
        assert!(files.with(|state| state.during_hold.is_none() && state.effects == 0));
        drop(review);
    }
}

#[test]
fn started_effects_report_failed_verification_without_retry_or_private_details() {
    let approved = ReviewFixture::new(|_| Ok(DialogDecision::Approve));
    let file = MemoryFiles::new();
    file.with(|s| s.fail_verification = true);
    assert_eq!(run(&file, &approved.review, Operation::Create { path: PATH, content: "fixture" }), expected_unknown());
    assert!(file.with(|s| s.target_exists && s.effects == 1));
    let movement = MemoryFiles::new();
    movement.with(|s| s.fail_verification = true);
    assert_eq!(run(&movement, &approved.review, Operation::Move { source: SOURCE, destination: TARGET }), expected_unknown());
    assert_eq!(movement.with(|s| s.effects), 1);
    let collision = MemoryFiles::new();
    collision.with(|s| s.rename_refused = true);
    assert_eq!(run(&collision, &approved.review, Operation::Move { source: SOURCE, destination: TARGET }),
        expected_rejection());
    assert_eq!(collision.with(|s| s.effects), 1);
}

#[test]
fn invalid_paths_sizes_and_display_content_refuse_without_opening_a_window() {
    let opened = Arc::new(AtomicUsize::new(0));
    let observed = opened.clone();
    let fixture = ReviewFixture::new(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(DialogDecision::Deny)
    });
    let files = MemoryFiles::new();
    for path in [
        "relative.txt", r"\\synthetic\share\file.txt", r"D:\Synthetic\..\File.txt",
        r"D:\Synthetic\tokens\file.txt", r"D:\Start-Sora-Commander.CmD\file.txt",
        r"D:\Synthetic\stream:other", "D:\\Synthetic\\bad\u{007f}.txt", r"D:\",
    ] {
        assert_eq!(run(&files, &fixture.review, Operation::Directory(path)), expected_rejection());
    }
    for target in [SOURCE, r"d:/synthetic/source.txt", r"D:\Synthetic\Source.txt\Child"] {
        assert_eq!(run(&files, &fixture.review, Operation::Move { source: SOURCE, destination: target }),
            expected_rejection());
    }
    for (content, expected) in [
        ("😀".repeat(16_385), expected_rejection()),
        ("x".repeat(FILE_BODY_MAX_UNITS + 1), expected_review_error()),
        ("two\nlines\u{001b}".into(), expected_review_error()),
        ("unsafe\u{202e}name".into(), expected_review_error()),
    ] {
        assert_eq!(run(&files, &fixture.review, Operation::Create { path: PATH, content: &content }), expected);
    }
    files.with(|s| s.allow_target = false);
    assert_eq!(run(&files, &fixture.review, Operation::Directory(PATH)), expected_rejection());
    assert_eq!(files.with(|s| s.effects), 0);
    assert_eq!(opened.load(Ordering::Relaxed), 0);
}
