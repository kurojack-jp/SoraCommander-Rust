use windows_sys::Win32::UI::{Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::{
    BS_TYPEMASK, GWL_STYLE, GetDesktopWindow, GetWindowLongW, GetWindowTextLengthW, SIZE_RESTORED, SWP_NOSENDCHANGING,
    HTSYSMENU, IsWindow, SC_KEYMENU, SC_MOUSEMENU, SC_SIZE,
    WM_NCLBUTTONDBLCLK, WM_NCRBUTTONUP,
}};
use windows_sys::Win32::UI::{
    Input::{IMO_INJECTED, IMO_SYSTEM, IMO_UNAVAILABLE},
    WindowsAndMessaging::{PM_NOREMOVE, PostMessageW, SMTO_BLOCK, SendMessageTimeoutW},
};

use super::*;
use crate::owner_review::{ReviewClock, report_review_failure, tests::{capture_diagnostics, command}};

#[test]
fn stage_diagnostics_format_only_fixed_words_and_numbers() {
    let marker = "SYNTHETIC-PROPOSAL-MARKER";
    let rect = RECT { left: -800, top: -40, right: -200, bottom: 460 };
    let work = RECT { left: -1920, top: -100, right: 0, bottom: 980 };
    let (_, lines) = capture_diagnostics(|| {
        let display = DisplayText::file(&FileProposal::Create {
            path: format!(r"C:\Synthetic\{marker}.txt"), content: marker.into(), sha256: "1".repeat(64),
        }, Language::En).expect("synthetic file proposal");
        assert_eq!(display.body.as_deref(), Some(marker));
        for stage in [
            StageDiagnostic::BuildStart,
            StageDiagnostic::Built { rect, work, monitors: 2 },
            StageDiagnostic::Revealed { visible: true, iconic: false, foreground: true, rect, monitor_hit: true },
            StageDiagnostic::Revealed { visible: false, iconic: true, foreground: false, rect: RECT::default(), monitor_hit: false },
            StageDiagnostic::ArtRequested,
            StageDiagnostic::ArtDone { ok: false },
            StageDiagnostic::ArtDone { ok: true },
            StageDiagnostic::Loop,
        ] {
            write_diagnostic(stage);
        }
    });
    assert_eq!(lines, [
        "[DIAG] review stage=build_start",
        "[DIAG] review stage=built rect=-800,-40,600,500 work=-1920,-100,0,980 monitors=2",
        "[DIAG] review stage=revealed visible=1 iconic=0 foreground=1 rect=-800,-40,600,500 monitor_hit=1",
        "[DIAG] review stage=revealed visible=0 iconic=1 foreground=0 rect=0,0,0,0 monitor_hit=0",
        "[DIAG] review stage=art_requested",
        "[DIAG] review stage=art_done ok=0",
        "[DIAG] review stage=art_done ok=1",
        "[DIAG] review stage=loop",
    ]);
    assert!(lines.iter().all(|line| !line.contains(marker)));
}

#[test]
fn win32_unavailable_captures_thread_error_code() {
    use windows_sys::Win32::Foundation::SetLastError;

    // SAFETY: these calls read and restore the last error of this test thread only.
    let previous = unsafe { GetLastError() };
    // SAFETY: synthetic error code for this thread only.
    unsafe { SetLastError(1407) };
    let error = unavailable_win32("register_class");
    // SAFETY: restore the test thread's original last error.
    unsafe { SetLastError(previous) };
    assert_eq!(error, DialogError::Unavailable);
    assert_eq!(REVIEW_DIAGNOSTIC.take().unwrap().to_string(),
        "[DIAG] review unavailable step=register_class win32=1407");
}

#[test]
fn too_small_work_area_reports_only_its_dimensions_and_step() {
    let work = RECT { left: -100, top: 25, right: 20, bottom: 115 };
    let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
        plan_layout(rect_size(work), (16, 16), |_, _, _, _| -> Result<(), DialogError> {
            panic!("an insufficient work area must not reach measurement");
        })
    }));
    assert_eq!(result, Err(DialogError::Display));
    assert_eq!(lines, ["[DIAG] review display step=display:area_too_small area=120x90"]);
}

#[test]
fn discarded_layout_measurements_never_report_their_steps() {
    for fits in [true, false] {
        let mut attempts = Vec::new();
        let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
            plan_layout((1920, 800), (16, 16), |width, height, band, full| {
                assert!(REVIEW_DIAGNOSTIC.get().is_none());
                attempts.push((width, height, band, full));
                match (band, full) {
                    (true, true) => Err(display_failure("display:measure_height")),
                    (false, true) => Err(display_failure("display:row_limit")),
                    _ if fits => Ok(()),
                    _ => Err(display_failure("display:body_height")),
                }
            })
        }));
        assert_eq!(attempts, [
            (BANDED_CLIENT_WIDTH, 736, true, true),
            (CARD_WIDTH + 2 * FRAME_PAD, 736, false, true),
            (CARD_WIDTH, 736, false, false),
        ]);
        if fits {
            assert_eq!(result, Ok(()));
            assert!(lines.is_empty());
        } else {
            assert_eq!(result, Err(DialogError::Display));
            assert_eq!(lines, ["[DIAG] review display step=display:body_height area=1920x800"]);
        }
    }
}

#[test]
fn file_display_preserves_localized_words_and_exact_proposal() {
    for (language, title, heading, deny, approve, full_text, size, expires) in [
        (Language::En, "Owner review: 38 s left", "Local file creation review",
            "Reject", "Approve ONCE", "=== Complete proposed content ===", "16 bytes",
            "Expires after 45 seconds of review time. Pausing can add up to 3 minutes."),
        (Language::Ja, "Owner 承認待ち：残り 38 秒", "ローカルファイル作成の確認",
            "却下", "今回だけ承認", "=== 提案内容の全文 ===", "16 バイト",
            "確認時間は 45 秒です。一時停止で最大 3 分延長できます。"),
    ] {
        let path = r"C:\Synthetic\New.txt".to_owned();
        let content = "😀&\rA\nB\r\n\tline".to_owned();
        let sha256 = "1".repeat(64);
        let display = DisplayText::file(&FileProposal::Create {
            path: path.clone(), content: content.clone(), sha256: sha256.clone(),
        }, language).unwrap();
        assert_eq!((display.labels.title)(38), title);
        assert_eq!(display.labels.deny, deny);
        assert_eq!(display.labels.approve, approve);
        assert_eq!(display.overview[0], heading);
        assert_eq!(display.rows[1].1, path);
        assert_eq!(display.rows[2].1, size);
        assert_eq!(display.rows[3].1, sha256);
        assert_eq!(display.after_id, [expires, full_text]);
        assert_eq!(display.body.as_deref(), Some("😀&\r\nA\r\nB\r\n\tline"));
    }
}

#[test]
fn file_body_cap_allows_native_line_end_conversion_and_metadata_stays_single_line() {
    let max_body = "\n".repeat(FILE_BODY_MAX_UNITS);
    let display_body = file_body(&max_body).expect("maximum-size body");
    assert_eq!(display_body, "\r\n".repeat(FILE_BODY_MAX_UNITS));
    assert_eq!(file_body(&(max_body + "\n")), Err(DialogError::Display));

    for invalid in ["line\rbreak", "line\nbreak", "line\tbreak"] {
        assert!(matches!(DisplayText::file(&FileProposal::Create {
            path: format!("C:\\Synthetic\\{invalid}.txt"), content: "text".into(), sha256: "1".repeat(64),
        }, Language::En), Err(DialogError::Display)));
    }
}

#[test]
fn edit_display_keeps_both_hashes_and_makes_cr_explicit_in_the_complete_diff() {
    let path = r"C:\Synthetic\Target.rs";
    let old_sha256 = "1".repeat(64);
    let new_sha256 = "2".repeat(64);
    let display = DisplayText::file(&FileProposal::Edit {
        path: path.into(), old_sha256: old_sha256.clone(), new_sha256: new_sha256.clone(),
        diff: "-old\\\r\n+old\\\n".into(),
    }, Language::En).unwrap();
    assert_eq!(display.rows[1].1, path);
    assert_eq!(display.rows[2].1, old_sha256);
    assert_eq!(display.rows[3].1, new_sha256);
    assert_eq!(display.body.as_deref(), Some("-old\\\\\\r\r\n+old\\\\\r\n"));
}

#[test]
fn only_display_and_dpi_changes_end_an_open_review() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_FONTCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED,
    };
    // A plain State needs no window: these routes touch only its cells.
    for message in [WM_SETTINGCHANGE, WM_THEMECHANGED, WM_FONTCHANGE, WM_SYSCOLORCHANGE] {
        let state = State::default();
        state.visible.set(true);
        state.handle_message(message, 0, 0);
        assert_eq!(state.error.get(), None, "broadcast {message:#x} must not end the review");
        assert_eq!(state.answer.get(), None);
    }
    for message in [WM_DISPLAYCHANGE, WM_DPICHANGED] {
        let state = State::default();
        state.visible.set(true);
        state.handle_message(message, 0, 0);
        assert_eq!(state.error.get(), Some(DialogError::Invalidated), "display change {message:#x} must end the review");
        assert_eq!(state.answer.get(), None, "a display change is never an answer");
    }
}

#[test]
fn caption_routes_allow_move_minimize_and_restore_and_preserve_close_handling() {
    for command in [SC_SIZE, SC_KEYMENU, SC_MOUSEMENU] {
        assert_eq!(caption_route(WM_SYSCOMMAND, (command | 2) as usize, 0), CaptionRoute::Ignore);
    }
    for command in [SC_MOVE, SC_MINIMIZE, SC_RESTORE, SC_SCREENSAVE, SC_MONITORPOWER] {
        assert_eq!(caption_route(WM_SYSCOMMAND, (command | 2) as usize, 0), CaptionRoute::Default);
    }
    for hit in [HTCAPTION, HTMINBUTTON] {
        assert_eq!(caption_route(WM_NCLBUTTONDOWN, hit as usize, 0), CaptionRoute::Default);
    }
    assert_eq!(caption_route(WM_NCLBUTTONDOWN, HTSYSMENU as usize, 0), CaptionRoute::Ignore);
    for hit in [HTCAPTION, HTMINBUTTON, HTSYSMENU] {
        assert_eq!(caption_route(WM_NCLBUTTONDBLCLK, hit as usize, 0), CaptionRoute::Ignore);
    }
    assert_eq!(caption_route(WM_NCRBUTTONUP, HTCAPTION as usize, 0), CaptionRoute::Ignore);
    assert_eq!(caption_route(WM_CONTEXTMENU, 0, 0), CaptionRoute::Ignore);
    for message in [WM_SYSKEYDOWN, WM_SYSKEYUP, WM_SYSCHAR] {
        assert_eq!(caption_route(message, usize::from(VK_SPACE), ALT_CONTEXT), CaptionRoute::Ignore);
    }
    assert_eq!(caption_route(WM_NCHITTEST, 0, 0), CaptionRoute::Default);
    assert_eq!(caption_route(WM_NCLBUTTONDOWN, HTCLOSE as usize, 0), CaptionRoute::Press);
    assert_eq!(caption_route(WM_LBUTTONUP, 0, 0), CaptionRoute::Release);
    assert_eq!(caption_route(WM_NCPOINTERDOWN, ((HTCAPTION << 16) | 1) as usize, 0), CaptionRoute::Ignore);
    assert_eq!(caption_route(WM_NCPOINTERDOWN, ((HTCLOSE << 16) | 1) as usize, 0), CaptionRoute::PointerPress);
    assert_eq!(caption_route(WM_SYSCOMMAND, (SC_CLOSE | 2) as usize, 0), CaptionRoute::Close);
    assert_eq!(caption_route(WM_CLOSE, 0, 0), CaptionRoute::Close);
    assert_eq!(caption_route(WM_SYSKEYDOWN, usize::from(VK_F4), ALT_CONTEXT), CaptionRoute::Close);
    assert_eq!(caption_route(WM_SYSKEYDOWN, usize::from(VK_F4), 0), CaptionRoute::Default);
}

#[test]
fn caption_pointer_sequence_owns_matching_input_and_checks_the_nonclient_release_hit() {
    const POINTER: WPARAM = 17;
    const OTHER: WPARAM = 18;
    const ON_CLOSE: WPARAM = ((HTCLOSE as usize) << 16) | POINTER;
    const ON_CAPTION: WPARAM = ((HTCAPTION as usize) << 16) | POINTER;
    const CANCELED: WPARAM = ((POINTER_MESSAGE_FLAG_CANCELED as usize) << 16) | POINTER;

    let state = State::default();
    state.visible.set(true);
    assert!(state.handle_message(WM_NCPOINTERDOWN, ON_CLOSE, 0));
    for message in [WM_POINTERDOWN, WM_POINTERUPDATE, WM_POINTERENTER, WM_POINTERLEAVE, WM_POINTERWHEEL, WM_POINTERHWHEEL] {
        assert!(state.handle_message(message, POINTER, 0));
        assert!(!state.handle_message(message, OTHER, 0));
    }
    assert!(state.handle_message(WM_NCPOINTERUPDATE, ON_CAPTION, 0));
    assert!(!state.handle_message(WM_POINTERCAPTURECHANGED, OTHER, 0));
    assert!(state.handle_message(WM_POINTERCAPTURECHANGED, POINTER, 0));
    assert_eq!(state.close_pointer.get(), None);
    assert!(state.handle_message(WM_NCPOINTERUP, ON_CLOSE, 0));
    assert_eq!(state.answer.get(), None);

    assert_eq!(caption_route(WM_POINTERUP, CANCELED, 0), CaptionRoute::PointerCancel);
    for (message, data) in [(WM_POINTERUP, CANCELED), (WM_POINTERUP, POINTER), (WM_NCPOINTERUP, ON_CAPTION)] {
        assert!(state.handle_message(WM_NCPOINTERDOWN, ON_CLOSE, 0));
        assert!(state.handle_message(message, data, 0));
        assert_eq!(state.close_pointer.get(), None);
        assert_eq!(state.answer.get(), None);
    }

    assert!(state.handle_message(WM_NCPOINTERDOWN, ON_CLOSE, 0));
    assert!(state.handle_message(WM_NCPOINTERUP, ON_CLOSE, 0));
    assert_eq!(state.close_pointer.get(), None);
    assert_eq!(state.answer.get(), Some(DialogDecision::Closed));
}

#[test]
fn stale_or_revoked_presence_cannot_be_renewed() {
    let now = Instant::now();
    let until = now + MAX_CHECK_AGE;
    let presence = ConfirmedPresence(Mutex::new(Some(until)));
    assert_eq!(presence.valid_until(now), Some(until));
    assert_eq!(presence.valid_until(until), None);
    assert!(!presence.renew(until, until));
    assert_eq!(presence.valid_until(until), None);
    let presence = ConfirmedPresence(Mutex::new(Some(until)));
    let next = now + Duration::from_millis(75);
    assert!(presence.renew(next, next));
    assert_eq!(presence.valid_until(next), Some(next + MAX_CHECK_AGE));
    presence.revoke();
    assert!(!presence.renew(next, next));
}

#[test]
fn presence_timing_distinguishes_late_wake_slow_callbacks_and_shared_pause() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let ms = Duration::from_millis;
    let measure = |began, ended, owner, active| PresencePoll::measure(
        at(75), at(began), at(ended), start, PresenceChecks { owner: ms(owner), active: ms(active) });
    let normal = measure(75, 80, 2, 1);
    assert_eq!(normal, PresencePoll { late: ms(0), check: ms(5), owner: ms(2), active: ms(1), age: ms(80) });
    let early = measure(74, 79, 2, 1);
    assert_eq!(early, PresencePoll { age: ms(79), ..normal });
    let late = measure(105, 110, 2, 1);
    assert_eq!(late, PresencePoll { late: ms(30), age: ms(110), ..normal });
    let slow = measure(75, 160, 82, 1);
    assert_eq!(slow, PresencePoll { check: ms(85), owner: ms(82), age: ms(160), ..normal });
    let shared_pause = measure(170, 175, 2, 1);
    assert_eq!(shared_pause, PresencePoll { late: ms(95), age: ms(175), ..normal });

    let gaps = UiLoopGaps::default();
    gaps.observe(None, start);
    gaps.observe(Some(start), at(20));
    gaps.observe(Some(at(20)), at(55));
    gaps.confirmed();
    gaps.observe(Some(at(55)), at(75));
    assert_eq!(gaps.since_confirmed_ms.load(Ordering::Relaxed), 20);
    assert_eq!(gaps.all_ms.load(Ordering::Relaxed), 35);
    // An interval ending on the last iteration is still recorded.
    gaps.observe(Some(at(75)), at(174));
    assert_eq!(gaps.since_confirmed_ms.load(Ordering::Relaxed), 99);
    assert_eq!(gaps.all_ms.load(Ordering::Relaxed), 99);
    gaps.confirmed();
    assert_eq!(gaps.since_confirmed_ms.load(Ordering::Relaxed), 0);
    assert_eq!(gaps.all_ms.load(Ordering::Relaxed), 99);
}

#[test]
fn presence_diagnostics_match_fixed_lines_and_include_final_failed_poll() {
    let first = PresencePoll { late: Duration::from_micros(2900), check: Duration::from_millis(7),
        owner: Duration::from_millis(3), active: Duration::from_millis(4), age: Duration::from_millis(84) };
    let failed = PresencePoll { late: Duration::from_millis(8), check: Duration::from_micros(82_999),
        owner: Duration::from_millis(80), active: Duration::from_millis(2), age: Duration::from_millis(165) };
    let mut summary = PresenceSummary::default();
    summary.record(first);
    summary.record(failed);
    summary.ui_gap_ms = 97;
    assert_eq!(ReviewDiagnostic::PresencePoll { timing: failed, ui_gap_ms: 88 }.to_string(),
        "[DIAG] review invalidated step=ui_presence_poll late_ms=8 check_ms=82 owner_ms=80 active_ms=2 age_ms=165 ui_gap_ms=88");
    assert_eq!(summary.to_string(),
        "[DIAG] review presence polls=2 late_max_ms=8 check_max_ms=82 owner_max_ms=80 active_max_ms=4 age_max_ms=165 ui_gap_max_ms=97");
    assert_eq!(Duration::from_millis(u64::from(POLL_MS)), Duration::from_millis(75));
    assert_eq!(MAX_CHECK_AGE, Duration::from_millis(150));
}

fn control_text(hwnd: HWND) -> String {
    // SAFETY: query a live window or child from the owning thread.
    let length = unsafe { GetWindowTextLengthW(hwnd) };
    assert!(length >= 0);
    let mut text = vec![0u16; length as usize + 1];
    // SAFETY: the UTF-16 buffer has space for the reported contents and trailing null.
    let read = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), length + 1) };
    assert_eq!(read, length);
    String::from_utf16(&text[..read as usize]).expect("synthetic control text")
}

fn control_height(hwnd: HWND) -> i32 {
    let mut rect = RECT::default();
    // SAFETY: live hidden child and a writable RECT on the owning thread.
    assert_ne!(unsafe { GetWindowRect(hwnd, &mut rect) }, 0);
    rect.bottom - rect.top
}

#[test]
#[ignore = "uses native Windows controls; the review window stays hidden and receives no decision input"]
fn hidden_dialog_preserves_text_owner_draw_and_initial_focus_in_both_languages() {
    let long = "wrapped & literal 日本語 ".repeat(9);
    let command = command(1, &[" 日本語 & 😀 ", "", &long], 17.125, 65536);
    let pending_id = "0123456789abcdef0123456789abcdef";
    let expected = [r"C:\Synthetic\Tool.exe", " 日本語 & 😀 ", "", long.as_str(), r"C:\Synthetic", "17.125", "65536", pending_id];
    for (language, deny, approve, pause, label, timer_prefix, timer_suffix) in [
        (Language::En, "Deny", "Approve", "Pause", "Executable", "Remaining: ", " seconds"),
        (Language::Ja, "拒否", "承認", "一時停止", "実行ファイル", "残り ", " 秒"),
    ] {
        let now = Instant::now();
        let display = DisplayText::new(&command, language).expect("synthetic display values");
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let window = Window::build(&WindowInput { review_id: pending_id, display: &display, review_clock: &clock },
            test_presence(now)).expect("native hidden review controls");
        let hwnd = window.state.window.get();
        let deny_button = window.state.deny.get();
        let approve_button = window.state.approve.get();
        // SAFETY: these queries inspect this test thread's own hidden window and focus state.
        let (visible, focus) = unsafe {
            (IsWindowVisible(hwnd), GetFocus())
        };
        assert_eq!(visible, 0);
        assert_eq!(focus, deny_button);
        for button in [deny_button, approve_button, window.state.pause.get()] {
            // SAFETY: these three HWNDs are live child buttons of the hidden review.
            assert_eq!(unsafe { GetWindowLongW(button, GWL_STYLE) } & BS_TYPEMASK, BS_OWNERDRAW);
        }
        // SAFETY: Approve is a live button in this test's hidden review window.
        assert_eq!(unsafe { IsWindowEnabled(approve_button) }, 0);
        assert_eq!(window.tab_target(deny_button), window.state.pause.get());
        assert_eq!(control_text(deny_button), deny);
        assert_eq!(control_text(approve_button), approve);
        assert_eq!(control_text(window.state.pause.get()), pause);
        assert_eq!(control_text(window.displayed[0].0), label);
        assert_eq!(window.displayed.iter().map(|&(_, value)| control_text(value)).collect::<Vec<_>>(), expected);
        assert!(control_height(window.displayed[3].1) > control_height(window.displayed[0].1));
        let timer = control_text(window.state.countdown.get());
        let seconds: u64 = timer.strip_prefix(timer_prefix).and_then(|timer| timer.strip_suffix(timer_suffix))
            .expect("localized timer").parse().expect("seconds");
        assert!((1..=45).contains(&seconds));
        assert_eq!(control_text(hwnd), (display.labels.title)(seconds));
        assert!(window.state.answer.get().is_none());
        // Ordinary teardown destroys the still-hidden window and all controls.
        drop(window);
        // SAFETY: validity is a Win32 query and does not dereference the old handle.
        assert_eq!(unsafe { IsWindow(hwnd) }, 0);
    }
}

fn test_presence(now: Instant) -> Arc<ConfirmedPresence> {
    Arc::new(ConfirmedPresence(Mutex::new(Some(now + Duration::from_secs(300)))))
}

fn hidden_review(clock: &SharedReviewClock, presence: Arc<ConfirmedPresence>) -> Window {
    let command = command(1, &[], 10.0, 128);
    let display = DisplayText::new(&command, Language::En).expect("synthetic display values");
    Window::build(&WindowInput { review_id: "synthetic-id", display: &display, review_clock: clock }, presence)
        .expect("native hidden review controls")
}

#[test]
#[ignore = "reads the geometry of native controls on a hidden review without activating it"]
fn hidden_review_emits_build_stages_with_actual_geometry() {
    let now = Instant::now();
    let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
    let (window, lines) = capture_diagnostics(|| hidden_review(&clock, test_presence(now)));
    let hwnd = window.state.window.get();
    let mut rect = RECT::default();
    // SAFETY: these queries use the live HWND on its owning thread and a writable stack rectangle.
    unsafe {
        assert_eq!(IsWindowVisible(hwnd), 0);
        assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
    }
    let (width, height) = rect_size(rect);
    assert!(width > 0 && height > 0);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], "[DIAG] review stage=build_start");
    let prefix = format!("[DIAG] review stage=built rect={},{},{width},{height} work=", rect.left, rect.top);
    let (work, monitors) = lines[1].strip_prefix(&prefix).expect("actual window rect")
        .split_once(" monitors=").expect("work area and monitor count");
    let work: Vec<i32> = work.split(',').map(|value| value.parse().expect("work area integer")).collect();
    let &[left, top, right, bottom] = work.as_slice() else { panic!("four work area coordinates") };
    assert!(right > left && bottom > top);
    assert!(monitors.parse::<i32>().expect("monitor count integer") > 0);
}

#[test]
fn only_hardware_mouse_and_space_releases_on_approve_qualify() {
    let approve = 1usize as HWND;
    let other = 2usize as HWND;
    for (message, key) in [(WM_LBUTTONUP, 0), (WM_KEYUP, usize::from(VK_SPACE))] {
        let release = MSG { hwnd: approve, message, wParam: key, ..MSG::default() };
        assert!(is_hardware_approve_release(&release, approve, Some(IMO_HARDWARE)));
        for origin in [None, Some(IMO_INJECTED), Some(IMO_SYSTEM), Some(IMO_UNAVAILABLE), Some(-1)] {
            assert!(!is_hardware_approve_release(&release, approve, origin));
        }
        assert!(!is_hardware_approve_release(&release, other, Some(IMO_HARDWARE)));
    }
    for (message, key) in [
        (WM_LBUTTONDOWN, 0), (WM_LBUTTONDBLCLK, 0), (WM_KEYDOWN, usize::from(VK_SPACE)),
        (WM_SYSKEYUP, usize::from(VK_SPACE)), (WM_KEYUP, usize::from(VK_RETURN)),
        (WM_COMMAND, APPROVE_ID),
    ] {
        let message = MSG { hwnd: approve, message, wParam: key, ..MSG::default() };
        assert!(!is_hardware_approve_release(&message, approve, Some(IMO_HARDWARE)));
    }
    let no_window = MSG { message: WM_LBUTTONUP, ..MSG::default() };
    assert!(!is_hardware_approve_release(&no_window, null_mut(), Some(IMO_HARDWARE)));
}

fn hidden_review_after_guard() -> Window {
    let now = Instant::now();
    let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
    let window = hidden_review(&clock, test_presence(now));
    let guard_end = window.state.approve_guard_until.get().expect("guard set when built");
    window.state.timer_tick(guard_end);
    assert_eq!(window.state.approve_guard_until.get(), None);
    assert_eq!(window.state.outcome(Instant::now()), None);
    // Exercise WM_COMMAND routing while the native window remains hidden and inactive.
    window.state.visible.set(true);
    window
}

#[test]
#[ignore = "uses only synthetic commands on a hidden native review window"]
fn hidden_approve_ignores_sent_and_posted_commands_and_deny_still_works() {
    let window = hidden_review_after_guard();
    let hwnd = window.state.window.get();
    for (id, expected) in [(APPROVE_ID, None), (DENY_ID, Some(DialogDecision::Deny))] {
        let button = window.state.button(id);
        // SAFETY: the test owns the hidden target and button. The BN_CLICKED payload is a handle.
        unsafe { SendMessageW(hwnd, WM_COMMAND, id, button as LPARAM); }
        assert_eq!(window.state.answer.take(), expected);
        assert_eq!(window.state.error.get(), None);

        // SAFETY: the same controls remain alive while the local UI thread drains its queue.
        assert_ne!(unsafe { PostMessageW(hwnd, WM_COMMAND, id, button as LPARAM) }, 0);
        assert!(window.dispatch_one().expect("queued WM_COMMAND dispatch"));
        while window.dispatch_one().expect("drain hidden window queue") {}
        assert_eq!(window.state.answer.take(), expected);
        assert_eq!(window.state.error.get(), None);
    }
    // SAFETY: query the live test window without showing or activating it.
    assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
}

#[test]
#[ignore = "uses a test-only latch on a hidden native review window"]
fn hidden_approve_consumes_the_latch_once_and_refuses_another_thread() {
    let window = hidden_review_after_guard();
    let hwnd = window.state.window.get();
    let approve = window.state.approve.get() as LPARAM;
    window.state.approve_latch.set(true);
    thread::scope(|scope| {
        let target = hwnd as usize;
        let sender = scope.spawn(move || {
            let mut result = 0;
            // SAFETY: the scoped sender borrows the live hidden target and its BN_CLICKED handle.
            unsafe { SendMessageTimeoutW(target as HWND, WM_COMMAND, APPROVE_ID, approve, SMTO_BLOCK, 2000, &mut result) }
        });
        while !sender.is_finished() {
            let mut message = MSG::default();
            // SAFETY: service cross-thread sends without removing any posted messages.
            unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE); }
            thread::yield_now();
        }
        assert_ne!(sender.join().expect("synthetic sender thread"), 0);
    });
    assert_eq!(window.state.answer.get(), None);
    assert_eq!(window.state.error.get(), None);
    assert!(window.state.approve_latch.get());

    // SAFETY: use the test's own hidden controls to model the button's synchronous BN_CLICKED.
    unsafe { SendMessageW(hwnd, WM_COMMAND, APPROVE_ID, approve); }
    assert_eq!(window.state.answer.take(), Some(DialogDecision::Approve));
    assert!(!window.state.approve_latch.get());
    // SAFETY: both controls remain live and hidden for this second synthetic notification.
    unsafe { SendMessageW(hwnd, WM_COMMAND, APPROVE_ID, approve); }
    assert_eq!(window.state.answer.get(), None);
    assert_eq!(window.state.error.get(), None);
    // SAFETY: query the live test window without showing or activating it.
    assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
}

mod stage_two {
    use std::{fmt::Write as _, fs, io::ErrorKind, os::windows::fs::MetadataExt, path::Path};

    use sha2::{Digest, Sha256};
    use windows_sys::Win32::{
        Graphics::Gdi::{BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CreateCompatibleBitmap, CreateCompatibleDC,
            DIB_RGB_COLORS, DeleteDC, EnumFontFamiliesExW, GetBkColor, GetDIBits, GetDeviceCaps,
            GetPixel, GetTextColor, LOGPIXELSX, LOGPIXELSY, SetViewportOrgEx, TEXTMETRICW},
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
        UI::{Controls::{EM_GETFIRSTVISIBLELINE, ODA_DRAWENTIRE}, Input::KeyboardAndMouse::GetActiveWindow,
            WindowsAndMessaging::{GW_CHILD, GW_HWNDNEXT, GetClassNameW, GetWindow, PRF_CHILDREN,
                PRF_CLIENT, PRF_ERASEBKGND, SB_LINEDOWN, WM_GETFONT, WM_PRINTCLIENT, WM_VSCROLL}},
    };

    use super::*;

    const README: &str = include_str!("assets/README.md");
    const NAMES: [&str; 3] = ["sora-waiting.png", "sora-paused.png", "sora-hurry.png"];
    const CORRUPT: &[u8] = b"\x89PNG\r\n\x1a\ntruncated";

    fn documented_asset(name: &str) -> ((i32, i32), usize, &str) {
        let (_, embedded) = README.split_once("## Embedded files").expect("embedded asset section");
        let (table, _) = embedded.split_once("## What the build script changed").expect("end of asset section");
        for line in table.lines() {
            let columns: Vec<_> = line.split('|').map(|column| column.trim().trim_matches('`')).collect();
            if let ["", file, size, bytes, hash, ""] = columns.as_slice() {
                if *file == name {
                    let (width, height) = size.split_once('×').expect("dimensions in pixels");
                    return ((width.parse().unwrap(), height.parse().unwrap()), bytes.parse().unwrap(), hash);
                }
            }
        }
        panic!("embedded asset missing from the README");
    }

    #[test]
    fn face_includes_the_last_ten_seconds_and_pause_takes_priority() {
        for (remaining, expected) in [(Duration::from_secs(11), Face::Waiting),
            (Duration::from_secs(10) + Duration::from_nanos(1), Face::Waiting),
            (Duration::from_secs(10), Face::Hurry), (Duration::ZERO, Face::Hurry)]
        {
            assert_eq!(face(remaining, false), expected);
            assert_eq!(face(remaining, true), Face::Paused);
        }
    }

    #[test]
    fn headings_and_all_proposal_badges_are_localized() {
        let command = command(1, &[], 10.0, 128);
        let path = r"C:\Synthetic\Target.txt";
        let proposals = [
            FileProposal::Directory { path: path.into() },
            FileProposal::Create { path: path.into(), content: "synthetic".into(), sha256: "1".repeat(64) },
            FileProposal::Move { source: path.into(), destination: r"C:\Synthetic\Moved.txt".into() },
            FileProposal::Edit { path: path.into(), old_sha256: "1".repeat(64), new_sha256: "2".repeat(64), diff: "+synthetic\n".into() },
        ];
        for (language, heading, badges) in [
            (Language::En, "Operation review", ["Run a command", "Create a folder", "Create a file", "Move a file", "Change a file"]),
            (Language::Ja, "操作の承認", ["コマンド実行", "フォルダ作成", "ファイル作成", "ファイル移動", "ファイル変更"]),
        ] {
            let texts = std::iter::once(DisplayText::new(&command, language).unwrap())
                .chain(proposals.iter().map(|proposal| DisplayText::file(proposal, language).unwrap()));
            for (display, badge) in texts.zip(badges) {
                assert_eq!(display.header.heading, heading);
                assert_eq!(display.header.badge, badge);
            }
        }
    }

    #[test]
    fn embedded_pictures_match_the_readme_and_budget() {
        for (name, bytes) in NAMES.into_iter().zip(ASSETS) {
            let (_, length, hash) = documented_asset(name);
            assert_eq!(bytes.len(), length);
            assert_eq!(crate::read_files::hex_digest(&Sha256::digest(bytes)), hash);
        }
        assert!(ASSETS.iter().map(|bytes| bytes.len()).sum::<usize>() <= 1024 * 1024);
    }

    #[test]
    fn band_requires_extra_space_after_the_stage_one_card() {
        assert!(!band_fits(374, 0));
        assert!(!band_fits(1907, 10));
        assert!(band_fits(1908, 10));
        assert!(band_fits(1920, 16));
        assert!(!band_fits(1920, 17));
        assert_eq!(BANDED_CLIENT_WIDTH + 16 + PAD, 960);
    }

    #[test]
    fn stage_two_b_chamfers_and_ring_geometry() {
        let client = RECT { right: 928, bottom: 644, ..Default::default() };
        let band = band_rect(client);
        let card = card_rect(client, true, FRAME_PAD);
        assert_eq!([band.left, band.top, band.right, band.bottom], [22, 22, 322, 622]);
        assert_eq!([card.left, card.top, card.right, card.bottom], [336, 22, 906, 622]);
        let center = ring_center(band);
        assert_eq!([center.X, center.Y], [172.0, 304.0]);
        assert_eq!(RINGS.map(|(radius, _, _)| radius), [132.0, 127.0, 122.0, 113.0]);
        let shortest_band = band_rect(RECT { bottom: BANDED_MIN_CLIENT_HEIGHT, ..client });
        let art_height = rect_size(shortest_band).1 - BRAND_HEIGHT - ART_BOTTOM_PAD;
        assert_eq!(art_height, 310);
        assert_eq!(chamfer(inset(band, BAND_INSET), INNER_BAND_CUT).map(|point| [point.X, point.Y]),
            [[37., 25.], [307., 25.], [319., 37.], [319., 607.], [307., 619.], [37., 619.], [25., 607.], [25., 37.]]);
    }

    #[test]
    #[ignore = "uses native GDI+ and Win32 controls in a hidden review with no decision input"]
    fn decodes_documented_sizes_and_builds_a_hidden_text_only_window_for_bad_bytes() {
        let pictures = Pictures::load(ASSETS).expect("native GDI+ PNGs");
        for (name, picture) in NAMES.into_iter().zip(&pictures.images) {
            let (size, _, _) = documented_asset(name);
            let picture = picture.as_ref().expect("decoded PNG");
            assert_eq!((picture.width, picture.height), size);
        }
        assert!(Picture::decode(CORRUPT).is_none());
        drop(pictures);

        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let command = command(1, &[], 10.0, 128);
        let display = DisplayText::new(&command, Language::En).unwrap();
        let input = WindowInput { review_id: "synthetic-id", display: &display, review_clock: &clock };
        let mut window = Window::build(&input, test_presence(now)).expect("text-only review without waiting for images");
        let band = window.theme().band_width();
        assert!(window.art_result.is_none());
        let (result, pending) = mpsc::channel();
        window.art_result = Some(pending);
        window.collect_art();
        assert!(window.art_result.is_some());
        assert!(window.theme().pictures.get().is_none());
        // SAFETY: this synthetic review stays hidden and belongs to this test's thread.
        assert_eq!(unsafe { IsWindowVisible(window.state.window.get()) }, 0);
        assert_eq!(control_text(window.displayed.last().unwrap().1), "synthetic-id");
        let failed = Pictures::load([CORRUPT; 3]);
        assert!(failed.is_none());
        assert!(result.send(failed).is_ok());
        window.collect_art();
        assert!(window.art_result.is_none());
        assert!(window.theme().pictures.get().is_none());
        assert_eq!(window.theme().band_width(), band);
        assert_eq!(control_text(window.displayed.last().unwrap().1), "synthetic-id");
        assert!(window.state.answer.get().is_none());
        assert!(window.state.error.get().is_none());
    }

    struct MemoryDc {
        dc: HDC,
        bitmap: HGDIOBJ,
        previous: HGDIOBJ,
    }

    impl MemoryDc {
        fn new(hwnd: HWND, width: i32, height: i32) -> Self {
            // SAFETY: all handles are created for this thread. The screen-compatible source gives a color bitmap.
            unsafe {
                let source = GetDC(hwnd);
                assert!(!source.is_null());
                let dc = CreateCompatibleDC(source);
                let bitmap = CreateCompatibleBitmap(source, width, height);
                ReleaseDC(hwnd, source);
                assert!(!dc.is_null() && !bitmap.is_null());
                let previous = SelectObject(dc, bitmap);
                assert!(!previous.is_null() && previous as isize != -1);
                Self { dc, bitmap, previous }
            }
        }

        fn pixel(&self, x: i32, y: i32) -> COLORREF {
            // SAFETY: this memory DC owns a bitmap selected for the entire test draw.
            unsafe { GetPixel(self.dc, x, y) }
        }
    }

    impl Drop for MemoryDc {
        fn drop(&mut self) {
            // SAFETY: this test owns the bitmap and memory DC, and restores the original bitmap before deleting either.
            unsafe { SelectObject(self.dc, self.previous); DeleteObject(self.bitmap); DeleteDC(self.dc); }
        }
    }

    fn ordinary_probe_path(path: &Path, directory: bool) {
        match fs::symlink_metadata(path) {
            Ok(meta) => assert!(
                meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    && if directory { meta.is_dir() } else { meta.is_file() },
                "expected an ordinary diagnostic path"
            ),
            Err(error) if !directory && error.kind() == ErrorKind::NotFound => {}
            Err(error) => panic!("could not inspect diagnostic path: {error}"),
        }
    }

    fn command_probe_bmp(memory: MemoryDc, client: RECT) -> Vec<u8> {
        const PIXEL_OFFSET: usize = 54;
        let (width, height) = rect_size(client);
        let mut bmp = vec![0; PIXEL_OFFSET + width as usize * height as usize * 4];
        let size = bmp.len() as u32;
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: deselect the bitmap before reading it. The top-down 32-bit rows are DWORD-aligned
        // and the output slice holds all rows. MemoryDc still owns and drops both handles.
        unsafe {
            let previous = SelectObject(memory.dc, memory.previous);
            assert_eq!(previous, memory.bitmap);
            let copied = GetDIBits(memory.dc, memory.bitmap, 0, height as u32,
                bmp[PIXEL_OFFSET..].as_mut_ptr().cast(), &mut info, DIB_RGB_COLORS);
            assert_eq!(copied, height, "GetDIBits: {}", std::io::Error::last_os_error());
        }
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&size.to_le_bytes());
        bmp[10..14].copy_from_slice(&(PIXEL_OFFSET as u32).to_le_bytes());
        bmp[14..18].copy_from_slice(&info.bmiHeader.biSize.to_le_bytes());
        bmp[18..22].copy_from_slice(&width.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-height).to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&32u16.to_le_bytes());
        bmp
    }

    struct CommandProbeChild {
        hwnd: HWND,
        class: String,
        text: String,
        bounds: RECT,
        origin: POINT,
        visible: bool,
        style: u32,
        font: &'static str,
    }

    fn command_probe_children(hwnd: HWND, theme: &Theme, origin: POINT) -> Vec<CommandProbeChild> {
        let mut children = Vec::new();
        let ui = theme.fonts.get(TextFace::Ui);
        let value = theme.fonts.get(TextFace::Value);
        // SAFETY: all HWNDs belong to this thread's hidden window. Win32 writes only to initialized
        // geometry and class buffers. WM_GETFONT is a read-only query to a child.
        unsafe {
            let mut child = GetWindow(hwnd, GW_CHILD);
            while !child.is_null() {
                let mut bounds = RECT::default();
                let mut client_origin = POINT::default();
                let mut class = [0u16; 256];
                assert_ne!(GetWindowRect(child, &mut bounds), 0, "GetWindowRect: {}", std::io::Error::last_os_error());
                assert_ne!(ClientToScreen(child, &mut client_origin), 0, "ClientToScreen: {}", std::io::Error::last_os_error());
                let len = GetClassNameW(child, class.as_mut_ptr(), class.len() as i32);
                assert!(len > 0, "GetClassNameW: {}", std::io::Error::last_os_error());
                let font = SendMessageW(child, WM_GETFONT, 0, 0) as HGDIOBJ;
                let font = match (font == ui, font == value) {
                    (true, true) => "Ui/Value (shared handle)",
                    (true, false) => "Ui",
                    (false, true) => "Value",
                    (false, false) => "other",
                };
                children.push(CommandProbeChild {
                    hwnd: child,
                    class: String::from_utf16_lossy(&class[..len as usize]),
                    text: control_text(child),
                    bounds: RECT { left: bounds.left - origin.x, top: bounds.top - origin.y,
                        right: bounds.right - origin.x, bottom: bounds.bottom - origin.y },
                    origin: POINT { x: client_origin.x - origin.x, y: client_origin.y - origin.y },
                    visible: IsWindowVisible(child) != 0,
                    style: GetWindowLongW(child, GWL_STYLE) as u32,
                    font,
                });
                child = GetWindow(child, GW_HWNDNEXT);
            }
        }
        children
    }

    fn paint_command_probe_child(window: &Window, dc: HDC, child: &CommandProbeChild) -> &'static str {
        let Some(_saved) = SavedDc::new(dc) else { return "SaveDC failed" };
        let bounds = child.bounds;
        // SAFETY: clip the test-owned saved DC to this child's bounds in parent-client coordinates.
        unsafe { IntersectClipRect(dc, bounds.left, bounds.top, bounds.right, bounds.bottom); }
        if let Some(id) = [DENY_ID, APPROVE_ID, PAUSE_ID].into_iter()
            .find(|&id| window.state.button(id) == child.hwnd)
        {
            // Owner-drawn buttons use the same renderer as WM_DRAWITEM, with hidden-state flags.
            let item = DRAWITEMSTRUCT { CtlType: ODT_BUTTON, CtlID: id as u32,
                itemAction: ODA_DRAWENTIRE,
                itemState: if child.style & WS_DISABLED != 0 { ODS_DISABLED } else { 0 },
                hwndItem: child.hwnd, hDC: dc, rcItem: bounds, ..Default::default() };
            return if window.theme().draw_button(&item) { "owner-draw" } else { "owner-draw failed" };
        }
        // SAFETY: translate the saved DC to the hidden child's client origin and ask only for painting.
        unsafe {
            if SetViewportOrgEx(dc, child.origin.x, child.origin.y, null_mut()) == 0 {
                return "SetViewportOrgEx failed";
            }
            SendMessageW(child.hwnd, WM_PRINTCLIENT, dc as WPARAM,
                (PRF_CLIENT | PRF_CHILDREN | PRF_ERASEBKGND) as LPARAM);
        }
        "WM_PRINTCLIENT"
    }

    fn probe_rect(rect: RECT) -> [i32; 4] { [rect.left, rect.top, rect.right, rect.bottom] }

    fn probe_contains(outer: RECT, inner: RECT) -> bool {
        outer.left <= inner.left && outer.top <= inner.top
            && inner.right <= outer.right && inner.bottom <= outer.bottom
    }

    fn sample_window_action(language:Language, op:&crate::window_action::Operation,
        width:usize,height:usize, point:[usize;2]) -> DisplayText {
        let preview=crate::window_action::Preview{rgb:[0x29,0x67,0x9c].repeat(width*height),width,height,point};
        let p=WindowActionProposal::new("Synthetic.App_0123456789abc",op,&preview).unwrap();
        let dbg=format!("{:?}",FileProposal::WindowAction(p));
        assert!(!dbg.contains("Synthetic.App"));
        assert!(!dbg.contains("動作確認"));
        assert!(!dbg.contains("pixels"));
        let p=WindowActionProposal::new("Synthetic.App_0123456789abc",op,&preview).unwrap();
        DisplayText::file(&FileProposal::WindowAction(p),language).unwrap()
    }

    #[test]
    fn window_action_paired_review_labels_the_new_image_as_the_only_approval() {
        use crate::window_action::{Operation,Preview};
        let make=|c| Preview{rgb:[c,0,0].repeat(32*40),width:32,height:40,point:[16,20]};
        for language in [Language::Ja,Language::En] {
            let op=Operation::SetText("synthetic only".into());
            let old=make(30);
            let new=make(60);
            let proposal=WindowActionProposal::comparison("Synthetic.App_0123456789abc",&op,&old,&new).unwrap();
            let d=DisplayText::file(&FileProposal::WindowAction(proposal),language).unwrap();
            let expected=if language==Language::Ja {"今回は右の画像だけを承認"} else {"This approval applies only to the right-hand picture"};
            assert!(d.overview.iter().any(|line|line.contains(expected)));
            let pic=d.picture.unwrap();
            assert_eq!((pic.width,pic.height,pic.point),(72,40,[56,20]));
        }
    }


    #[test]
    fn window_action_review_has_bilingual_fixed_rows_and_exact_redacted_text() {
        use crate::window_action::{Direction,Operation};
        for (lang, badge, names) in [
            (Language::Ja,"画面操作",["印の部品を1回押す","印から上へ1回スクロールする","印から下へ1回スクロールする","印の欄の中身を全部、下の文字に置き換える","印の入力欄にフォーカスだけを移す。文字の入力や送信はしない"]),
            (Language::En,"Operate a window",["Press the marked item once","Scroll up once from the mark","Scroll down once from the mark","Replace everything in the marked field with the text below","Focus the marked text field only. No typing or submission."]),
        ] {
            for (i,op) in [Operation::Click,Operation::Scroll(Direction::Up),Operation::Scroll(Direction::Down),
                Operation::SetText(" 動作確認 ".into()),Operation::FocusOnly].iter().enumerate() {
                let d=sample_window_action(lang,op,32,40,[5,6]);
                assert_eq!(d.header.badge,badge);
                assert_eq!(d.rows[1].1,names[i]);
                assert_eq!(d.body,None);
                if i==3 {assert_eq!(d.rows[2].1," 動作確認 ");assert!(d.rows[2].0.contains(if lang==Language::Ja {"前後に空白あり"}else{"Leading or trailing spaces"}));}
                else {assert_eq!(d.rows.len(),2);}
                assert!(d.picture.is_some());
            }
        }
    }

    #[test]
    fn window_action_review_mark_leaves_center_and_unrelated_pixels_unchanged() {
        use crate::window_action::Operation;
        for at in [[0,0],[31,39],[16,20]] {
            let d=sample_window_action(Language::Ja,&Operation::Click,32,40,at);
            let p=d.picture.unwrap();
            let paint=ReviewPicture::new(&p,RECT{left:0,top:0,right:32,bottom:40});
            let i=4*(at[1]*32+at[0]);
            assert_eq!(&paint.marked[i..i+4],&p.pixels[i..i+4]);
            assert_eq!(paint.marked.len(),p.pixels.len());
            assert_ne!(paint.marked,p.pixels);
        }
    }

    #[test]
    #[ignore = "draws hidden synthetic window-action approvals into memory and saves BMPs under target"]
    fn hidden_window_action_review_renders_full_picture() {
        use crate::window_action::Operation;
        let target=Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        ordinary_probe_path(&target,true);
        let output=target.join("review-window-probe");
        match fs::create_dir(&output) {
            Ok(())=>(),
            Err(error) if error.kind()==ErrorKind::AlreadyExists=>(),
            Err(error)=>panic!("diagnostic directory: {error}"),
        }
        ordinary_probe_path(&output,true);
        for (tag,language) in [("ja",Language::Ja),("en",Language::En)] {
            for (variant,op) in [("click",Operation::Click),("text",Operation::SetText("Ａ".repeat(128)))] {
                for (width,height,point) in [(640,240,[320,120]),(120,60,[0,0])] {
                    let d=sample_window_action(language,&op,width,height,point);
                    for (w,h) in [(1920,1032),(1280,720)] {
                        let now=Instant::now();
                        let clock=Arc::new(Mutex::new(ReviewClock::bounded(now,now+DIALOG_BUDGET)));
                        let input=WindowInput{review_id:"0123456789abcdef",display:&d,review_clock:&clock};
                        let work=RECT{right:w,bottom:h,..Default::default()};
                        // The longest text with the largest picture also fits a 1280x720 work area.
                        let window=report_review_failure(||Window::build_in(&input,test_presence(now),Some(work)))
                            .expect("synthetic review layout");
                        assert!(window.state.pause.get().is_null());
                        let hwnd=window.state.window.get();
                        let mut client=RECT::default();
                        let mut origin=POINT::default();
                        unsafe {
                            assert_eq!(IsWindowVisible(hwnd),0);
                            assert_ne!(GetClientRect(hwnd,&mut client),0);
                            assert_ne!(ClientToScreen(hwnd,&mut origin),0);
                        }
                        let rect=window.state.picture.borrow().as_ref().unwrap().rect;
                        assert_eq!(rect_size(rect),(width as i32,height as i32));
                        assert!(probe_contains(client,rect));
                        let children=command_probe_children(hwnd,window.theme(),origin);
                        assert!(children.iter().all(|c| !intersects(c.bounds,rect) && probe_contains(client,c.bounds)));
                        let memory=MemoryDc::new(hwnd,client.right,client.bottom);
                        window.theme().paint_scene(memory.dc,client,client,window.theme().ui_session.as_ref());
                        window.state.paint_picture(memory.dc,client,client);
                        assert!(window.state.picture_ready());
                        for (x,y) in [(point[0],point[1]),(width-1,height-1)] {
                            assert_eq!(memory.pixel(rect.left+x as i32,rect.top+y as i32),rgb(0x29,0x67,0x9c));
                        }
                        for child in children.iter().rev() {paint_command_probe_child(&window,memory.dc,child);}
                        fs::write(output.join(format!("window-action-{tag}-{variant}-{width}-{w}.bmp")),
                            command_probe_bmp(memory,client)).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "validates disabled and forged approval on a hidden synthetic review"]
    fn hidden_window_action_review_never_enables_before_paint_or_after_paint_error() {
        use crate::window_action::Operation;
        use windows_sys::Win32::{UI::WindowsAndMessaging::PostMessageW,UI::Input::KeyboardAndMouse::IsWindowEnabled};
        let now=Instant::now();
        let clock=Arc::new(Mutex::new(ReviewClock::bounded(now,now+DIALOG_BUDGET)));
        let d=sample_window_action(Language::Ja,&Operation::Click,120,60,[0,0]);
        let input=WindowInput{review_id:"0123456789abcdef",display:&d,review_clock:&clock};
        let work=RECT{right:1920,bottom:1032,..Default::default()};
        let window=Window::build_in(&input,test_presence(now),Some(work)).unwrap();
        let state=&window.state;
        let approve=state.approve.get();
        let hwnd=state.window.get();
        state.approve_guard_until.set(None);
        assert_eq!(unsafe{IsWindowEnabled(approve)},0);
        assert!(!state.picture_ready());
        state.visible.set(true); // Hidden test window remains a real hidden HWND.
        unsafe {
            SendMessageW(hwnd,WM_COMMAND,APPROVE_ID,approve as isize);
            assert_ne!(PostMessageW(hwnd,WM_COMMAND,APPROVE_ID,approve as isize),0);
        }
        for _ in 0..20 {if !window.dispatch_one().unwrap(){break;}}
        assert_eq!(state.answer.get(),None);
        let mut client=RECT::default();
        assert_ne!(unsafe {GetClientRect(hwnd,&mut client)},0);
        state.paint_picture(null_mut(),client,client);
        assert!(state.error.get().is_some());
        assert_eq!(unsafe{IsWindowEnabled(approve)},0);
        assert_eq!(state.answer.get(),None);
    }

    #[test]
    #[ignore = "paints a hidden synthetic command review into a memory DC and writes a diagnostic image under target/"]
    fn hidden_command_review_renders_every_argument_row_for_diagnosis() {
        let command = LaunchCommand::new(
            r"C:\Synthetic\Python313\python.exe".into(),
            vec!["-c".into(), "print('l3-b11-task-138ca944')".into()],
            r"C:\Synthetic\Repo\tests\real_mcp".into(), 60.0, 8192,
            "00000000000000000000000000000001".into(),
        ).expect("synthetic command");
        let display = DisplayText::new(&command, Language::Ja).expect("Japanese command display");
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        ordinary_probe_path(&target, true);
        let output = target.join("review-window-probe");
        match fs::create_dir(&output) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => panic!("could not create diagnostic directory: {error}"),
        }
        ordinary_probe_path(&output, true);

        for (width, height) in [(1920, 1032), (1280, 720)] {
            let now = Instant::now();
            let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
            let input = WindowInput { review_id: command.request_id(), display: &display, review_clock: &clock };
            let work = RECT { right: width, bottom: height, ..Default::default() };
            let mut window = report_review_failure(|| Window::build_in(&input, test_presence(now), Some(work)))
                .expect("hidden native command review");
            let hwnd = window.state.window.get();
            let mut client = RECT::default();
            let mut origin = POINT::default();
            // SAFETY: the test owns the hidden HWND and initialized client rectangle and origin.
            unsafe {
                assert_eq!(IsWindowVisible(hwnd), 0);
                assert_ne!(GetClientRect(hwnd, &mut client), 0, "GetClientRect: {}", std::io::Error::last_os_error());
                assert_ne!(ClientToScreen(hwnd, &mut origin), 0, "ClientToScreen: {}", std::io::Error::last_os_error());
            }

            window.request_art(ASSETS);
            let deadline = Instant::now() + Duration::from_secs(5);
            while window.art_result.is_some() && Instant::now() < deadline {
                window.collect_art();
                if window.art_result.is_some() { thread::sleep(Duration::from_millis(1)); }
            }
            let theme = window.theme();
            let layout = theme.layout.get().expect("hidden command layout");
            let art = if layout.band.is_some() {
                let pictures = theme.pictures.get().expect("art transferred to the hidden command window");
                assert!(pictures.images.iter().all(Option::is_some));
                "loaded"
            } else {
                "not requested (no band)"
            };
            let children = command_probe_children(hwnd, theme, origin);
            let memory = MemoryDc::new(hwnd, client.right, client.bottom);
            theme.paint_scene(memory.dc, client, client, theme.ui_session.as_ref());
            let paint: Vec<_> = children.iter().rev().map(|child|
                paint_command_probe_child(&window, memory.dc, child)).collect();
            let mut report = format!(
                "work={width}x{height} client={}x{} card={:?} band={:?} art={art} GDI+={}\n\
                 Parent hidden. Z indices run front to back. Rectangles are [left, top, right, bottom].\n\
                 Paint is reconstructed in memory from the hidden client and its controls.\n",
                client.right, client.bottom, probe_rect(layout.card), layout.band.map(probe_rect),
                theme.ui_session.is_some(),
            );
            for (z, (child, paint)) in children.iter().zip(paint.iter().rev()).enumerate() {
                writeln!(report, "z={z} class={} text={:?} rect={:?} IsWindowVisible={} WS_VISIBLE={} font={} paint={paint}",
                    child.class, child.text, probe_rect(child.bounds), child.visible,
                    child.style & WS_VISIBLE != 0, child.font).unwrap();
            }
            for (row, caption) in display.rows.iter().map(|(caption, _, _)| caption.as_str())
                .chain(std::iter::once(display.labels.pending_id)).enumerate()
            {
                let mark = match row { 1 => " ARG 1", 2 => " ARG 2", _ => "" };
                let pair = window.displayed.get(row);
                let controls: Vec<_> = children.iter().enumerate().filter(|(_, child)|
                    pair.is_some_and(|&(label, value)| child.hwnd == label || child.hwnd == value)).collect();
                let [(_, label), (_, value)] = controls.as_slice() else {
                    writeln!(report, "row={row}{mark} caption={caption:?} missing label or value control").unwrap();
                    continue;
                };
                let (a, b) = (label.bounds, value.bounds);
                let bounds = RECT { left: a.left.min(b.left), top: a.top.min(b.top),
                    right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) };
                let overlapping_z: Vec<_> = children.iter().enumerate()
                    .filter(|(_, child)| child.hwnd != label.hwnd && child.hwnd != value.hwnd
                        && intersects(bounds, child.bounds)).map(|(z, _)| z).collect();
                writeln!(report, "row={row}{mark} caption={caption:?} rect={:?} controls_z={:?} inside_card={} \
                    extends_past_card={} extends_past_client={} label_value_overlap={} overlapping_z={overlapping_z:?}",
                    probe_rect(bounds), [controls[0].0, controls[1].0],
                    probe_contains(layout.card, bounds), !probe_contains(layout.card, bounds),
                    !probe_contains(client, bounds), intersects(a, b)).unwrap();
            }

            // SAFETY: the test only queries its live HWND after offscreen rendering.
            assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
            let bmp_path = output.join(format!("command-{width}x{height}.bmp"));
            let report_path = output.join(format!("command-{width}x{height}.txt"));
            ordinary_probe_path(&bmp_path, false);
            ordinary_probe_path(&report_path, false);
            fs::write(bmp_path, command_probe_bmp(memory, client)).expect("write command diagnostic BMP");
            fs::write(report_path, report).expect("write command diagnostic row report");
        }
    }

    #[test]
    #[ignore = "uses native layout and readback on a hidden, inactive file review without input"]
    fn hidden_file_create_wraps_unbroken_values_in_both_languages() {
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let path = r"C:\Synthetic\WorkspaceArtifactProposalReviewCheckpointEditableNotesDecember2026Draft01.txt";
        let content = "synthetic note";
        let sha256 = crate::read_files::hex_digest(&Sha256::digest(content.as_bytes()));
        let proposal = FileProposal::Create { path: path.into(), content: content.into(), sha256: sha256.clone() };
        let id = "0123456789abcdef";
        let work = RECT { right: 1920, bottom: 1032, ..Default::default() };
        let mut failures = Vec::new();
        for (language, path_label) in [(Language::En, "Target path:"), (Language::Ja, "対象パス:")] {
            let display = DisplayText::file(&proposal, language).expect("synthetic file proposal");
            let input = WindowInput { review_id: id, display: &display, review_clock: &clock };
            let (result, diagnostics) = capture_diagnostics(|| report_review_failure(|| {
                Window::build_in(&input, test_presence(now), Some(work))
            }));
            let window = match result {
                Ok(window) => window,
                Err(error) => { failures.push((path_label, error, diagnostics)); continue; }
            };
            let hwnd = window.state.window.get();
            // SAFETY: query the test's own hidden window and UI-thread activation state.
            unsafe {
                assert_eq!(IsWindowVisible(hwnd), 0);
                assert_ne!(GetActiveWindow(), hwnd);
                assert_ne!(GetForegroundWindow(), hwnd);
            }
            assert!(control_text(window.body) == content, "file body readback mismatch");
            let (path_control, path_value) = window.displayed[display.overview.len() + 1];
            assert_eq!(control_text(path_control), path_label);
            assert!(control_text(path_value) == path, "path readback mismatch");
            assert!(control_text(window.displayed[display.overview.len() + 3].1) == sha256, "SHA-256 readback mismatch");
            assert!(control_text(window.displayed[display.overview.len() + display.rows.len()].1) == id, "review ID readback mismatch");
            let expected = display.overview.iter().map(String::as_str)
                .chain(display.rows.iter().map(|(_, value, _)| value.as_str()))
                .chain([id]).chain(display.after_id.iter().map(String::as_str));
            assert_eq!(window.displayed.len(), expected.clone().count());
            for ((label, value), expected) in window.displayed.iter().copied().zip(expected) {
                assert!(control_text(value) == expected, "value row readback mismatch");
                let mut client = RECT::default();
                // SAFETY: the rectangle is writable, and both queries are for the live child control.
                let (font, style) = unsafe {
                    assert_ne!(GetClientRect(value, &mut client), 0);
                    (SendMessageW(value, WM_GETFONT, 0, 0) as HGDIOBJ, GetWindowLongW(value, GWL_STYLE) as u32)
                };
                let measure = Measure::new(value, font).unwrap();
                let height = if label.is_null() {
                    assert_eq!(style & SS_EDITCONTROL, 0);
                    measure.height(expected, client.right).unwrap()
                } else {
                    assert_eq!(style & SS_EDITCONTROL, SS_EDITCONTROL);
                    measure.value_height(expected, client.right).unwrap()
                };
                assert!(height <= client.bottom);
                if value == path_value {
                    let (_, line_height) = measure.line_size(path).unwrap();
                    assert!(height > line_height + 2);
                    // SAFETY: read-only DPI queries on the live test DC selected for text measurement.
                    let (dpi_x, dpi_y) = unsafe { (GetDeviceCaps(measure.dc, LOGPIXELSX as i32), GetDeviceCaps(measure.dc, LOGPIXELSY as i32)) };
                    eprintln!("hidden file review: {path_label}, {dpi_x}x{dpi_y} logical DPI");
                    let actual = MemoryDc::new(value, client.right, client.bottom);
                    let reference = MemoryDc::new(value, client.right, client.bottom);
                    let brush = window.theme().static_colors(reference.dc, value, window.state.countdown.get());
                    let mut paint = client;
                    let text = wide(expected);
                    // SAFETY: paint the live hidden control and the same text into test-owned bitmaps only.
                    unsafe {
                        SendMessageW(value, WM_PRINTCLIENT, actual.dc as WPARAM, PRF_CLIENT as LPARAM);
                        assert_ne!(FillRect(reference.dc, &client, brush), 0);
                        let previous = SelectObject(reference.dc, font);
                        assert!(!previous.is_null() && previous as isize != -1);
                        let drawn = DrawTextW(reference.dc, text.as_ptr(), -1, &mut paint, DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL);
                        SelectObject(reference.dc, previous);
                        assert_eq!(drawn + 2, height);
                    }
                    for y in 0..client.bottom {
                        for x in 0..client.right {
                            assert_eq!(actual.pixel(x, y), reference.pixel(x, y), "{path_label} paint mismatch at ({x}, {y})");
                        }
                    }
                }
            }
            assert!(window.state.answer.get().is_none());
            drop(window);

            let small = RECT { right: 120, bottom: 90, ..Default::default() };
            let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
                Window::build_in(&input, test_presence(now), Some(small))
            }));
            assert!(matches!(result, Err(DialogError::Display)));
            assert_eq!(lines.last().map(String::as_str), Some("[DIAG] review display step=display:area_too_small area=120x90"));
        }
        assert!(failures.is_empty(), "hidden file review failures: {failures:?}");
    }

    #[test]
    #[ignore = "uses hidden native controls and paints into a memory DC without activating a review"]
    fn hidden_file_controls_respect_the_band_fonts_scroll_style_and_button_drawing() {
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let display = DisplayText::file(&FileProposal::Create { path: r"C:\Synthetic\Target.txt".into(),
            content: "synthetic\n".repeat(100), sha256: "1".repeat(64) }, Language::En).unwrap();
        let input = WindowInput { review_id: "synthetic-id", display: &display, review_clock: &clock };
        let mut frame = RECT::default();
        // SAFETY: the output rectangle is writable and the style matches our synthetic hidden window.
        assert_ne!(unsafe { AdjustWindowRectEx(&mut frame, WINDOW_STYLE, 0, 0) }, 0);
        let work = RECT { right: 1920.max(2 * (BANDED_CLIENT_WIDTH + rect_size(frame).0 + PAD)), bottom: 1080, ..Default::default() };
        let mut window = Window::build_in(&input, test_presence(now), Some(work)).expect("hidden native file review");
        let hwnd = window.state.window.get();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: the test inspects live windows it owns and lends initialized rectangles and point storage.
        unsafe {
            assert_eq!(IsWindowVisible(hwnd), 0);
            assert_ne!(GetClientRect(hwnd, &mut client), 0);
            assert_ne!(ClientToScreen(hwnd, &mut origin), 0);
        }
        let theme = window.theme();
        let layout = theme.layout.get().unwrap();
        let band = layout.band.expect("synthetic work area has room for the band");
        assert_eq!(theme.band_width(), 300);
        assert_eq!(client.right, 928);
        let scene = MemoryDc::new(hwnd, client.right, client.bottom);
        assert!(theme.ui_session.is_some());
        theme.paint_scene(scene.dc, client, client, theme.ui_session.as_ref());
        let center = ring_center(band);
        let x = (center.X + RING_RADIUS) as i32;
        let y = center.Y.round() as i32;
        assert!((x - 1..=x + 1).any(|x| scene.pixel(x, y) == CYAN));
        let x_text = layout.card.left + PAD + 2;
        let y_text = layout.header.heading.bottom + 10;
        assert_eq!(scene.pixel(x_text, y_text), CARD);
        theme.paint_scene(scene.dc, client, client, None);
        assert_eq!(scene.pixel(x_text, y_text), FLAT_CARD);
        assert_eq!(scene.pixel(x, y), BAND);

        window.request_art(ASSETS);
        // Bound the test only. Production uses try_recv in the existing review loop and never waits for art.
        let deadline = Instant::now() + Duration::from_secs(5);
        while window.art_result.is_some() && Instant::now() < deadline {
            window.collect_art();
            if window.art_result.is_some() {
                thread::sleep(Duration::from_millis(1));
            }
        }
        let pictures = window.theme().pictures.get().expect("art transferred from the decoder to the hidden window");
        assert!(pictures.images.iter().all(Option::is_some));
        let theme = window.theme();
        let mut count = 0;
        // SAFETY: walk only this thread's hidden review children and query their bounds.
        unsafe {
            let mut child = GetWindow(hwnd, GW_CHILD);
            while !child.is_null() {
                let mut rect = RECT::default();
                assert_ne!(GetWindowRect(child, &mut rect), 0);
                assert!(rect.left - origin.x > band.right && rect.left - origin.x >= layout.card.left);
                assert!(rect.right - origin.x <= layout.card.right);
                assert!(rect.top - origin.y >= layout.header.heading.bottom);
                assert!(rect.bottom - origin.y <= layout.card.bottom);
                count += 1;
                child = GetWindow(child, GW_HWNDNEXT);
            }
        }
        assert!(count >= 6);
        for id in [DENY_ID, APPROVE_ID, PAUSE_ID] {
            let mut bounds = RECT::default();
            // SAFETY: all three buttons belong to this still-hidden test window.
            assert_ne!(unsafe { GetWindowRect(window.state.button(id), &mut bounds) }, 0);
            assert_eq!(rect_size(bounds), (CORNER_BUTTON_WIDTH, CORNER_BUTTON_HEIGHT));
        }

        let body_style = WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32;
        let (_, id) = window.displayed.iter().copied().find(|(_, value)| control_text(*value) == input.review_id).unwrap();
        let id_label = window.displayed.iter().find(|&&(_, value)| value == id).unwrap().0;
        // SAFETY: read-only queries to this test's live controls. The fonts are owned by the window theme.
        unsafe {
            assert_eq!(GetWindowLongW(window.body, GWL_STYLE) as u32 & body_style, body_style);
            assert_eq!(SendMessageW(window.body, WM_GETFONT, 0, 0), theme.fonts.get(TextFace::Value) as isize);
            assert_eq!(SendMessageW(id, WM_GETFONT, 0, 0), theme.fonts.get(TextFace::Value) as isize);
            assert_eq!(SendMessageW(id_label, WM_GETFONT, 0, 0), theme.fonts.get(TextFace::Ui) as isize);
        }
        // SAFETY: send a vertical scroll message only to the hidden read-only edit, then read back its first visible line.
        unsafe {
            let before = SendMessageW(window.body, EM_GETFIRSTVISIBLELINE, 0, 0);
            SendMessageW(window.body, WM_VSCROLL, SB_LINEDOWN as WPARAM, 0);
            assert!(SendMessageW(window.body, EM_GETFIRSTVISIBLELINE, 0, 0) > before);
        }

        let memory = MemoryDc::new(hwnd, BUTTON_WIDTH, BUTTON_HEIGHT);
        let dc = memory.dc;
        // SAFETY: WM_CTLCOLORSTATIC borrows the live memory DC and the read-only edit child handle.
        let brush = unsafe { SendMessageW(hwnd, WM_CTLCOLORSTATIC, dc as WPARAM, window.body as LPARAM) };
        assert_eq!(brush, theme.palette.body.as_ref().unwrap().handle() as LRESULT);
        // SAFETY: read back the colors supplied to the edit DC after WM_CTLCOLORSTATIC.
        unsafe {
            assert_eq!(GetTextColor(dc), BODY_TEXT);
            assert_eq!(GetBkColor(dc), BODY_BACKGROUND);
        }
        for id in [DENY_ID, APPROVE_ID, PAUSE_ID] {
            for state in [0, ODS_FOCUS, ODS_DISABLED] {
                let item = DRAWITEMSTRUCT { CtlType: ODT_BUTTON, CtlID: id as u32, itemAction: ODA_DRAWENTIRE,
                    itemState: state, hwndItem: window.state.button(id), hDC: dc,
                    rcItem: RECT { left: 0, top: 0, right: BUTTON_WIDTH, bottom: BUTTON_HEIGHT }, ..Default::default() };
                // SAFETY: WM_DRAWITEM passes a fully initialized descriptor with a live test button and bitmap DC.
                unsafe {
                    let before = GetTextColor(dc);
                    assert_eq!(SendMessageW(hwnd, WM_DRAWITEM, id, std::ptr::from_ref(&item) as LPARAM), 1);
                    assert_eq!(GetPixel(dc, 0, 0), CARD);
                    assert_eq!(GetPixel(dc, BUTTON_WIDTH / 2, BUTTON_HEIGHT - 5) == PRIMARY, state == ODS_FOCUS);
                    assert_eq!(GetTextColor(dc), before);
                }
                if id == PAUSE_ID {
                    let expected = if state == ODS_DISABLED { GREY_TEXT } else { PRIMARY };
                    assert!((10..26).any(|y| (24..96).any(|x| memory.pixel(x, y) == expected)),
                        "Pause label pixels for state {state:#x}");
                }
            }
        }
        assert!(window.state.answer.get().is_none());
    }

    #[test]
    #[ignore = "uses only a hidden synthetic edit review and an offscreen memory DC; never approves a review"]
    fn hidden_file_edit_body_has_an_orange_focus_glow_outside_the_edit_only() {
        use windows_sys::Win32::UI::WindowsAndMessaging::EN_CHANGE;
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let display = DisplayText::file(&FileProposal::Edit { path: r"C:\Synthetic\Target.txt".into(),
            old_sha256: "1".repeat(64), new_sha256: "2".repeat(64), diff: "+synthetic\n".repeat(100) },
            Language::En).unwrap();
        let input = WindowInput { review_id: "synthetic-id", display: &display, review_clock: &clock };
        let mut frame = RECT::default();
        // SAFETY: the output rectangle is writable and the style matches our synthetic hidden window.
        assert_ne!(unsafe { AdjustWindowRectEx(&mut frame, WINDOW_STYLE, 0, 0) }, 0);
        let work = RECT { right: 1920.max(2 * (BANDED_CLIENT_WIDTH + rect_size(frame).0 + PAD)),
            bottom: 1080, ..Default::default() };
        let window = Window::build_in(&input, test_presence(now), Some(work)).expect("hidden native edit review");
        let hwnd = window.state.window.get();
        let theme = window.theme();
        let layout = theme.layout.get().unwrap();
        assert!(layout.band.is_some(), "synthetic work area should fit the band");
        assert_eq!(theme.body.get(), window.body);
        assert!(!window.body.is_null());
        let body = layout.body.unwrap();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: query only the test thread's own live hidden HWND; both outputs are writable.
        unsafe {
            assert_eq!(IsWindowVisible(hwnd), 0);
            assert_ne!(GetClientRect(hwnd, &mut client), 0);
            assert_ne!(ClientToScreen(hwnd, &mut origin), 0);
        }

        let bands = body_focus_bands(body);
        let coords = |r: RECT| [r.left, r.top, r.right, r.bottom];
        assert_eq!(bands.map(coords), [
            [body.left - 4, body.top - 4, body.right + 4, body.top],
            [body.left - 4, body.bottom, body.right + 4, body.bottom + 4],
            [body.left - 4, body.top, body.left, body.bottom],
            [body.right, body.top, body.right + 4, body.bottom],
        ]);
        let children = command_probe_children(hwnd, theme, origin);
        assert_eq!(children.iter().filter(|child| child.hwnd == window.body).count(), 1);
        for child in children {
            if child.hwnd == window.body {
                assert_eq!(coords(child.bounds), coords(body));
            } else {
                assert!(bands.iter().all(|&band| !intersects(band, child.bounds)),
                    "glow band touches another {} child at {:?}", child.class, coords(child.bounds));
            }
        }

        let scene = MemoryDc::new(hwnd, client.right, client.bottom);
        let x = body.left;
        let y = body.top + (body.bottom - body.top) / 2;
        let sentinel = color(0x12E64C);
        assert!(theme.ui_session.is_some(), "native test needs GDI+ as well as the fallback");
        assert!(!theme.body_focus.get());
        for session in [theme.ui_session.as_ref(), None] {
            for focused in [false, true] {
                theme.body_focus.set(focused);
                assert!(flat_fill(scene.dc, client, sentinel));
                // Clip each pass like the real update region. A full-parent
                // paint would also fill the background behind the child edit.
                for band in bands { theme.paint_scene(scene.dc, client, band, session); }
                if focused {
                    assert_eq!(scene.pixel(x - 1, y), color(0xFF8A1F));
                    assert_eq!(scene.pixel(x - 2, y), color(0xFF8A1F));
                    assert_eq!(scene.pixel(x - 3, y), color(0x6F4E33));
                    assert_eq!(scene.pixel(x - 4, y), color(0x34353B));
                } else {
                    assert_eq!(scene.pixel(x - 1, y), color(0x2E7099));
                    assert_ne!(scene.pixel(x - 2, y), color(0xFF8A1F));
                }
                assert_eq!(scene.pixel(x + 3, y), sentinel);
                assert_eq!(scene.pixel(x - 5, y), sentinel);
            }
        }

        theme.body_focus.set(false);
        let assert_focus = |focused| {
            assert_eq!(theme.body_focus.get(), focused);
            assert!(window.state.answer.get().is_none());
            assert!(window.state.error.get().is_none());
            // SAFETY: observe only the test thread's hidden parent.
            assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
        };
        let deny = window.state.deny.get();
        let pause = window.state.pause.get();
        assert!(!deny.is_null() && !pause.is_null());
        // SAFETY: these non-button notifications address the test's hidden
        // parent; they are neither an input release nor a button command.
        unsafe {
            SendMessageW(hwnd, WM_COMMAND, (EN_SETFOCUS as WPARAM) << 16 | DENY_ID, deny as LPARAM);
            SendMessageW(hwnd, WM_COMMAND, (EN_SETFOCUS as WPARAM) << 16 | FILE_BODY_ID, 0);
        }
        assert_focus(false);
        window.focus(window.body).expect("focus only the hidden read-only edit");
        assert_focus(true);
        // SAFETY: EN_CHANGE is a notification only and its live edit HWND is this window's child.
        unsafe { SendMessageW(hwnd, WM_COMMAND, (EN_CHANGE as WPARAM) << 16 | FILE_BODY_ID, window.body as LPARAM); }
        assert_focus(true);
        window.focus(deny).expect("move focus only; do not press deny");
        assert_focus(false);
        window.focus(window.body).expect("return focus to the hidden read-only edit");
        assert_focus(true);
        window.focus(pause).expect("move focus only; do not press pause");
        assert_focus(false);
    }

    fn installed_consolas(dc: HDC) -> bool {
        unsafe extern "system" fn found(_: *const LOGFONTW, _: *const TEXTMETRICW, _: u32, data: LPARAM) -> i32 {
            // SAFETY: EnumFontFamiliesExW synchronously passes the pointer to our writable bool.
            unsafe { *(data as *mut bool) = true; }
            0
        }
        let mut family = LOGFONTW { lfCharSet: DEFAULT_CHARSET, ..Default::default() };
        let mut present = false;
        for (out, unit) in family.lfFaceName.iter_mut().zip("Consolas".encode_utf16()) { *out = unit; }
        // SAFETY: the DC and the initialized family/output storage live through synchronous enumeration.
        unsafe { EnumFontFamiliesExW(dc, &family, Some(found), std::ptr::from_mut(&mut present) as LPARAM, 0); }
        present
    }

    #[test]
    #[ignore = "queries native fonts and hidden controls without activating a review"]
    fn backslash_values_id_body_and_diff_legend_select_the_same_value_font() {
        let path = r"C:\Synthetic\日本語.txt";
        let review_id = r"synthetic\id";
        let proposal = FileProposal::Edit { path: path.into(), old_sha256: "1".repeat(64),
            new_sha256: "2".repeat(64), diff: "+日本語\\path\r\n".into() };
        for language in [Language::En, Language::Ja] {
            let now = Instant::now();
            let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
            let display = DisplayText::file(&proposal, language).unwrap();
            let input = WindowInput { review_id, display: &display, review_clock: &clock };
            let window = Window::build(&input, test_presence(now)).expect("hidden edit review");
            let hwnd = window.state.window.get();
            let font = window.theme().fonts.get(TextFace::Value);
            let measure = Measure::new(hwnd, font).expect("select actual value font into a DC");
            if installed_consolas(measure.dc) {
                let mut name = [0; 32];
                // SAFETY: the DC has the theme font selected and GetTextFaceW writes into this live array.
                let len = unsafe { GetTextFaceW(measure.dc, name.len() as i32, name.as_mut_ptr()) };
                assert!(len > 0);
                let end = name.iter().position(|&unit| unit == 0).unwrap();
                assert_eq!(String::from_utf16(&name[..end]).unwrap(), "Consolas");
            }
            assert_eq!(control_text(window.body), display.body.as_deref().unwrap());
            let legend = display.after_id.last().unwrap();
            assert!(legend.contains(r"\r") && legend.contains(r"\\"));
            for text in [path, "1".repeat(64).as_str(), "2".repeat(64).as_str(), review_id, legend] {
                let &(_, control) = window.displayed.iter().find(|&&(_, control)| control_text(control) == text).unwrap();
                // SAFETY: query this test's hidden control and the font remains owned by its theme.
                assert_eq!(unsafe { SendMessageW(control, WM_GETFONT, 0, 0) }, font as LRESULT);
            }
            // SAFETY: read-only queries against the still-hidden window and its native edit control.
            unsafe {
                assert_eq!(SendMessageW(window.body, WM_GETFONT, 0, 0), font as LRESULT);
                assert_eq!(IsWindowVisible(hwnd), 0);
            }
            assert!(window.state.answer.get().is_none());
        }
        let argument = r"日本\語";
        let command = command(5, &[argument], 10.0, 128);
        let display = DisplayText::new(&command, Language::Ja).unwrap();
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let window = Window::build(&WindowInput { review_id, display: &display, review_clock: &clock }, test_presence(now)).unwrap();
        for &(_, child) in &window.displayed[..3] {
            // SAFETY: the executable, argument and CWD controls are live and hidden.
            assert_eq!(unsafe { SendMessageW(child, WM_GETFONT, 0, 0) }, window.theme().fonts.get(TextFace::Value) as LRESULT);
        }
        assert_eq!(control_text(window.displayed[1].1), argument);
        assert!(window.theme().layout.get().unwrap().notices.iter().all(Option::is_none));
    }

    #[test]
    #[ignore = "uses native text measurement on a hidden, undecided review"]
    fn unbroken_value_can_choose_the_wider_no_band_layout() {
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let seed = command(1, &[], 10.0, 128);
        let seed = DisplayText::new(&seed, Language::En).unwrap();
        let input = WindowInput { review_id: "synthetic-id", display: &seed, review_clock: &clock };
        let work = RECT { right: 1920, bottom: 1032, ..Default::default() };
        let window = Window::build_in(&input, test_presence(now), Some(work)).expect("hidden native review");
        let layout = |work_width, max_height| {
            plan_layout((work_width, max_height + 2 * PAD), (16, 0), |width, height, band, full| {
                window.measure_layout(&input, width, height, band, full)
            }).unwrap()
        };
        let short = layout(1920, BANDED_MIN_CLIENT_HEIGHT - 1);
        assert!(short.decoration.band.is_none());
        let enough = layout(1920, BANDED_MIN_CLIENT_HEIGHT);
        assert!(enough.decoration.band.is_some());
        assert_eq!(enough.client.bottom, BANDED_MIN_CLIENT_HEIGHT);
        let narrow = layout(422, 736);
        for [x, y, w, h] in narrow.buttons {
            let card = narrow.decoration.card;
            let cut = narrow.decoration.card_cut;
            assert_eq!((w, h), (120, 36));
            assert!(x >= card.left && x + w <= card.right && y >= card.top && y + h <= card.bottom);
            assert!(x - card.left + y - card.top >= cut);
            assert!(card.right - (x + w) + y - card.top >= cut);
            assert!(x - card.left + card.bottom - (y + h) >= cut);
            assert!(card.right - (x + w) + card.bottom - (y + h) >= cut);
        }
        let hwnd = window.state.window.get();
        let mono = Measure::new(hwnd, window.theme().fonts.get(TextFace::Value)).unwrap();
        let value = (1..200).map(|n| "0".repeat(n))
            .find(|text| matches!(mono.line_size(text), Ok((w, _)) if (460..=480).contains(&w))).unwrap();
        // Each argument wraps only in the banded card. Together they can exceed the available height.
        let command = command(2, &[value.as_str(); 9], 10.0, 128);
        let display = DisplayText::new(&command, Language::En).unwrap();
        let input = WindowInput { display: &display, ..input };
        let banded = window.measure_layout(&input, BANDED_CLIENT_WIDTH, 736, true, true)
            .unwrap_or_else(|error| panic!("banded layout: {error:?} {:?}", REVIEW_DIAGNOSTIC.take().map(|step| step.to_string())));
        let wide = window.measure_layout(&input, CARD_WIDTH + 2 * FRAME_PAD, 736, false, true).unwrap();
        assert!(banded.rows[1].bounds[3] > wide.rows[1].bounds[3]);
        let max_height = wide.client.bottom.max(BANDED_MIN_CLIENT_HEIGHT);
        assert!(banded.client.bottom > max_height);
        let (result, lines) = capture_diagnostics(|| report_review_failure(|| {
            window.measure_layout(&input, BANDED_CLIENT_WIDTH, max_height, true, true)
        }));
        assert!(matches!(result, Err(DialogError::Display)));
        assert_eq!(lines, ["[DIAG] review display step=display:row_limit"]);
        let plan = plan_layout((1920, max_height + 2 * PAD), (16, 0), |width, height, band, full| {
            window.measure_layout(&input, width, height, band, full)
        }).expect("same review fits a wider card");
        assert!(plan.decoration.band.is_none());
        assert!(plan.rows.iter().any(|row| row.value == value));
        assert!(window.state.answer.get().is_none());
    }

    #[test]
    #[ignore = "measures the compact countdown on a hidden, undecided review"]
    fn a_height_limited_legacy_width_keeps_the_countdown_inline() {
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let command = command(1, &[], 10.0, 128);
        let display = DisplayText::new(&command, Language::En).unwrap();
        let input = WindowInput { review_id: "synthetic-id", display: &display, review_clock: &clock };
        let window = Window::build(&input, test_presence(now)).expect("hidden native review");
        let (width, frame_width) = (550, 16);
        let legacy_timer_width = width - 3 * 106 - 2 * ROW_GAP - 3 * PAD;
        assert_eq!(legacy_timer_width, 174);
        let ui = Measure::new(window.state.window.get(), window.theme().fonts.get(TextFace::Ui)).unwrap();
        let labels = &display.labels;
        let legacy_timer_height = ui.height(&(labels.paused)(DIALOG_BUDGET.as_secs(), DIALOG_PAUSE_CAP.as_secs()), legacy_timer_width)
            .unwrap().max(ui.height(&(labels.remaining)(DIALOG_BUDGET.as_secs()), legacy_timer_width).unwrap());
        let roomy = window.measure_layout(&input, width, 736, false, false).unwrap();
        let [_, row_top, _, row_height] = roomy.rows.last().unwrap().bounds;
        let legacy_height = row_top + row_height + ROW_GAP + 2 * PAD + 32.max(legacy_timer_height);
        let work = (width + frame_width + 2 * PAD, legacy_height + 2 * PAD);
        let compact = plan_layout(work, (frame_width, 0), |width, height, band, full| {
            window.measure_layout(&input, width, height, band, full)
        }).expect("short desktop still fits the legacy content and the full-sized buttons");
        assert!(compact.decoration.header.strip.is_none());
        assert_eq!(compact.countdown[2], legacy_timer_width);
        assert!(compact.countdown[0] + compact.countdown[2] < compact.buttons[0][0]);
        for [_, y, button_width, button_height] in compact.buttons {
            assert_eq!((y, button_width, button_height), (compact.countdown[1], 120, 36));
        }
        assert!(compact.client.bottom <= legacy_height);
        assert!(window.state.answer.get().is_none());
    }

    #[test]
    #[ignore = "paints opaque synthetic art into a hidden window's memory DC"]
    fn picture_cannot_paint_a_pixel_in_the_chamfer_cutout() {
        let now = Instant::now();
        let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
        let window = hidden_review(&clock, test_presence(now));
        let hwnd = window.state.window.get();
        let memory = MemoryDc::new(hwnd, 80, 80);
        let canvas = RECT { right: 80, bottom: 80, ..Default::default() };
        let inner = inset(canvas, 6);
        let session = GdiPlus::start().expect("decoder GDI+ session");
        // A solid-green 32 × 32 24-bit BMP, with a BITMAPINFOHEADER and no row padding.
        let mut bmp = vec![0; 54 + 32 * 32 * 3];
        let len = bmp.len() as u32;
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&len.to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&32u32.to_le_bytes());
        bmp[22..26].copy_from_slice(&32u32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&24u16.to_le_bytes());
        for pixel in bmp[54..].chunks_exact_mut(3) { pixel[1] = 255; }
        let picture = Picture::decode(&bmp).expect("opaque synthetic bitmap");
        let marker = color(0xA319C7);
        assert!(flat_fill(memory.dc, canvas, marker));
        // The image covers the entire clip rectangle, including the unchamfered corner.
        picture.draw(memory.dc, inner, inner, canvas);
        assert_eq!(memory.pixel(9, 9), marker);
        assert_eq!(memory.pixel(19, 9), color(0x00FF00));
        assert_eq!(memory.pixel(40, 40), color(0x00FF00));
        drop(picture);
        drop(session);
        assert!(window.state.answer.get().is_none());
    }
}

#[test]
#[ignore = "uses native Windows controls without showing or acting on a review"]
fn hidden_timer_and_move_messages_latch_expiry_and_presence_revocation() {
    for message in [WM_TIMER, WM_MOVING, WM_SIZING] {
        for (expired, expected) in [(true, Ok(DialogDecision::Expired)), (false, Err(DialogError::Invalidated))] {
            let now = Instant::now();
            let start = if expired { now - DIALOG_BUDGET } else { now };
            let clock = Arc::new(Mutex::new(ReviewClock::new(start)));
            let presence = test_presence(now);
            let window = hidden_review(&clock, Arc::clone(&presence));
            if !expired { presence.revoke(); }
            let hwnd = window.state.window.get();
            let mut rect = RECT::default();
            // SAFETY: these notification messages target this thread's live hidden window.
            // The simulated move/size notification borrows a valid writable screen rectangle.
            unsafe {
                assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
                if message == WM_TIMER {
                    SendMessageW(hwnd, message, REVIEW_TIMER_ID, 0);
                } else {
                    SendMessageW(hwnd, message, 0, &mut rect as *mut RECT as LPARAM);
                }
                assert_eq!(IsWindowVisible(hwnd), 0);
            }
            assert_eq!(window.state.outcome(Instant::now()), Some(expected));
            assert_eq!(window.state.answer.get(), expected.ok());
            assert_eq!(window.state.error.get(), expected.err());
        }
    }
}

#[test]
#[ignore = "uses native Windows controls without showing or acting on a review"]
fn hidden_window_has_minimize_box_and_deny_stays_enabled_through_approve_guard() {
    let now = Instant::now();
    let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
    let window = hidden_review(&clock, test_presence(now));
    let hwnd = window.state.window.get();
    let approve = window.state.approve.get();
    let deny = window.state.deny.get();
    let guard_end = window.state.approve_guard_until.get().expect("guard set when built");
    // SAFETY: inspect this test thread's own hidden window style and child button states.
    unsafe {
        assert_ne!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_MINIMIZEBOX, 0);
        assert_eq!(IsWindowVisible(hwnd), 0);
        assert_eq!(IsWindowEnabled(approve), 0);
        assert_ne!(IsWindowEnabled(deny), 0);
    }
    window.state.timer_tick(guard_end - Duration::from_millis(1));
    // SAFETY: the same hidden, live child control remains owned by this thread.
    assert_eq!(unsafe { IsWindowEnabled(approve) }, 0);
    window.state.timer_tick(guard_end);
    // SAFETY: inspect the test's live child controls after the timer tick, without clicking either button.
    unsafe {
        assert_ne!(IsWindowEnabled(approve), 0);
        assert_ne!(IsWindowEnabled(deny), 0);
    }
}

#[test]
#[ignore = "moves a hidden native Windows window without activating it"]
fn hidden_window_bounds_clamp_to_nearest_monitor_work_area() {
    let now = Instant::now();
    let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
    let window = hidden_review(&clock, test_presence(now));
    let hwnd = window.state.window.get();
    let flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER;
    let current_bounds = || {
        let mut actual = RECT::default();
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        // SAFETY: the hidden window is live and the output structures are sized and writable.
        unsafe {
            assert_ne!(GetWindowRect(hwnd, &mut actual), 0);
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            assert!(!monitor.is_null());
            assert_ne!(GetMonitorInfoW(monitor, &mut info), 0);
            assert_eq!(IsWindowVisible(hwnd), 0);
        }
        (actual, info.rcWork)
    };
    let inside = |actual: RECT, work: RECT| {
        actual.left >= work.left && actual.top >= work.top && actual.right <= work.right && actual.bottom <= work.bottom
    };
    let assert_inside_work_area = || {
        let (actual, work) = current_bounds();
        assert!(inside(actual, work));
        assert_eq!(window.state.error.get(), None);
    };
    // SAFETY: move only this thread's hidden window, preserving size, z-order and activation.
    assert_ne!(unsafe { SetWindowPos(hwnd, null_mut(), -100_000, -100_000, 0, 0, flags) }, 0);
    assert_inside_work_area();

    for (message, wparam) in [(WM_SETTINGCHANGE, SPI_SETWORKAREA as WPARAM), (WM_SIZE, SIZE_RESTORED as WPARAM)] {
        // SAFETY: bypass the placement notification on this hidden window to simulate previously valid geometry
        // outside the current work area. Windows may constrain the requested coordinates.
        assert_ne!(unsafe { SetWindowPos(hwnd, null_mut(), -100_000, -100_000, 0, 0, flags | SWP_NOSENDCHANGING) }, 0);
        let (before, work) = current_bounds();
        assert!(!inside(before, work));
        if message == WM_SIZE {
            window.state.handle_message(WM_SIZE, SIZE_MINIMIZED as WPARAM, 0);
            window.state.handle_message(WM_SETTINGCHANGE, SPI_SETWORKAREA as WPARAM, 0);
            let (minimized, _) = current_bounds();
            assert_eq!((minimized.left, minimized.top), (before.left, before.top));
        }
        window.state.handle_message(message, wparam, 0);
        assert_inside_work_area();
    }
}

#[test]
#[ignore = "inspects hidden Windows controls without acquiring mouse capture"]
fn hidden_scrollbar_cancellation_targets_only_the_review_window_or_its_child() {
    let now = Instant::now();
    let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
    let display = DisplayText::file(&FileProposal::Create {
        path: r"C:\Synthetic\New.txt".into(), content: "synthetic text".into(), sha256: "1".repeat(64),
    }, Language::En).unwrap();
    let window = Window::build(&WindowInput { review_id: "synthetic-id", display: &display, review_clock: &clock },
        test_presence(now)).expect("hidden file review");
    let hwnd = window.state.window.get();
    assert!(!window.body.is_null());
    // SAFETY: query the shell's desktop HWND for an unrelated handle, and confirm our test window is hidden.
    let outside = unsafe { assert_eq!(IsWindowVisible(hwnd), 0); GetDesktopWindow() };
    assert!(!outside.is_null());
    assert_eq!(window.state.modal_cancel_target(null_mut()), None);
    assert_eq!(window.state.modal_cancel_target(window.body), Some(window.body));
    assert_eq!(window.state.modal_cancel_target(hwnd), Some(hwnd));
    window.state.moving.set(true);
    assert_eq!(window.state.modal_cancel_target(outside), None);
    assert_eq!(window.state.modal_cancel_target(null_mut()), Some(hwnd));
}

/// Owner's manual look check: shows one real review window built by the production code.
/// It needs SORA_REVIEW_PREVIEW=1 and otherwise returns at once, so suites never open a window.
/// The decision is only printed. Nothing is written, launched or recorded.
#[test]
#[ignore = "manual Owner preview: shows a real review window only with SORA_REVIEW_PREVIEW=1; nothing runs"]
fn manual_owner_preview_of_a_file_edit_review() {
    if std::env::var_os("SORA_REVIEW_PREVIEW").is_none_or(|value| value != "1") {
        return;
    }
    let language = if std::env::var_os("SORA_REVIEW_PREVIEW_LANG").is_some_and(|value| value == "en") {
        Language::En
    } else {
        Language::Ja
    };
    let diff = "@@ -1,4 +1,4 @@\n タイトル: 週報（見た目確認用のダミー）\n-日付: 2026-12-16\n+日付: 2026-12-17\n 本文はそのまま\n-担当: 未定\n+担当: ミオ\n";
    let display = DisplayText::file(&FileProposal::Edit {
        path: r"C:\Synthetic\Preview\weekly.md".into(), old_sha256: "1".repeat(64),
        new_sha256: "2".repeat(64), diff: diff.into(),
    }, language).expect("synthetic preview proposal");
    let now = Instant::now();
    let clock = Arc::new(Mutex::new(ReviewClock::new(now)));
    let last_step = AtomicU8::new(UiStep::Build as u8);
    let result = run(WindowInput { review_id: "'preview-only-0000'", display: &display, review_clock: &clock },
        test_presence(now), &last_step, &UiLoopGaps::default());
    println!("PREVIEW_RESULT {result:?} (preview only: nothing was executed)");
}