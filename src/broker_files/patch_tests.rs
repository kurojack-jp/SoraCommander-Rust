use super::*;
use crate::{
    broker_files::patch::{self, TextFiles},
    read_files::{BoundaryResult, broker_file_boundary::{ReplaceFailure, TextReplacement, TextSnapshot}},
};

const SOURCE_PATH: &str = r"D:\Synthetic\A.rs";
const BEFORE: &str = "first\nold\nlast\n";
const AFTER: &str = "first\nnew\nlast\n";

#[derive(Clone)]
pub(super) struct TextMemory(Arc<Mutex<TextState>>);

pub(super) struct TextState {
    pub(super) version: u8,
    pub(super) content: String,
    pub(super) trace: Vec<&'static str>,
    pub(super) substitute_before_hold: bool,
    pub(super) fail_after_write: Option<ReplaceFailure>,
}

impl TextMemory {
    pub(super) fn new(content: &str) -> Self {
        Self(Arc::new(Mutex::new(TextState {
            version: 1, content: content.into(), trace: Vec::new(),
            substitute_before_hold: false, fail_after_write: None,
        })))
    }

    pub(super) fn with<T>(&self, use_state: impl FnOnce(&mut TextState) -> T) -> T {
        use_state(&mut self.0.lock().unwrap())
    }
}

impl TextFiles for TextMemory {
    type Version = u8;

    fn snapshot_text(&self, _: &WritePath) -> BoundaryResult<TextSnapshot<u8>> {
        Ok(self.with(|s| {
            s.trace.push("snapshot");
            TextSnapshot { version: s.version, content: s.content.clone() }
        }))
    }

    fn replace_text(
        &self, _: &WritePath, reviewed: &u8, replacement: &TextReplacement<'_>, still_current: impl Fn() -> bool,
    ) -> Result<(), ReplaceFailure> {
        self.with(|s| {
            s.trace.push("held check");
            if s.substitute_before_hold {
                s.version += 1;
            }
            if s.version != *reviewed || digest(&s.content) != replacement.old_sha256 || !still_current() {
                return Err(ReplaceFailure::NotStarted);
            }
            s.trace.push("replace");
            s.content = std::str::from_utf8(replacement.content).unwrap().into();
            assert_eq!(digest(&s.content), replacement.new_sha256);
            s.fail_after_write.map_or(Ok(()), Err)
        })
    }
}

pub(super) fn digest(content: &str) -> String { hex_digest(&Sha256::digest(content.as_bytes())) }

#[test]
fn source_patch_validates_the_complete_preview_before_and_after_review() {
    let files = TextMemory::new(BEFORE);
    let inspected = files.clone();
    let fixture = ReviewFixture::new(move |input| {
        assert_eq!(input.proposal, &FileProposal::Edit {
            path: SOURCE_PATH.into(), old_sha256: digest(BEFORE), new_sha256: digest(AFTER),
            diff: "--- current\n+++ proposed\n@@ -1,3 +1,3 @@\n first\n-old\n+new\n last\n".into(),
        });
        inspected.with(|s| {
            assert_eq!(s.content, BEFORE);
            s.trace.push("review");
        });
        Ok(DialogDecision::Approve)
    });
    assert_eq!(patch::run(&files, &fixture.review, SOURCE_PATH, "old", "new", &digest(BEFORE)),
        json!({"status":"REPLACED_LOCAL_DEV","bytes":AFTER.len(),"sha256":digest(AFTER)}));
    files.with(|s| {
        assert_eq!(s.content, AFTER);
        assert_eq!(s.trace, ["snapshot", "snapshot", "review", "snapshot", "snapshot", "held check", "replace"]);
    });

    let unchanged = TextMemory::new(BEFORE);
    let approved = ReviewFixture::new(|_| Ok(DialogDecision::Approve));
    assert_eq!(patch::run(&unchanged, &approved.review, SOURCE_PATH, "old", "old", &digest(BEFORE)),
        json!({"status":"UNCHANGED_LOCAL_DEV","bytes":BEFORE.len(),"sha256":digest(BEFORE)}));
    assert!(unchanged.with(|s| s.content == BEFORE && s.trace == ["snapshot"; 4]));
}

#[test]
fn source_patch_refuses_invalid_scope_digest_anchors_and_limits_before_review() {
    let fixture = ReviewFixture::new(|_| panic!("invalid patch reached the fake dialog"));
    let oversized = "a".repeat(4097);
    let large = format!("old{}", "x".repeat(MAX_READ_BYTES));
    let max_source = format!("old\n{}", "x\n".repeat((MAX_READ_BYTES - 4) / 2));
    let large_diff = format!("old{}\n", "x".repeat(8192));
    for (path, text, old, new, old_sha) in [
        (SOURCE_PATH, BEFORE, "old", "new", digest(AFTER)),
        (SOURCE_PATH, BEFORE, "missing", "new", digest(BEFORE)),
        (SOURCE_PATH, "old old", "old", "new", digest("old old")),
        (SOURCE_PATH, "aaa", "aa", "new", digest("aaa")),
        (SOURCE_PATH, BEFORE, &oversized, "new", digest(BEFORE)),
        (SOURCE_PATH, BEFORE, "old", &oversized, digest(BEFORE)),
        (SOURCE_PATH, &large, "old", "new", digest(&large)),
        (SOURCE_PATH, &max_source, "old", "added", digest(&max_source)),
        (SOURCE_PATH, &large_diff, "old", "new", digest(&large_diff)),
        (r"D:\Synthetic\target\A.rs", BEFORE, "old", "new", digest(BEFORE)),
        (r"D:\Synthetic\A.exe", BEFORE, "old", "new", digest(BEFORE)),
    ] {
        let files = TextMemory::new(text);
        assert_eq!(patch::run(&files, &fixture.review, path, old, new, &old_sha), expected_rejection());
        assert!(files.with(|s| s.content == text && !s.trace.contains(&"replace")));
    }
    let invisible = TextMemory::new("old\u{202e}\n");
    assert_eq!(patch::run(&invisible, &fixture.review, SOURCE_PATH, "old", "new", &digest("old\u{202e}\n")),
        expected_review_error());
}

#[test]
fn source_patch_preserves_each_review_outcome_without_writing() {
    for (answer, elapsed, expected) in [
        (Ok(DialogDecision::Deny), 0, json!({"status":"DENIED","outcome":"NOT_STARTED"})),
        (Ok(DialogDecision::Closed), 0, expected_timeout("CLOSED")),
        (Ok(DialogDecision::Expired), 45, expected_timeout("EXPIRED")),
        (Err(DialogError::Unavailable), 0, expected_review_error()),
    ] {
        let now = Instant::now();
        let seconds = Arc::new(AtomicUsize::new(0));
        let dialog_clock = seconds.clone();
        let fixture = ReviewFixture::new(move |_| {
            dialog_clock.store(elapsed, Ordering::Release);
            answer
        });
        let review = fixture.review.with_file_test_clock(move || now + Duration::from_secs(seconds.load(Ordering::Acquire) as u64));
        let files = TextMemory::new(BEFORE);
        assert_eq!(patch::run(&files, &review, SOURCE_PATH, "old", "new", &digest(BEFORE)), expected);
        assert!(files.with(|s| s.content == BEFORE && s.trace == ["snapshot"; 2]));
        drop(review);
    }
}

#[test]
fn source_patch_rejects_same_bytes_at_changed_identity_before_replace() {
    let files = TextMemory::new(BEFORE);
    let edited = files.clone();
    let fixture = ReviewFixture::new(move |_| {
        edited.with(|s| s.version += 1);
        Ok(DialogDecision::Approve)
    });
    assert_eq!(patch::run(&files, &fixture.review, SOURCE_PATH, "old", "new", &digest(BEFORE)), expected_rejection());
    assert!(files.with(|s| s.content == BEFORE && s.trace == ["snapshot"; 4]));

    let late = TextMemory::new(BEFORE);
    late.with(|s| s.substitute_before_hold = true);
    let approved = ReviewFixture::new(|_| Ok(DialogDecision::Approve));
    assert_eq!(patch::run(&late, &approved.review, SOURCE_PATH, "old", "new", &digest(BEFORE)), expected_rejection());
    assert!(late.with(|s| s.content == BEFORE && s.trace.last() == Some(&"held check")));
}

#[test]
fn source_patch_reports_unknown_after_replace_or_failed_post_verification_without_retry() {
    let fixture = ReviewFixture::new(|_| Ok(DialogDecision::Approve));
    for failure in [ReplaceFailure::OutcomeUnknown, ReplaceFailure::VerificationFailed] {
        let files = TextMemory::new(BEFORE);
        files.with(|s| s.fail_after_write = Some(failure));
        assert_eq!(patch::run(&files, &fixture.review, SOURCE_PATH, "old", "new", &digest(BEFORE)), expected_unknown());
        assert!(files.with(|s| s.content == AFTER
            && s.trace.iter().filter(|event| **event == "replace").count() == 1));
    }
}
