use std::{
    cell::{Cell, OnceCell, RefCell},
    ffi::c_void,
    fmt,
    ptr::{NonNull, null, null_mut},
    rc::Rc,
    sync::{Arc, Mutex, atomic::{AtomicU8, AtomicU64, Ordering}, mpsc},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{COLORREF, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_FAILED, WPARAM},
    Graphics::{
        Dwm::{DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY, StretchDIBits,
            BeginPaint, COLOR_WINDOW, ClientToScreen, CreateFontIndirectW, CreateSolidBrush, DC_PEN,
            ANTIALIASED_QUALITY, DEFAULT_CHARSET, DEFAULT_GUI_FONT, DT_CALCRECT, DT_CENTER, DT_EDITCONTROL, DT_NOPREFIX, DT_SINGLELINE,
            DT_VCENTER, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect, GetDC,
            GetMonitorInfoW, GetObjectW, GetStockObject, GetTextFaceW, HBRUSH, HDC, HGDIOBJ,
            IntersectClipRect, InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect,
            MonitorFromWindow, NULL_BRUSH, PAINTSTRUCT, ReleaseDC, RestoreDC, RoundRect, SC_SCREENSAVE,
            SaveDC, SelectObject, SetBkColor, SetBkMode, SetDCPenColor, SetTextCharacterExtra, SetTextColor, TRANSPARENT,
        },
        GdiPlus::{
            CombineModeIntersect, FillModeAlternate, GdipAddPathEllipse, GdipAddPathPolygon,
            GdipCreateBitmapFromStream, GdipCreateFromHDC, GdipCreateLineBrush, GdipCreatePath,
            GdipCreatePathGradientFromPath, GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush,
            GdipDeleteGraphics, GdipDeletePath, GdipDeletePen, GdipDisposeImage, GdipDrawArc,
            GdipDrawEllipse, GdipDrawImageRectI, GdipDrawLine, GdipDrawPolygon, GdipFillEllipse,
            GdipFillPolygon2, GdipFillRectangle, GdipGetImageHeight, GdipGetImageWidth,
            GdipImageForceValidation, GdipSetClipPath, GdipSetClipRectI, GdipSetInterpolationMode,
            GdipSetLinePresetBlend, GdipSetPathGradientPresetBlend, GdipSetSmoothingMode,
            GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBrush, GpGraphics, GpImage, GpPath,
            GpPen, InterpolationModeHighQualityBicubic, Ok as GDIP_OK, PointF, SmoothingModeAntiAlias,
            Status, UnitPixel, WrapModeTileFlipXY,
        },
    },
    System::{Diagnostics::Debug::MessageBeep, LibraryLoader::GetModuleHandleW, SystemServices::SS_EDITCONTROL},
    UI::{
        Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, ODT_BUTTON},
        Input::{
            GetCurrentInputMessageSource, IMO_HARDWARE, INPUT_MESSAGE_ORIGIN_ID, INPUT_MESSAGE_SOURCE,
            KeyboardAndMouse::{
                EnableWindow, GetCapture, GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_F4,
                VK_RETURN, VK_SHIFT, VK_SPACE, VK_TAB,
            },
        },
        Shell::SHCreateMemStream,
        WindowsAndMessaging::{
            AdjustWindowRectEx, BS_OWNERDRAW, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, EN_KILLFOCUS, EN_SETFOCUS, ES_AUTOVSCROLL, ES_MULTILINE, ES_READONLY,
            FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GetClientRect, GetForegroundWindow,
            GetSystemMetrics, GetWindowRect, GetWindowTextW,
            HTCAPTION, HTCLOSE, HTMINBUTTON, IDC_ARROW, ISMEX_NOSEND, InSendMessageEx, IsChild, IsIconic, IsWindowVisible,
            KillTimer, LoadCursorW,
            MB_ICONEXCLAMATION, MSG,
            MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, POINTER_MESSAGE_FLAG_CANCELED,
            PeekMessageW, QS_ALLINPUT,
            RegisterClassW, SC_CLOSE, SC_MINIMIZE, SC_MONITORPOWER, SC_MOVE, SC_RESTORE, SIZE_MINIMIZED, SM_CMONITORS,
            SPI_GETWORKAREA, SPI_SETWORKAREA, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW,
            SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, SystemParametersInfoW, TranslateMessage,
            UnregisterClassW, WA_INACTIVE, WINDOWPOS, WM_ACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_COMMAND,
            WM_CONTEXTMENU, WM_CTLCOLORSTATIC, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP,
            WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE,
            WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOVING, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCMBUTTONDBLCLK,
            WM_NCPOINTERDOWN, WM_NCPOINTERUP, WM_NCPOINTERUPDATE, WM_NCXBUTTONDBLCLK, WM_NCXBUTTONDOWN, WM_PAINT,
            WM_POINTERCAPTURECHANGED, WM_POINTERDOWN, WM_POINTERENTER, WM_POINTERHWHEEL,
            WM_POINTERLEAVE, WM_POINTERUP, WM_POINTERUPDATE, WM_POINTERWHEEL, WM_QUIT, WM_SETFONT,
            WM_SETTINGCHANGE, WM_SIZE, WM_SIZING, WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP,
            WM_TIMER, WM_WINDOWPOSCHANGING,
            WNDCLASSW,
            WS_CAPTION, WS_CHILD, WS_DISABLED, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
        },
    },
};
use windows_sys::core::{IUnknown_Vtbl, w};

use super::{DIALOG_BUDGET, DIALOG_PAUSE_CAP, DialogDecision, DialogError, DialogInput, FILE_BODY_MAX_UNITS,
    FileDialogInput, FileProposal, LaunchCommand, Language, OwnerDialog, SharedReviewClock,
    WindowActionKind, WindowActionProposal, WindowPicture,
    PRESENCE_CHECKS, REVIEW_DIAGNOSTIC, PresenceChecks, ReviewDiagnostic, display_failure, invalidated,
    unavailable, unavailable_os, unavailable_panic,
    write_diagnostic};

const MAX_TEXT_UNITS: usize = 4096;
const POLL_MS: u32 = 75;
const REVIEW_TIMER_ID: usize = 1;
const MAX_CHECK_AGE: Duration = Duration::from_millis(150);
const APPROVAL_GUARD: Duration = Duration::from_secs(1);
const PAD: i32 = 16;
const CARD_WIDTH: i32 = 704;
const BAND_WIDTH: i32 = 300;
const BAND_GAP: i32 = 14;
const FRAME_PAD: i32 = 22;
const CARD_CUT: i32 = 16;
const COMPACT_CARD_CUT: i32 = 8;
const BANDED_CLIENT_WIDTH: i32 = 928;
const BAND_CUT: i32 = 14;
const BAND_INSET: i32 = 3;
const INNER_BAND_CUT: i32 = 12;
const BRAND_HEIGHT: i32 = 78;
const ART_BOTTOM_PAD: i32 = 34;
// The 360×380 hurry image rounds to 310 px at the 294 px inner band width.
const BANDED_MIN_CLIENT_HEIGHT: i32 = 2 * FRAME_PAD + BRAND_HEIGHT + 310 + ART_BOTTOM_PAD;
const RING_RADIUS: f32 = 122.0;
const HEADER_PAD: i32 = 6;
const BADGE_PAD: i32 = 8;
const HEADER_STRIP: &str = "❯_ OWNER REVIEW / LOCAL ONLY";
const ROW_GAP: i32 = 5;
const LABEL_WIDTH: i32 = 166;
const COMPACT_LABEL_WIDTH: i32 = 80;
const COMPACT_LABEL_GAP: i32 = 8;
const BUTTON_WIDTH: i32 = 120;
const BUTTON_HEIGHT: i32 = 36;
const CORNER_BUTTON_WIDTH: i32 = 150;
const CORNER_BUTTON_HEIGHT: i32 = 44;
const CORNER_GAP: i32 = 12;
const FILE_BODY_ID: usize = 3;
const FILE_BODY_HEIGHT: i32 = 240;
const FILE_BODY_MIN_HEIGHT: i32 = 80;
const DENY_ID: usize = 1;
const APPROVE_ID: usize = 2;
const PAUSE_ID: usize = 4;
const WINDOW_STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
const ALT_CONTEXT: LPARAM = 1 << 29;
// SS_LEFT | SS_NOPREFIX from WinUser.h: word wrap and literal ampersands.
const STATIC_STYLE: u32 = 0x0080;

const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    red as COLORREF | (green as COLORREF) << 8 | (blue as COLORREF) << 16
}

const fn color(hex: u32) -> COLORREF {
    rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const fn argb(alpha: u8, hex: u32) -> u32 { (alpha as u32) << 24 | hex }
const fn solid(hex: u32) -> u32 { argb(255, hex) }

const BACKGROUND: COLORREF = rgb(0x0B, 0x16, 0x30);
const CARD: COLORREF = color(0x102640);
const FLAT_CARD: COLORREF = color(0x13234A);
const CARD_BORDER: COLORREF = rgb(0x1E, 0x88, 0xFF);
const BAND: COLORREF = rgb(0x10, 0x1D, 0x3A);
const PRIMARY: COLORREF = rgb(0xFF, 0xFF, 0xFF);
const SECONDARY: COLORREF = rgb(0xB8, 0xC4, 0xDA);
const ACCENT: COLORREF = rgb(0xFF, 0x8A, 0x1F);
const DENY: COLORREF = rgb(0xC8, 0x3A, 0x3A);
const APPROVE: COLORREF = rgb(0x1E, 0x6F, 0xD9);
const GREY: COLORREF = rgb(0x3A, 0x47, 0x66);
const GREY_TEXT: COLORREF = color(0x91ABC1);
const CYAN: COLORREF = color(0x56D9FF);
const CAUTION: COLORREF = color(0x2B2140);
const INFORMATION: COLORREF = color(0x0F2C48);
const BODY_BACKGROUND: COLORREF = color(0x06101E);
const BODY_TEXT: COLORREF = color(0xE8EEF9);
const BODY_FRAME: COLORREF = color(0x2E7099);
const BODY_GLOW_MIDDLE: COLORREF = color(0x6F4E33);
const BODY_GLOW_OUTER: COLORREF = color(0x34353B);
const BODY_FOCUS_WIDTH: i32 = 4;

const ASSETS: [&[u8]; 3] = [
    include_bytes!("assets/sora-waiting.png"),
    include_bytes!("assets/sora-paused.png"),
    include_bytes!("assets/sora-hurry.png"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Face {
    #[default]
    Waiting,
    Paused,
    Hurry,
}

fn face(remaining: Duration, paused: bool) -> Face {
    if paused { Face::Paused }
    else if remaining <= Duration::from_secs(10) { Face::Hurry }
    else { Face::Waiting }
}

fn band_fits(work_width: i32, native_frame_width: i32) -> bool {
    work_width / 2 - native_frame_width - PAD >= BANDED_CLIENT_WIDTH
}

fn display_in_work_area(error: DialogError, area: (i32, i32)) -> DialogError {
    if error == DialogError::Display && let Some(ReviewDiagnostic::Display { step, .. }) = REVIEW_DIAGNOSTIC.get() {
        REVIEW_DIAGNOSTIC.set(Some(ReviewDiagnostic::Display { step, area: Some(area) }));
    }
    error
}

fn plan_layout<T>(
    work: (i32, i32), frame: (i32, i32), mut measure: impl FnMut(i32, i32, bool, bool) -> Result<T, DialogError>,
) -> Result<T, DialogError> {
    let (work_width, work_height) = work;
    let (frame_width, frame_height) = frame;
    let available = work_width - frame_width - 2 * PAD;
    let max_height = (work_height - frame_height - 2 * PAD).min(736);
    if available < LABEL_WIDTH + 3 * PAD + 160 || max_height < 180 {
        return Err(display_in_work_area(display_failure("display:area_too_small"), work));
    }
    if band_fits(work_width, frame_width) && max_height >= BANDED_MIN_CLIENT_HEIGHT {
        match measure(BANDED_CLIENT_WIDTH, max_height, true, true) {
            Err(DialogError::Display) => REVIEW_DIAGNOSTIC.set(None),
            result => return result,
        }
    }
    let width = available.min(CARD_WIDTH + 2 * FRAME_PAD);
    match measure(width, max_height, false, true) {
        Err(DialogError::Display) => REVIEW_DIAGNOSTIC.set(None),
        result => return result,
    }
    measure(available.min(CARD_WIDTH), max_height, false, false).map_err(|error| display_in_work_area(error, work))
}

#[derive(Clone, Copy)]
enum ReviewKind { Command, Folder, Create, Move, Edit, InteractiveLaunch, InteractiveInput, WindowAction }

#[derive(Clone, Copy)]
struct HeaderWords {
    heading: &'static str,
    badge: &'static str,
}

impl ReviewKind {
    fn header(self, language: Language) -> HeaderWords {
        let (heading, badges) = match language {
            Language::En => ("Operation review", ["Run a command", "Create a folder", "Create a file", "Move a file", "Change a file", "Launch a numeric REPL", "Send a numeric line", "Operate a window"]),
            Language::Ja => ("操作の承認", ["コマンド実行", "フォルダ作成", "ファイル作成", "ファイル移動", "ファイル変更", "数式 REPL の起動", "数式の入力", "画面操作"]),
        };
        HeaderWords { heading, badge: badges[self as usize] }
    }
}

#[derive(Clone, Copy)]
enum TextFace { Ui, Value, Overview }

pub(super) struct DisplayText {
    labels: Labels,
    header: HeaderWords,
    overview: Vec<String>,
    rows: Vec<(String, String, TextFace)>,
    after_id: Vec<String>,
    body: Option<String>,
    picture: Option<Arc<WindowPicture>>,
}

impl DisplayText {
    pub(super) fn new(command: &LaunchCommand, language: Language) -> Result<Self, DialogError> {
        let values = [command.executable(), command.cwd()].into_iter()
            .chain(command.argv().iter().map(String::as_str));
        check_values(values)?;

        let labels = Labels::for_language(language);
        let mut rows = vec![(labels.executable.into(), command.executable().to_owned(), TextFace::Value)];
        for (index, value) in command.argv().iter().enumerate() {
            let caption = if value.is_empty() {
                format!("{} {} ({})", labels.argument, index + 1, labels.empty)
            } else {
                format!("{} {} [{}]", labels.argument, index + 1, value.chars().count())
            };
            rows.push((caption, value.to_owned(), TextFace::Value));
        }
        rows.extend([
            (labels.cwd.into(), command.cwd().to_owned(), TextFace::Value),
            (labels.timeout.into(), command.timeout().to_string(), TextFace::Ui),
            (labels.output_limit.into(), command.output_limit().to_string(), TextFace::Ui),
        ]);
        Ok(Self { labels, header: ReviewKind::Command.header(language), overview: Vec::new(), rows,
            after_id: Vec::new(), body: None, picture: None })
    }

    fn window_action(p: &WindowActionProposal, language: Language) -> Result<Self, DialogError> {
        let (heading,caution,info,app,key,expiry) = match language {
            Language::Ja => ("画面操作の確認","画像の印の場所に、下の操作を1回だけ行います。Enter を押さなくても、アプリが自動で保存や送信をすることがあります。",
                "承認すると、対象のアプリを前に出してから操作します。対象が変わっていたら何もしません。却下・閉じる・時間切れでも何もしません。",
                "対象アプリ","操作","45 秒で期限切れになります。一時停止はできません。"),
            Language::En => ("Window operation review","Performs the operation below once, at the mark in the picture. The app may save or send by itself, even without Enter.",
                "After approval the app is brought to the front, then operated. If it has changed, nothing is done. Reject, close and expiry also do nothing.",
                "Application","Operation","Expires after 45 seconds. It cannot be paused."),
        };
        let words = match (language,p.kind) {
            (Language::Ja,WindowActionKind::Click) => "印の部品を1回押す",
            (Language::Ja,WindowActionKind::Focus) => "印の入力欄にフォーカスだけを移す。文字の入力や送信はしない",
            (Language::Ja,WindowActionKind::Down) => "印から下へ1回スクロールする",
            (Language::Ja,WindowActionKind::Up) => "印から上へ1回スクロールする",
            (Language::Ja,WindowActionKind::Text) => "印の欄の中身を全部、下の文字に置き換える",
            (Language::En,WindowActionKind::Click) => "Press the marked item once",
            (Language::En,WindowActionKind::Focus) => "Focus the marked text field only. No typing or submission.",
            (Language::En,WindowActionKind::Down) => "Scroll down once from the mark",
            (Language::En,WindowActionKind::Up) => "Scroll up once from the mark",
            (Language::En,WindowActionKind::Text) => "Replace everything in the marked field with the text below",
        };
        let mut rows = vec![(app.into(),p.app.clone(),TextFace::Value),(key.into(),words.into(),TextFace::Ui)];
        if let Some(text)=p.text.as_ref() {
            let len=text.chars().count();
            let edged=text.starts_with(' ') || text.ends_with(' ');
            let label=match language {
                Language::Ja => format!("入れる文字（{len} 文字）{}",if edged {" 前後に空白あり"}else{""}),
                Language::En => format!("Text to insert ({len} chars){}",if edged {" Leading or trailing spaces"}else{""}),
            };
            rows.push((label,text.clone(),TextFace::Value));
        }
        check_values(rows.iter().flat_map(|(l,v,_)|[l.as_str(),v.as_str()]))?;
        let words=FileWords::new(language);
        let mut labels=Labels::for_language(language);
        labels.pending_id="Review ID:";
        labels.deny=words.reject;
        labels.approve=words.approve;
        let overview=if p.comparison {
            match language {
                Language::Ja => [
                    "画像が変わったため再確認",
                    "左：前に承認した画像。右：今回確認する画像。対象箇所の周辺だけを表示します。",
                    "前の操作は実行されていません。今回は右の画像だけを承認します。再び変わったら入力しません。",
                ],
                Language::En => [
                    "Review again after the picture changed",
                    "Left: previously approved picture. Right: new picture. Only the area around the target is shown.",
                    "The earlier operation was not run. This approval applies only to the right-hand picture. If it changes again, no text is entered.",
                ],
            }
        } else { [heading,caution,info] };
        Ok(Self {labels,header:ReviewKind::WindowAction.header(language),
            overview:overview.map(str::to_owned).into(),rows,
            after_id:vec![expiry.into()],body:None,picture:Some(Arc::clone(&p.picture))})
    }

    pub(super) fn file(proposal: &FileProposal, language: Language) -> Result<Self, DialogError> {
        if let FileProposal::WindowAction(p) = proposal { return Self::window_action(p, language); }
        let words = FileWords::new(language);
        let (kind, heading, operation) = match proposal {
            FileProposal::Directory { .. } => (ReviewKind::Folder, words.head_directory, words.directory),
            FileProposal::Create { .. } => (ReviewKind::Create, words.head_create, words.create),
            FileProposal::Move { .. } => (ReviewKind::Move, words.head_move, words.move_file),
            FileProposal::Edit { .. } => (ReviewKind::Edit, words.head_edit, words.edit),
            FileProposal::InteractiveLaunch { .. } => (ReviewKind::InteractiveLaunch,
                "Numeric expressions only; each stdin line needs a new window decision.",
                "DEV_ONLY interactive Python numeric REPL launch"),
            FileProposal::InteractiveInput { .. } => (ReviewKind::InteractiveInput,
                "Review the exact line. It ends in one LF and will be sent once.", "DEV_ONLY stdin input"),
            FileProposal::WindowAction(_) => unreachable!(),
        };
        let mut rows: Vec<(String, String, TextFace)> = vec![(words.operation.into(), operation.into(), TextFace::Ui)];
        let mut after_id = vec![words.expires.into()];
        let mut body = None;
        match proposal {
            FileProposal::Directory { path } => rows.push((words.path.into(), path.clone(), TextFace::Value)),
            FileProposal::Create { path, content, sha256 } => {
                rows.extend([
                    (words.path.into(), path.clone(), TextFace::Value),
                    (words.size.into(), format!("{} {}", content.len(), words.bytes), TextFace::Ui),
                    (words.sha256.into(), sha256.clone(), TextFace::Value),
                ]);
                after_id.push(words.full_text.into());
                body = Some(file_body(content)?);
            }
            FileProposal::Move { source, destination } => rows.extend([
                (words.source.into(), source.clone(), TextFace::Value),
                (words.destination.into(), destination.clone(), TextFace::Value),
            ]),
            FileProposal::Edit { path, old_sha256, new_sha256, diff } => {
                rows.extend([
                    (words.path.into(), path.clone(), TextFace::Value),
                    (words.old_sha256.into(), old_sha256.clone(), TextFace::Value),
                    (words.sha256.into(), new_sha256.clone(), TextFace::Value),
                ]);
                after_id.push(words.full_diff.into());
                // Retain the distinction between LF, CRLF and bare CR in the
                // displayed diff even though the edit control needs CRLF.
                body = Some(file_body(&diff.replace('\\', "\\\\").replace('\r', "\\r\r"))?);
            }
            FileProposal::InteractiveLaunch { request_id, executable, argv, cwd, timeout } => {
                let labels = Labels::for_language(language);
                rows.push(("Request ID:".into(), request_id.clone(), TextFace::Value));
                rows.push((labels.executable.into(), executable.clone(), TextFace::Value));
                rows.extend(argv.iter().enumerate().map(|(index, value)| {
                    (format!("{} {}", labels.argument, index + 1), value.clone(), TextFace::Value)
                }));
                rows.push((labels.cwd.into(), cwd.clone(), TextFace::Value));
                rows.push((labels.timeout.into(), timeout.clone(), TextFace::Value));
            }
            FileProposal::InteractiveInput { session_id, input_id, line } => {
                rows.push(("Session ID:".into(), session_id.clone(), TextFace::Value));
                rows.push(("Input ID:".into(), input_id.clone(), TextFace::Value));
                after_id.push("Exact stdin line (including its final LF):".into());
                body = Some(file_body(line)?);
            }
            FileProposal::WindowAction(_) => unreachable!(),
        }
        check_values(rows.iter().flat_map(|(label, value, _)| [label.as_str(), value.as_str()])
            .chain(["Review ID:", "'0000000000000000'"])
            .chain(after_id.iter().map(String::as_str)))?;
        let mut labels = Labels::for_language(language);
        labels.pending_id = "Review ID:";
        labels.deny = words.reject;
        labels.approve = words.approve;
        let overview = [heading, words.caution, words.information].map(str::to_owned).into();
        Ok(Self { labels, header: kind.header(language), overview, rows, after_id, body, picture: None })
    }
}

fn file_body(value: &str) -> Result<String, DialogError> {
    if value.encode_utf16().take(FILE_BODY_MAX_UNITS + 1).count() > FILE_BODY_MAX_UNITS {
        return Err(display_failure("display:body_limit"));
    }
    let mut display = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' => {
                characters.next_if_eq(&'\n');
                display.push_str("\r\n");
            }
            '\n' => display.push_str("\r\n"),
            '\t' => display.push('\t'),
            other if non_displayable(other) => return Err(display_failure("display:body_text")),
            other => display.push(other),
        }
    }
    Ok(display)
}

fn check_values<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<(), DialogError> {
    let mut units = 0;
    for value in values {
        units += value.encode_utf16().count();
        if units > MAX_TEXT_UNITS || value.chars().any(non_displayable) {
            return Err(display_failure("display:text_check"));
        }
    }
    Ok(())
}

fn non_displayable(character: char) -> bool {
    character.is_control() || matches!(character,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0001}' | '\u{e0020}'..='\u{e007f}'
        | '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}' | '\u{034f}' | '\u{2800}'
        | '\u{180b}'..='\u{180d}' | '\u{fe00}'..='\u{fe0f}')
}

#[derive(Clone, Copy)]
struct Labels {
    title: fn(u64) -> String,
    executable: &'static str,
    argument: &'static str,
    empty: &'static str,
    cwd: &'static str,
    timeout: &'static str,
    output_limit: &'static str,
    pending_id: &'static str,
    deny: &'static str,
    approve: &'static str,
    pause: &'static str,
    resume: &'static str,
    remaining: fn(u64) -> String,
    paused: fn(u64, u64) -> String,
}

impl Labels {
    fn for_language(language: Language) -> Self {
        match language {
            Language::En => Self {
                title: |seconds| format!("Owner review: {seconds} s left"),
                executable: "Executable", argument: "Argument", empty: "empty",
                cwd: "Working directory", timeout: "Timeout (seconds)", output_limit: "Output limit (bytes)",
                pending_id: "Review ID", deny: "Deny", approve: "Approve",
                pause: "Pause", resume: "Resume",
                remaining: |seconds| format!("Remaining: {seconds} seconds"),
                paused: |seconds, pause| format!("Paused: {seconds} s remaining, {pause} s of pause left"),
            },
            Language::Ja => Self {
                title: |seconds| format!("Owner 承認待ち：残り {seconds} 秒"),
                executable: "実行ファイル", argument: "引数", empty: "空文字列",
                cwd: "作業ディレクトリ", timeout: "タイムアウト（秒）", output_limit: "出力上限（バイト）",
                pending_id: "確認 ID", deny: "拒否", approve: "承認",
                pause: "一時停止", resume: "再開",
                remaining: |seconds| format!("残り {seconds} 秒"),
                paused: |seconds, pause| format!("一時停止中：残り {seconds} 秒（一時停止はあと {pause} 秒）"),
            },
        }
    }
}

struct FileWords {
    head_directory: &'static str,
    head_create: &'static str,
    head_move: &'static str,
    head_edit: &'static str,
    caution: &'static str,
    information: &'static str,
    operation: &'static str,
    directory: &'static str,
    create: &'static str,
    move_file: &'static str,
    edit: &'static str,
    path: &'static str,
    source: &'static str,
    destination: &'static str,
    size: &'static str,
    bytes: &'static str,
    sha256: &'static str,
    old_sha256: &'static str,
    full_text: &'static str,
    full_diff: &'static str,
    expires: &'static str,
    reject: &'static str,
    approve: &'static str,
}

impl FileWords {
    fn new(language: Language) -> Self {
        match language {
            Language::En => Self {
                head_directory: "Confirm local folder creation", head_create: "Local file creation review",
                head_move: "Review a local file move", head_edit: "Local file modification review",
                caution: "Inspect the ENTIRE proposal. Reject declines. Closing the window or not answering in time ends the review without a decision; nothing is created, moved or changed.",
                information: "Close and unanswered expiry are not Owner rejection. This window shows one proposal. The local controller checks the target again before any write.",
                operation: "Operation:", directory: "Create a new folder", create: "Create a new file", move_file: "Move a file",
                edit: "Modify a file",
                path: "Target path:", source: "Source:", destination: "Destination:", size: "Proposed size:", bytes: "bytes",
                sha256: "Proposed SHA-256:", full_text: "=== Complete proposed content ===",
                old_sha256: "Current SHA-256:", full_diff: r"=== Complete diff (CR as \r, backslash as \\) ===",
                expires: "Expires after 45 seconds of review time. Pausing can add up to 3 minutes.",
                reject: "Reject", approve: "Approve ONCE",
            },
            Language::Ja => Self {
                head_directory: "ローカルフォルダ作成の確認", head_create: "ローカルファイル作成の確認",
                head_move: "ローカルファイル移動の確認", head_edit: "ローカルファイル変更の確認",
                caution: "提案の全体を確認してください。却下ボタンは提案を却下します。ウィンドウを閉じるか期限までに回答しない場合は、判断なしで確認を終了し、作成・移動・変更は行いません。",
                information: "閉じる操作と無回答での期限切れはOwnerの却下ではありません。この画面は1件の提案を表示します。書き込みの前に、ローカルの制御側が対象をもう一度確認します。",
                operation: "操作:", directory: "新しいフォルダの作成", create: "新しいファイルの作成", move_file: "ファイルの移動",
                edit: "ファイルの変更",
                path: "対象パス:", source: "移動元:", destination: "移動先:", size: "提案のサイズ:", bytes: "バイト",
                sha256: "変更後のSHA-256:", full_text: "=== 提案内容の全文 ===",
                old_sha256: "現在のSHA-256:", full_diff: r"=== 差分の全文（CR は \r、バックスラッシュは \\）===",
                expires: "確認時間は 45 秒です。一時停止で最大 3 分延長できます。",
                reject: "却下", approve: "今回だけ承認",
            },
        }
    }
}

struct WindowInput<'a> {
    review_id: &'a str,
    review_clock: &'a SharedReviewClock,
    display: &'a DisplayText,
}

impl<'a> From<&'a DialogInput<'_>> for WindowInput<'a> {
    fn from(input: &'a DialogInput<'_>) -> Self {
        Self { review_id: input.pending_id, review_clock: &input.review_clock, display: &input.display }
    }
}

pub(super) struct NativeOwnerDialog;

impl OwnerDialog for NativeOwnerDialog {
    fn show(
        &self, input: DialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<DialogDecision, DialogError> {
        show_review(WindowInput::from(&input), keep_open)
    }

    fn show_file(
        &self, input: FileDialogInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<DialogDecision, DialogError> {
        let review_id = format!("'{}'", input.review_id);
        show_review(WindowInput { review_id: &review_id, review_clock: &input.review_clock, display: &input.display }, keep_open)
    }
}

#[repr(u8)]
enum UiStep { Build, Reveal, RequestArt, Dispatch }

impl UiStep {
    fn label(step: u8) -> &'static str {
        match step {
            n if n == Self::Build as u8 => "build_window",
            n if n == Self::Reveal as u8 => "reveal_window",
            n if n == Self::RequestArt as u8 => "request_art",
            _ => "dispatch_messages",
        }
    }
}

fn unavailable_win32(step: &'static str) -> DialogError {
    // SAFETY: reads this thread's last-error value immediately after the failed API.
    let code = unsafe { GetLastError() };
    unavailable(step, code)
}

enum StageDiagnostic {
    BuildStart,
    Built { rect: RECT, work: RECT, monitors: i32 },
    Revealed { visible: bool, iconic: bool, foreground: bool, rect: RECT, monitor_hit: bool },
    ArtRequested,
    ArtDone { ok: bool },
    Loop,
}

impl fmt::Display for StageDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[DIAG] review stage=")?;
        match *self {
            Self::BuildStart => f.write_str("build_start"),
            Self::Built { rect, work, monitors } => {
                let (width, height) = rect_size(rect);
                write!(f, "built rect={},{},{width},{height} work={},{},{},{} monitors={monitors}",
                    rect.left, rect.top, work.left, work.top, work.right, work.bottom)
            }
            Self::Revealed { visible, iconic, foreground, rect, monitor_hit } => {
                let (width, height) = rect_size(rect);
                write!(f, "revealed visible={} iconic={} foreground={} rect={},{},{width},{height} monitor_hit={}",
                    u8::from(visible), u8::from(iconic), u8::from(foreground), rect.left, rect.top, u8::from(monitor_hit))
            }
            Self::ArtRequested => f.write_str("art_requested"),
            Self::ArtDone { ok } => write!(f, "art_done ok={}", u8::from(ok)),
            Self::Loop => f.write_str("loop"),
        }
    }
}

fn observed_window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: called on the owning thread with a live window and a writable stack rectangle.
    (unsafe { GetWindowRect(hwnd, &mut rect) } != 0).then_some(rect)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PresencePoll {
    pub(super) late: Duration,
    pub(super) check: Duration,
    pub(super) owner: Duration,
    pub(super) active: Duration,
    pub(super) age: Duration,
}

impl PresencePoll {
    fn measure(scheduled: Instant, began: Instant, ended: Instant, previous: Instant, checks: PresenceChecks) -> Self {
        Self {
            late: began.saturating_duration_since(scheduled),
            check: ended.saturating_duration_since(began),
            owner: checks.owner,
            active: checks.active,
            age: ended.saturating_duration_since(previous),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct PresenceSummary {
    polls: u64,
    maximum: PresencePoll,
    ui_gap_ms: u64,
}

impl PresenceSummary {
    fn record(&mut self, timing: PresencePoll) {
        self.polls = self.polls.saturating_add(1);
        self.maximum = PresencePoll {
            late: self.maximum.late.max(timing.late),
            check: self.maximum.check.max(timing.check),
            owner: self.maximum.owner.max(timing.owner),
            active: self.maximum.active.max(timing.active),
            age: self.maximum.age.max(timing.age),
        };
    }
}

impl fmt::Display for PresenceSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let timing = self.maximum;
        write!(f, "[DIAG] review presence polls={} late_max_ms={} check_max_ms={} owner_max_ms={} active_max_ms={} age_max_ms={} ui_gap_max_ms={}",
            self.polls, timing.late.as_millis(), timing.check.as_millis(), timing.owner.as_millis(),
            timing.active.as_millis(), timing.age.as_millis(), self.ui_gap_ms)
    }
}

thread_local! {
    static PRESENCE_SUMMARY: Cell<Option<PresenceSummary>> = const { Cell::new(None) };
}

pub(super) fn take_presence_summary() -> Option<PresenceSummary> {
    PRESENCE_SUMMARY.take()
}

#[derive(Default)]
struct UiLoopGaps {
    all_ms: AtomicU64,
    since_confirmed_ms: AtomicU64,
}

impl UiLoopGaps {
    fn observe(&self, previous: Option<Instant>, now: Instant) {
        let Some(previous) = previous else { return };
        let gap = now.saturating_duration_since(previous).as_millis().min(u64::MAX.into()) as u64;
        if gap != 0 {
            // A completed loop interval belongs to the segment in which this
            // atomic observes it. Reset and fetch_max have one order; a gap
            // crossing that reset is counted in the new segment.
            self.since_confirmed_ms.fetch_max(gap, Ordering::Relaxed);
            self.all_ms.fetch_max(gap, Ordering::Relaxed);
        }
    }

    fn confirmed(&self) {
        self.since_confirmed_ms.swap(0, Ordering::Relaxed);
    }
}

fn show_review(
    input: WindowInput<'_>, keep_open: &mut (dyn FnMut() -> bool + Send),
) -> Result<DialogDecision, DialogError> {
    let checked_at = Instant::now();
    if !keep_open() || Instant::now() >= checked_at + MAX_CHECK_AGE {
        return Err(invalidated("ui_initial_presence"));
    }
    let presence = Arc::new(ConfirmedPresence(Mutex::new(Some(checked_at + MAX_CHECK_AGE))));
    let poll = Duration::from_millis(POLL_MS.into());
    let last_step = AtomicU8::new(UiStep::Build as u8);
    let gaps = UiLoopGaps::default();
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel(1);
        let ui_presence = Arc::clone(&presence);
        let last_step = &last_step;
        let gaps = &gaps;
        let worker = thread::Builder::new().name("sora-owner-review".into())
            .spawn_scoped(scope, move || {
                let answer = run(input, ui_presence, last_step, gaps);
                let _ = send.send((answer, REVIEW_DIAGNOSTIC.take()));
            })
            .map_err(|error| unavailable_os("ui_thread_spawn", error))?;
        let mut next_poll = checked_at + poll;
        let mut previous = checked_at;
        // Only periodic checks count as polls; the initial one starts their clock.
        let mut summary = PresenceSummary::default();
        let mut stale = None;
        let answer = loop {
            match receive.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
                Ok((answer, diagnostic)) => {
                    REVIEW_DIAGNOSTIC.set(diagnostic);
                    break answer;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err(unavailable("ui_thread_disconnected", 0)),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let began = Instant::now();
                    let open = keep_open();
                    let ended = Instant::now();
                    let renewed = open && presence.renew(began, ended);
                    if renewed { gaps.confirmed(); } else { presence.revoke(); }
                    let timing = PresencePoll::measure(next_poll, began, ended, previous, PRESENCE_CHECKS.take());
                    summary.record(timing);
                    if !renewed {
                        if open { stale = Some(timing); }
                        break Err(invalidated("ui_presence_poll"));
                    }
                    previous = began;
                    next_poll = began + poll;
                }
            }
        };
        let joined = worker.join();
        summary.ui_gap_ms = gaps.all_ms.load(Ordering::Relaxed);
        PRESENCE_SUMMARY.set(Some(summary));
        joined.map_err(|_| unavailable_panic(UiStep::label(last_step.load(Ordering::Relaxed))))?;
        if let Some(timing) = stale {
            let ui_gap_ms = gaps.since_confirmed_ms.load(Ordering::Relaxed);
            REVIEW_DIAGNOSTIC.set(Some(ReviewDiagnostic::PresencePoll { timing, ui_gap_ms }));
        }
        answer
    })
}

/// WTS runs on the caller's thread. The UI can still close if a check stalls.
struct ConfirmedPresence(Mutex<Option<Instant>>);

impl ConfirmedPresence {
    fn valid_until(&self, now: Instant) -> Option<Instant> {
        self.0.lock().ok()?.filter(|&until| now < until)
    }

    fn renew(&self, checked_at: Instant, now: Instant) -> bool {
        let Ok(mut last) = self.0.lock() else { return false };
        let next = checked_at + MAX_CHECK_AGE;
        if last.is_some_and(|until| now < until) && now < next {
            *last = Some(next);
            true
        } else {
            *last = None;
            false
        }
    }

    fn revoke(&self) {
        if let Ok(mut last) = self.0.lock() {
            *last = None;
        }
    }
}

fn run(
    input: WindowInput<'_>, presence: Arc<ConfirmedPresence>, last_step: &AtomicU8, gaps: &UiLoopGaps,
) -> Result<DialogDecision, DialogError> {
    let mut window = Window::build(&input, Arc::clone(&presence))?;
    let now = Instant::now();
    if window.state.outcome(now).is_some() {
        return Err(invalidated("ui_before_reveal"));
    }
    last_step.store(UiStep::Reveal as u8, Ordering::Relaxed);
    window.reveal()?;
    last_step.store(UiStep::RequestArt as u8, Ordering::Relaxed);
    window.request_art(ASSETS);

    last_step.store(UiStep::Dispatch as u8, Ordering::Relaxed);
    write_diagnostic(StageDiagnostic::Loop);
    let mut previous = None;
    loop {
        let now = Instant::now();
        let outcome = window.state.outcome(now);
        gaps.observe(previous.replace(now), now);
        if let Some(outcome) = outcome {
            return outcome;
        }
        window.collect_art();
        // Check the authorization freshness and timer between individual messages.
        if !window.dispatch_one()? {
            let valid_until = presence.valid_until(now).ok_or_else(|| invalidated("ui_presence"))?;
            let remaining = input.review_clock.lock().map_err(|_| invalidated("ui_review_clock"))?.remaining(now);
            let wake = valid_until.min(now + remaining.min(Duration::from_millis(POLL_MS.into())));
            let wait = wake.saturating_duration_since(Instant::now()).as_millis() as u32;
            // SAFETY: zero handle count, null handle array, and bounded queue wait on the UI thread.
            if unsafe { MsgWaitForMultipleObjectsEx(0, null(), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE) } == WAIT_FAILED {
                return Err(unavailable_win32("wait_message"));
            }
        }
    }
}

fn remaining_seconds(remaining: Duration) -> u64 {
    remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
}

struct GdiPlus(usize);

impl GdiPlus {
    fn start() -> Option<Self> {
        let mut token = 0;
        let input = GdiplusStartupInput { GdiplusVersion: 1, SuppressExternalCodecs: 1, ..Default::default() };
        // SAFETY: both arguments point to initialized storage. The default background thread needs no output.
        (unsafe { GdiplusStartup(&mut token, &input, null_mut()) } == GDIP_OK).then(|| Self(token))
    }
}

impl Drop for GdiPlus {
    fn drop(&mut self) {
        // SAFETY: the successful session token outlives every image and graphics object created for it.
        unsafe { GdiplusShutdown(self.0) };
    }
}

struct GpObject<T> {
    pointer: NonNull<T>,
    delete: unsafe extern "system" fn(*mut T) -> Status,
}

impl<T> GpObject<T> {
    fn create(delete: unsafe extern "system" fn(*mut T) -> Status,
        make: impl FnOnce(*mut *mut T) -> Status) -> Option<Self>
    {
        let mut ptr = null_mut();
        if make(&mut ptr) != GDIP_OK { return None; }
        Some(Self { pointer: NonNull::new(ptr)?, delete })
    }

    fn get(&self) -> *mut T { self.pointer.as_ptr() }
}

impl<T> Drop for GpObject<T> {
    fn drop(&mut self) {
        // SAFETY: construction pairs each owned non-null object with its matching GDI+ destructor.
        unsafe { (self.delete)(self.get()); }
    }
}

fn inset(rect: RECT, margin: i32) -> RECT {
    RECT { left: rect.left + margin, top: rect.top + margin,
        right: rect.right - margin, bottom: rect.bottom - margin }
}

fn rect_size(rect: RECT) -> (i32, i32) { (rect.right - rect.left, rect.bottom - rect.top) }

fn chamfer(rect: RECT, cut: i32) -> [PointF; 8] {
    let (w, h) = rect_size(rect);
    let cut = cut.min(w / 2).min(h / 2).max(0);
    let RECT { left, top, right, bottom } = rect;
    [(left + cut, top), (right - cut, top), (right, top + cut), (right, bottom - cut),
        (right - cut, bottom), (left + cut, bottom), (left, bottom - cut), (left, top + cut)]
        .map(|(x, y)| PointF { X: x as f32, Y: y as f32 })
}

fn intersects(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

struct Canvas(GpObject<GpGraphics>);

impl Canvas {
    // The caller provides either the window or decoder session and lends the DC through Drop.
    fn new(dc: HDC, clip: RECT) -> Option<Self> {
        let (w, h) = rect_size(clip);
        if w <= 0 || h <= 0 { return None; }
        // SAFETY: the active drawing DC is valid and create supplies a writable out pointer.
        let graphics = GpObject::create(GdipDeleteGraphics, |out| unsafe { GdipCreateFromHDC(dc, out) })?;
        // SAFETY: both calls use the live, exclusively held graphics object.
        let ready = unsafe {
            GdipSetClipRectI(graphics.get(), clip.left, clip.top, w, h, CombineModeIntersect) == GDIP_OK
                && GdipSetSmoothingMode(graphics.get(), SmoothingModeAntiAlias) == GDIP_OK
        };
        ready.then_some(Self(graphics))
    }

    fn clip_chamfer(&self, rect: RECT, cut: i32) -> bool {
        let points = chamfer(rect, cut);
        let Some(path) = path() else { return false };
        // SAFETY: the points and exclusively owned drawing objects live through both calls.
        unsafe {
            GdipAddPathPolygon(path.get(), points.as_ptr(), points.len() as i32) == GDIP_OK
                && GdipSetClipPath(self.0.get(), path.get(), CombineModeIntersect) == GDIP_OK
        }
    }

    fn rectangle(&self, rect: RECT, brush: *mut GpBrush) -> bool {
        let (w, h) = rect_size(rect);
        // SAFETY: the paint scope retains the brush and graphics while this call uses them.
        unsafe { GdipFillRectangle(self.0.get(), brush, rect.left as f32, rect.top as f32, w as f32, h as f32) == GDIP_OK }
    }

    fn fill_chamfer(&self, rect: RECT, cut: i32, brush: *mut GpBrush) -> bool {
        let points = chamfer(rect, cut);
        // SAFETY: the brush, graphics and polygon points live through this call.
        unsafe { GdipFillPolygon2(self.0.get(), brush, points.as_ptr(), points.len() as i32) == GDIP_OK }
    }

    fn outline(&self, rect: RECT, cut: i32, hex: u32, width: f32) -> bool {
        let Some(pen) = pen(hex, width) else { return false };
        let points = chamfer(rect, cut);
        // SAFETY: both drawing objects and the polygon points remain live during the call.
        unsafe { GdipDrawPolygon(self.0.get(), pen.get(), points.as_ptr(), points.len() as i32) == GDIP_OK }
    }

    fn line(&self, pen: &GpObject<GpPen>, a: PointF, b: PointF) {
        // SAFETY: the graphics context and pen are live and exclusive to this paint.
        unsafe { GdipDrawLine(self.0.get(), pen.get(), a.X, a.Y, b.X, b.Y); }
    }

    fn ring(&self, center: PointF, radius: f32, hex: u32, width: f32, start: Option<f32>) {
        let Some(pen) = pen(hex, width) else { return };
        let (x, y, diameter) = circle(center, radius);
        // SAFETY: both drawing objects remain live; GDI+ angles run clockwise on the device.
        unsafe {
            if let Some(start) = start {
                GdipDrawArc(self.0.get(), pen.get(), x, y, diameter, diameter, -start, -46.0);
            } else {
                GdipDrawEllipse(self.0.get(), pen.get(), x, y, diameter, diameter);
            }
        }
    }

    fn glow<const N: usize>(&self, center: PointF, radius: f32, colors: [u32; N], positions: [f32; N]) {
        let (x, y, diameter) = circle(center, radius);
        let Some(path) = path() else { return };
        // SAFETY: the path is live and the finite nonzero diameter bounds the closed ellipse.
        if unsafe { GdipAddPathEllipse(path.get(), x, y, diameter, diameter) } != GDIP_OK { return; }
        // SAFETY: the ellipse path remains live until after its gradient brush is disposed.
        let Some(brush) = GpObject::create(delete_brush, |out| unsafe { GdipCreatePathGradientFromPath(path.get(), out) }) else { return };
        // SAFETY: the initialized preset arrays have N entries, and both drawing objects are live.
        unsafe {
            if GdipSetPathGradientPresetBlend(brush.get(), colors.as_ptr(), positions.as_ptr(), N as i32) == GDIP_OK {
                GdipFillEllipse(self.0.get(), brush.get().cast(), x, y, diameter, diameter);
            }
        }
    }
}

fn path() -> Option<GpObject<GpPath>> {
    // SAFETY: create lends an initialized writable path out pointer.
    GpObject::create(GdipDeletePath, |out| unsafe { GdipCreatePath(FillModeAlternate, out) })
}

fn pen(hex: u32, width: f32) -> Option<GpObject<GpPen>> {
    // SAFETY: create lends an initialized writable pen out pointer.
    GpObject::create(GdipDeletePen, |out| unsafe { GdipCreatePen1(solid(hex), width, UnitPixel, out) })
}

unsafe extern "system" fn delete_brush<T>(ptr: *mut T) -> Status {
    // SAFETY: used only for a successfully created subtype of a GDI+ brush.
    unsafe { GdipDeleteBrush(ptr.cast()) }
}

fn solid_brush(hex: u32) -> Option<GpObject<GpBrush>> {
    // SAFETY: create lends a writable out pointer for an owned solid brush.
    GpObject::create(GdipDeleteBrush, |out| unsafe { GdipCreateSolidFill(solid(hex), out.cast()) })
}

fn gradient<const N: usize>(a: PointF, b: PointF, colors: [u32; N], positions: [f32; N]) -> Option<GpObject<GpBrush>> {
    // SAFETY: a and b are initialized endpoints and create lends a writable out pointer.
    let brush = GpObject::create(GdipDeleteBrush, |out| unsafe {
        GdipCreateLineBrush(&a, &b, colors[0], colors[N - 1], WrapModeTileFlipXY, out.cast())
    })?;
    // SAFETY: brush is a live linear gradient and both preset arrays contain N initialized entries.
    let ready = N == 2 || unsafe { GdipSetLinePresetBlend(brush.get().cast(), colors.as_ptr(), positions.as_ptr(), N as i32) } == GDIP_OK;
    ready.then_some(brush)
}

fn vertical(rect: RECT, top: u32, bottom: u32) -> Option<GpObject<GpBrush>> {
    let a = PointF { X: rect.left as f32, Y: rect.top as f32 };
    let b = PointF { Y: rect.bottom as f32, ..a };
    gradient(a, b, [solid(top), solid(bottom)], [0.0, 1.0])
}

fn circle(center: PointF, radius: f32) -> (f32, f32, f32) {
    (center.X - radius, center.Y - radius, radius * 2.0)
}

struct MemoryStream(NonNull<c_void>);

impl Drop for MemoryStream {
    fn drop(&mut self) {
        // SAFETY: SHCreateMemStream returns one IStream reference. Its vtable begins with IUnknown.
        unsafe {
            let stream = self.0.as_ptr();
            let vtable = *stream.cast::<*const IUnknown_Vtbl>();
            ((*vtable).Release)(stream);
        }
    }
}

struct Picture {
    image: NonNull<GpImage>,
    _stream: MemoryStream,
    width: i32,
    height: i32,
}

impl Picture {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let len = u32::try_from(bytes.len()).ok()?;
        // SAFETY: the byte slice is initialized over its declared length. SHCreateMemStream copies it.
        let stream = MemoryStream(NonNull::new(unsafe { SHCreateMemStream(bytes.as_ptr(), len) })?);
        let mut bitmap = null_mut();
        // SAFETY: the live IStream and the writable out pointer are valid. The stream is retained with the image.
        if unsafe { GdipCreateBitmapFromStream(stream.0.as_ptr(), &mut bitmap) } != GDIP_OK {
            return None;
        }
        let image = NonNull::new(bitmap.cast())?;
        let mut picture = Self { image, _stream: stream, width: 0, height: 0 };
        let (mut width, mut height) = (0, 0);
        // Force lazy image validation here, on the decoder, before any painting can use the bitmap.
        // SAFETY: image is a live GDI+ bitmap, and both dimension out parameters are writable.
        let dimensions_ok = unsafe {
            GdipImageForceValidation(image.as_ptr()) == GDIP_OK
                && GdipGetImageWidth(image.as_ptr(), &mut width) == GDIP_OK
                && GdipGetImageHeight(image.as_ptr(), &mut height) == GDIP_OK
        };
        if !dimensions_ok || width == 0 || height == 0 {
            return None;
        }
        picture.width = i32::try_from(width).ok()?;
        picture.height = i32::try_from(height).ok()?;
        Some(picture)
    }

    fn draw(&self, dc: HDC, inner: RECT, area: RECT, dirty: RECT) {
        let (width, height) = rect_size(area);
        if width <= 0 || height <= 0 { return; }
        let image_height = (f64::from(self.height) * f64::from(width) / f64::from(self.width)).round() as i32;
        let Some(canvas) = Canvas::new(dc, dirty) else { return };
        if !canvas.clip_chamfer(inner, INNER_BAND_CUT) { return; }
        let graphics = canvas.0.get();
        // SAFETY: the scoped paint owns its graphics; decoder handoff retains the image and stream.
        unsafe {
            if GdipSetClipRectI(graphics, area.left, area.top, width, height, CombineModeIntersect) == GDIP_OK
                && GdipSetInterpolationMode(graphics, InterpolationModeHighQualityBicubic) == GDIP_OK
            {
                GdipDrawImageRectI(graphics, self.image.as_ptr(), area.left, area.bottom - image_height, width, image_height);
            }
        }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: uniquely owned image, with its stream still live until field destruction.
        unsafe { GdipDisposeImage(self.image.as_ptr()) };
    }
}

struct Pictures {
    // Fields are dropped in declaration order, so images (and their streams) precede shutdown.
    images: [Option<Picture>; 3],
    _session: GdiPlus,
}

// SAFETY: the channel moves sole ownership of these images and their streams to the UI thread.
// No graphics context travels with them and no drawing can overlap decoding. SHCreateMemStream
// is thread-safe on supported Windows versions, and GDI+ allows shutdown on another thread once
// every image is disposed. Drop also works on the decoder thread if the receiver has closed.
unsafe impl Send for Pictures {}

impl Pictures {
    fn load(assets: [&[u8]; 3]) -> Option<Self> {
        let session = GdiPlus::start()?;
        let pictures = Self { images: assets.map(Picture::decode), _session: session };
        pictures.images.iter().any(Option::is_some).then_some(pictures)
    }
}

struct Brush(NonNull<c_void>);

impl Brush {
    fn new(color: COLORREF) -> Option<Self> {
        // SAFETY: CreateSolidBrush takes a value of type COLORREF and returns an owned brush on success.
        NonNull::new(unsafe { CreateSolidBrush(color) }).map(Self)
    }

    fn handle(&self) -> HBRUSH { self.0.as_ptr() }
}

impl Drop for Brush {
    fn drop(&mut self) {
        // SAFETY: this brush is owned here and the window and controls have finished using it.
        unsafe { DeleteObject(self.handle()) };
    }
}

struct Palette {
    card: Option<Brush>,
    flat_card: Option<Brush>,
    caution: Option<Brush>,
    information: Option<Brush>,
    body: Option<Brush>,
}

impl Palette {
    fn new() -> Self {
        Self { card: Brush::new(CARD), flat_card: Brush::new(FLAT_CARD), caution: Brush::new(CAUTION),
            information: Brush::new(INFORMATION), body: Brush::new(BODY_BACKGROUND) }
    }
}

struct Font(NonNull<c_void>);

impl Font {
    fn matching(window: HWND, mut spec: LOGFONTW, name: &str, localized: &str) -> Option<Self> {
        spec.lfFaceName.fill(0);
        for (slot, unit) in spec.lfFaceName.iter_mut().zip(name.encode_utf16()) {
            *slot = unit;
        }
        // SAFETY: the LOGFONTW is initialized and the fixed-size face name is zero terminated.
        let font = Self(NonNull::new(unsafe { CreateFontIndirectW(&spec) })?);
        let measure = Measure::optional(window, font.0.as_ptr())?;
        let mut face = [0u16; 32];
        // SAFETY: the font is selected in the borrowed DC and this buffer has the given capacity.
        if unsafe { GetTextFaceW(measure.dc, face.len() as i32, face.as_mut_ptr()) } <= 0 {
            return None;
        }
        let end = face.iter().position(|&unit| unit == 0)?;
        let mapped = String::from_utf16(&face[..end]).ok()?;
        drop(measure);
        // CreateFontIndirectW can succeed by substituting another family.
        (mapped.eq_ignore_ascii_case(name) || mapped == localized).then_some(font)
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: only owned custom fonts use this type, after their controls and DC selections are gone.
        unsafe { DeleteObject(self.0.as_ptr()) };
    }
}

struct Fonts {
    stock: HGDIOBJ,
    ui: Option<Font>,
    value: Option<Font>,
    overview: Option<Font>,
    heading: Option<Font>,
    strip: Option<Font>,
    brand: [Option<Font>; 3],
}

impl Fonts {
    fn new(window: HWND, stock: HGDIOBJ) -> Self {
        let mut stock_spec = LOGFONTW::default();
        // SAFETY: stock is the borrowed DEFAULT_GUI_FONT and stock_spec is writable for its declared size.
        let size = unsafe { GetObjectW(stock, size_of::<LOGFONTW>() as i32, std::ptr::from_mut(&mut stock_spec).cast()) };
        let height = if size == size_of::<LOGFONTW>() as i32 { stock_spec.lfHeight } else { -12 };
        let spec = LOGFONTW { lfHeight: height, lfWeight: stock_spec.lfWeight,
            lfCharSet: DEFAULT_CHARSET, ..Default::default() };
        let value = Font::matching(window, spec, "Consolas", "Consolas")
            .or_else(|| Font::matching(window, spec, "BIZ UDGothic", "BIZ UDゴシック"));
        let ui = Font::matching(window, spec, "Yu Gothic UI", "游ゴシック UI");
        let bold = LOGFONTW { lfWeight: 700, lfQuality: ANTIALIASED_QUALITY, ..spec };
        let overview = Font::matching(window, bold, "Yu Gothic UI", "游ゴシック UI");
        let seg = |pixels: i32| Font::matching(window, LOGFONTW { lfHeight: -pixels, ..bold }, "Segoe UI", "Segoe UI");
        let heading = Font::matching(window, LOGFONTW { lfHeight: -18, ..bold }, "Yu Gothic UI", "游ゴシック UI");
        Self { stock, ui, value, overview, heading, strip: seg(11), brand: [seg(34), seg(15), seg(10)] }
    }

    fn get(&self, role: TextFace) -> HGDIOBJ {
        let font = match role {
            TextFace::Ui => &self.ui,
            TextFace::Value => &self.value,
            TextFace::Overview => &self.overview,
        };
        self.handle(font)
    }

    fn handle(&self, font: &Option<Font>) -> HGDIOBJ { font.as_ref().map_or(self.stock, |font| font.0.as_ptr()) }
}

struct SavedDc(HDC, i32);

impl SavedDc {
    fn new(dc: HDC) -> Option<Self> {
        // SAFETY: callers lend their current GDI drawing DC for this scope.
        let saved = unsafe { SaveDC(dc) };
        (saved != 0).then(|| Self(dc, saved))
    }

    fn text(&self, font: HGDIOBJ, color: COLORREF, text: &[u16], mut rect: RECT, format: u32) -> bool {
        // SAFETY: the saved DC, assigned font and text buffer are live. DrawTextW does not modify text with these flags.
        unsafe {
            SelectObject(self.0, font);
            SetTextColor(self.0, color);
            SetBkMode(self.0, TRANSPARENT as i32);
            DrawTextW(self.0, text.as_ptr(), text.len() as i32, &mut rect, format | DT_NOPREFIX) > 0
        }
    }

    fn label(&self, font: HGDIOBJ, color: COLORREF, text: &str, rect: RECT, format: u32) {
        let text = wide(text);
        self.text(font, color, &text[..text.len() - 1], rect, format);
    }
}

impl Drop for SavedDc {
    fn drop(&mut self) {
        // SAFETY: restore the state saved on this same borrowed DC before it goes back to Win32.
        unsafe { RestoreDC(self.0, self.1) };
    }
}

#[derive(Clone, Copy)]
struct HeaderLayout {
    strip: Option<RECT>,
    heading: RECT,
    badge: RECT,
}

#[derive(Clone, Copy)]
struct DecorationLayout {
    card: RECT,
    card_cut: i32,
    band: Option<RECT>,
    header: HeaderLayout,
    body: Option<RECT>,
    notices: [Option<RECT>; 2],
}

fn band_rect(client: RECT) -> RECT {
    RECT { right: client.left + FRAME_PAD + BAND_WIDTH, ..inset(client, FRAME_PAD) }
}

fn card_rect(client: RECT, band: bool, margin: i32) -> RECT {
    let left = if band { client.left + FRAME_PAD + BAND_WIDTH + BAND_GAP } else { client.left + margin };
    RECT { left, ..inset(client, margin) }
}

fn ring_center(band: RECT) -> PointF {
    let (w, h) = rect_size(band);
    PointF { X: band.left as f32 + w as f32 * 0.5, Y: band.top as f32 + h as f32 * 0.47 }
}

const RINGS: [(f32, u32, f32); 4] = [
    (RING_RADIUS + 10.0, 0x164367, 6.0),
    (RING_RADIUS + 5.0, 0x2685B5, 1.0),
    (RING_RADIUS, 0x56D9FF, 2.0),
    (RING_RADIUS - 9.0, 0x21618E, 1.0),
];

fn flat_brush(dc: HDC, color: COLORREF) -> HBRUSH {
    // SAFETY: the DC is borrowed for painting and DC_BRUSH is a borrowed stock object.
    unsafe {
        let brush = GetStockObject(windows_sys::Win32::Graphics::Gdi::DC_BRUSH).cast();
        windows_sys::Win32::Graphics::Gdi::SetDCBrushColor(dc, color);
        brush
    }
}

fn flat_fill(dc: HDC, rect: RECT, color: COLORREF) -> bool {
    // SAFETY: FillRect borrows the live DC, initialized rectangle and stock brush.
    unsafe { FillRect(dc, &rect, flat_brush(dc, color)) != 0 }
}

fn flat_frame(dc: HDC, rect: RECT, color: COLORREF) {
    // SAFETY: FrameRect borrows the live DC, initialized rectangle and stock brush.
    unsafe { FrameRect(dc, &rect, flat_brush(dc, color)); }
}

fn body_focus_bands(body: RECT) -> [RECT; 4] {
    let outer = inset(body, -BODY_FOCUS_WIDTH);
    [
        RECT { bottom: body.top, ..outer },
        RECT { top: body.bottom, ..outer },
        RECT { left: outer.left, right: body.left, ..body },
        RECT { left: body.right, right: outer.right, ..body },
    ]
}

struct Theme {
    palette: Palette,
    fonts: Fonts,
    words: HeaderWords,
    layout: Cell<Option<DecorationLayout>>,
    secondary: RefCell<Vec<HWND>>,
    notices: Cell<[HWND; 2]>,
    body: Cell<HWND>,
    body_focus: Cell<bool>,
    pictures: OnceCell<Pictures>,
    face: Cell<Face>,
    ui_session: Option<GdiPlus>,
}

impl Theme {
    fn band_width(&self) -> i32 {
        self.layout.get().and_then(|layout| layout.band).map_or(0, |band| rect_size(band).0)
    }

    fn set_face(&self, hwnd: HWND, current: Face) {
        if self.face.replace(current) != current && self.pictures.get().is_some() {
            self.invalidate_band(hwnd);
        }
    }

    fn invalidate_band(&self, hwnd: HWND) {
        if let Some(band) = self.layout.get().and_then(|layout| layout.band) {
            // SAFETY: the UI thread owns the live parent HWND and the update copies the band rectangle.
            unsafe { InvalidateRect(hwnd, &band, 0); }
        }
    }

    fn invalidate_body_focus(&self, hwnd: HWND) {
        if let Some(body) = self.layout.get().and_then(|layout| layout.body) {
            // The parent has no WS_CLIPCHILDREN. Keep the edit's interior out
            // of its update region; otherwise the parent could paint over it.
            for band in body_focus_bands(body) {
                // SAFETY: the owning UI thread has the live parent HWND and Win32 copies each rectangle.
                unsafe { InvalidateRect(hwnd, &band, 0); }
            }
        }
    }

    fn static_colors(&self, dc: HDC, child: HWND, countdown: HWND) -> HBRUSH {
        let [caution, information] = self.notices.get();
        let (background, text, brush) = if child == self.body.get() {
            (BODY_BACKGROUND, BODY_TEXT, &self.palette.body)
        } else if child == caution {
            (CAUTION, PRIMARY, &self.palette.caution)
        } else if child == information {
            (INFORMATION, PRIMARY, &self.palette.information)
        } else {
            let (background, brush) = if self.ui_session.is_some() { (CARD, &self.palette.card) }
                else { (FLAT_CARD, &self.palette.flat_card) };
            let text = if child == countdown && self.face.get() == Face::Hurry { ACCENT }
                else if self.secondary.borrow().contains(&child) { SECONDARY }
                else { PRIMARY };
            (background, text, brush)
        };
        // SAFETY: the child procedure uses the supplied colors and borrowed brush in this message.
        unsafe { SetBkColor(dc, background); SetTextColor(dc, text); }
        brush.as_ref().map_or_else(|| flat_brush(dc, background), Brush::handle)
    }

    fn paint(&self, hwnd: HWND, state: &State) {
        let mut paint = PAINTSTRUCT::default();
        let mut client = RECT::default();
        // SAFETY: this is our WM_PAINT and both stack descriptors are initialized and writable.
        let dc = unsafe { BeginPaint(hwnd, &mut paint) };
        if !dc.is_null() {
            // SAFETY: Win32 writes only the borrowed RECT for this live HWND.
            if unsafe { GetClientRect(hwnd, &mut client) } != 0 {
                self.paint_scene(dc, client, paint.rcPaint, self.ui_session.as_ref());
                state.paint_picture(dc, client, paint.rcPaint);
            } else if state.picture.borrow().is_some() { state.picture_failed(); }
            // SAFETY: this matches BeginPaint on the same window after drawing is finished.
            unsafe { EndPaint(hwnd, &paint); }
        } else if state.picture.borrow().is_some() { state.picture_failed(); }
    }

    fn paint_scene(&self, dc: HDC, client: RECT, dirty: RECT, session: Option<&GdiPlus>) {
        let Some(layout) = self.layout.get() else { return };
        let Some(saved) = SavedDc::new(dc) else { return };
        // SAFETY: clip only this saved drawing DC for the extent of the paint.
        unsafe { IntersectClipRect(dc, dirty.left, dirty.top, dirty.right, dirty.bottom); }
        if !session.is_some_and(|_| Self::neon_frame(dc, client, dirty, layout)) {
            flat_fill(dc, client, BACKGROUND);
            flat_fill(dc, layout.card, if session.is_some() { CARD } else { FLAT_CARD });
            flat_frame(dc, layout.card, CARD_BORDER);
        }

        if intersects(dirty, layout.card) {
            self.paint_header(&saved, layout.header);
            if let Some(body) = layout.body {
                if self.body_focus.get() {
                    for (offset, shade) in [(-1, ACCENT), (-2, ACCENT),
                        (-3, BODY_GLOW_MIDDLE), (-BODY_FOCUS_WIDTH, BODY_GLOW_OUTER)]
                    {
                        flat_frame(dc, inset(body, offset), shade);
                    }
                } else {
                    flat_frame(dc, inset(body, -1), BODY_FRAME);
                }
            }
            for (notice, background, bar) in [
                (layout.notices[0], CAUTION, ACCENT),
                (layout.notices[1], INFORMATION, color(0x1E88FF)),
            ] {
                if let Some(notice) = notice {
                    flat_fill(dc, notice, background);
                    flat_fill(dc, RECT { right: notice.left + 3, ..notice }, bar);
                }
            }
        }
        if let Some(band) = layout.band.filter(|&band| intersects(dirty, band)) {
            if !session.is_some_and(|_| Self::neon_band(dc, dirty, band)) {
                flat_fill(dc, band, BAND);
                flat_frame(dc, band, CYAN);
            }
            let inner = inset(band, BAND_INSET);
            let art = RECT { top: band.top + BRAND_HEIGHT, bottom: band.bottom - ART_BOTTOM_PAD, ..inner };
            if let Some(picture) = self.pictures.get().and_then(|pictures| pictures.images[self.face.get() as usize].as_ref()) {
                picture.draw(dc, inner, art, dirty);
            }
            self.paint_brand(&saved, band);
        }
    }

    fn neon_frame(dc: HDC, client: RECT, dirty: RECT, layout: DecorationLayout) -> bool {
        let Some(canvas) = Canvas::new(dc, dirty) else { return false };
        let Some(background) = vertical(client, 0x0B1D3A, 0x050D1C) else { return false };
        if !canvas.rectangle(client, background.get()) { return false; }
        for (margin, hex, width) in [(2, 0x123D60, 5.0), (6, 0x56D9FF, 1.0), (11, 0x194F72, 1.0)] {
            canvas.outline(inset(client, margin), 18, hex, width);
        }
        let DecorationLayout { card, card_cut, header, .. } = layout;
        if !intersects(card, dirty) { return true; }
        let Some(card_fill) = solid_brush(0x102640) else { return false };
        if !canvas.fill_chamfer(card, card_cut, card_fill.get()) { return false; }
        canvas.outline(inset(card, 1), card_cut, 0x123D60, 4.0);
        canvas.outline(inset(card, 3), card_cut, 0x56D9FF, 1.0);
        if let Some(strip) = header.strip {
            if let Some(fill) = solid_brush(0x102F4B) { canvas.rectangle(strip, fill.get()); }
            let underline = RECT { top: header.heading.bottom, bottom: header.heading.bottom + 2, ..header.heading };
            let left = PointF { X: underline.left as f32, Y: underline.top as f32 };
            let right = PointF { X: underline.right as f32, ..left };
            if let Some(fill) = gradient(left, right, [solid(0x56D9FF), solid(0x1E88FF), argb(0, 0x1E88FF)], [0.0, 0.6, 1.0]) {
                canvas.rectangle(underline, fill.get());
            }
        }
        true
    }

    fn neon_band(dc: HDC, dirty: RECT, band: RECT) -> bool {
        let Some(canvas) = Canvas::new(dc, dirty) else { return false };
        let Some(background) = vertical(band, 0x12355B, 0x071A33) else { return false };
        if !canvas.fill_chamfer(band, BAND_CUT, background.get()) || !canvas.clip_chamfer(band, BAND_CUT) {
            return false;
        }
        if let Some(grid) = pen(0x143756, 1.0) {
            for x in ((band.left + 12)..band.right).step_by(28) {
                canvas.line(&grid, PointF { X: x as f32, Y: band.top as f32 },
                    PointF { X: x as f32, Y: band.bottom as f32 });
            }
            for y in ((band.top + 14)..band.bottom).step_by(28) {
                canvas.line(&grid, PointF { X: band.left as f32, Y: y as f32 },
                    PointF { X: band.right as f32, Y: y as f32 });
            }
        }
        let brand = RECT { left: band.left + 58, right: band.right - 58,
            top: band.top + 7, bottom: band.top + BRAND_HEIGHT };
        canvas.rectangle(brand, background.get());
        canvas.outline(inset(band, BAND_INSET), INNER_BAND_CUT, 0x2F96C5, 1.0);
        let effect_area = RECT { top: brand.bottom, ..band };
        let (w, h) = rect_size(effect_area);
        if h <= 0 { return true; }
        // SAFETY: restrict the existing live graphics scope to below the brand lettering.
        if unsafe { GdipSetClipRectI(canvas.0.get(), effect_area.left, effect_area.top, w, h, CombineModeIntersect) } != GDIP_OK {
            return true;
        }
        let center = ring_center(band);
        canvas.glow(center, 150.0, [argb(0, 0x1E88FF), argb(31, 0x1E88FF), argb(140, 0x1E88FF)], [0.0, 0.45, 1.0]);
        let orange = PointF { X: center.X + 40.0, Y: center.Y + 150.0 };
        canvas.glow(orange, 120.0, [argb(0, 0xFF8A1F), argb(89, 0xFF8A1F)], [0.0, 1.0]);
        for (radius, hex, width) in RINGS {
            canvas.ring(center, radius, hex, width, None);
        }
        for (start, hex) in [(15.0, 0xFF8A1F), (110.0, 0xA1EFFF), (205.0, 0xFF8A1F), (300.0, 0xA1EFFF)] {
            canvas.ring(center, RING_RADIUS + 5.0, hex, 3.0, Some(start));
        }
        Self::streak(&canvas, center, -30.0, 3.0, 0xFF8A1F, 230);
        Self::streak(&canvas, center, 20.0, 2.0, 0x56D9FF, 204);
        true
    }

    fn streak(canvas: &Canvas, center: PointF, y: f32, width: f32, hex: u32, alpha: u8) {
        // Tk's negative angle points downwards at the right end in device coordinates.
        let (sin, cos) = 24.0_f32.to_radians().sin_cos();
        let point = |x: f32, y: f32| PointF { X: center.X + x * cos - y * sin, Y: center.Y + x * sin + y * cos };
        let half = (BAND_WIDTH + 80) as f32 / 2.0;
        let (a, b) = (point(-half, y), point(half, y));
        let Some(brush) = gradient(a, b, [argb(0, hex), argb(alpha, hex), argb(0, hex)], [0.0, 0.5, 1.0]) else { return };
        // SAFETY: the live gradient is retained until the pen is disposed and the out pointer is writable.
        let pen = GpObject::create(GdipDeletePen, |out| unsafe {
            windows_sys::Win32::Graphics::GdiPlus::GdipCreatePen2(brush.get(), width, UnitPixel, out)
        });
        if let Some(pen) = pen { canvas.line(&pen, a, b); }
    }

    fn paint_header(&self, saved: &SavedDc, header: HeaderLayout) {
        let dc = saved.0;
        let flags = DT_SINGLELINE | DT_VCENTER;
        let ui = self.fonts.get(TextFace::Ui);
        let heading_font = if let Some(strip) = header.strip {
            let rect = RECT { left: strip.left + 7, right: header.badge.left - 4, ..strip };
            saved.label(self.fonts.handle(&self.fonts.strip), CYAN, HEADER_STRIP, rect, flags);
            self.fonts.handle(&self.fonts.heading)
        } else { ui };
        saved.label(heading_font, PRIMARY, self.words.heading, header.heading, flags);
        let badge = header.badge;
        // SAFETY: stock NULL_BRUSH/DC_PEN and the active saved DC are live. Selection is restored on return.
        unsafe {
            SelectObject(dc, GetStockObject(NULL_BRUSH));
            SelectObject(dc, GetStockObject(DC_PEN));
            SetDCPenColor(dc, ACCENT);
            RoundRect(dc, badge.left, badge.top, badge.right, badge.bottom, 8, 8);
        }
        saved.label(ui, ACCENT, self.words.badge, badge, flags | DT_CENTER);
    }

    fn paint_brand(&self, saved: &SavedDc, band: RECT) {
        let flags = DT_SINGLELINE | DT_VCENTER | DT_CENTER;
        let line = |top, bottom| RECT { top: band.top + top, bottom: band.top + bottom, ..band };
        let font = |index| self.fonts.handle(&self.fonts.brand[index]);
        for (extra, index, hex, text, rect) in [
            (2, 0, 0x124974, "SORA", line(9, 49)),
            (2, 0, 0x78E5FF, "SORA", line(7, 47)),
            (3, 1, 0xFF8A1F, "RE:FORGE", line(45, 64)),
            (2, 2, 0xB9D5ED, "COMMANDER / RUST", line(64, 78)),
        ] {
            // SAFETY: the saved DC is owned by this paint and restored before returning to the window.
            unsafe { SetTextCharacterExtra(saved.0, extra); }
            saved.label(font(index), color(hex), text, rect, flags);
        }
    }

    fn draw_button(&self, item: &DRAWITEMSTRUCT) -> bool {
        let Some(saved) = SavedDc::new(item.hDC) else { return false };
        let disabled = item.itemState & ODS_DISABLED != 0;
        let (top, bottom, edge, flat) = match (disabled, item.CtlID as usize) {
            (true, _) => (0x243B55, 0x1A2B40, 0x387BA0, GREY),
            (false, DENY_ID) => (0xE0524F, 0x8F2226, 0xFF9A94, DENY),
            (false, APPROVE_ID) => (0x2F86F0, 0x0D4799, 0x9FD0FF, APPROVE),
            _ => (0x2C4466, 0x172A45, 0x56D9FF, color(0x2C4466)),
        };
        let mut label = [0u16; 64];
        // SAFETY: item selects one of our known live buttons, and the stack buffer is writable.
        let len = unsafe { GetWindowTextW(item.hwndItem, label.as_mut_ptr(), label.len() as i32) };
        if len <= 0 { return false; }
        let dc = item.hDC;
        let rect = item.rcItem;
        let neon = self.ui_session.is_some() && flat_fill(dc, rect, CARD) && (|| {
            let canvas = Canvas::new(dc, rect)?;
            let fill = vertical(rect, top, bottom)?;
            (canvas.fill_chamfer(rect, 9, fill.get())
                && canvas.outline(inset(rect, 2), 9, edge, 1.5)).then_some(())
        })().is_some();
        if !neon {
            if !flat_fill(dc, rect, flat) { return false; }
            flat_frame(dc, inset(rect, 2), color(edge));
        }
        let pressed = i32::from(!disabled && item.itemState & ODS_SELECTED != 0);
        let text_rect = RECT { top: rect.top + pressed, bottom: rect.bottom + pressed, ..rect };
        let drew = saved.text(self.fonts.get(TextFace::Ui), if disabled { GREY_TEXT } else { PRIMARY },
            &label[..len as usize], text_rect, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
        if item.itemState & ODS_FOCUS != 0 {
            let line = RECT { left: rect.left + 18, right: rect.right - 18, top: rect.bottom - 5, bottom: rect.bottom - 3 };
            flat_fill(dc, line, PRIMARY);
        }
        drew
    }
}

struct ReviewPicture {
    rect: RECT,
    marked: Vec<u8>,
}
impl ReviewPicture {
    fn new(p: &WindowPicture, rect: RECT) -> Self {
        let mut marked=p.pixels.clone();
        let [cx,cy]=p.point;
        for y in (cy-15).max(0)..=(cy+15).min(p.height-1) {
            for x in (cx-15).max(0)..=(cx+15).min(p.width-1) {
                let (dx,dy)=(x-cx,y-cy);
                let d=dx*dx+dy*dy;
                let gap=(dx.abs()<=2 && (10..=15).contains(&dy.abs())) ||
                    (dy.abs()<=2 && (10..=15).contains(&dx.abs()));
                if (36..=72).contains(&d) || gap {
                    let bright=(49..=64).contains(&d) ||
                        (gap && (dx.abs()<=1 || dy.abs()<=1));
                    let i=((y*p.width+x)*4) as usize;
                    marked[i..i+4].copy_from_slice(if bright {&[0,255,255,0]} else {&[0,0,0,0]});
                }
            }
        }
        Self {rect,marked}
    }
    fn draw(&self, dc:HDC, dirty:RECT)->bool {
        let r=self.rect;
        if !intersects(r,dirty) {return true;}
        let (width,height)=rect_size(r);
        let info=BITMAPINFO {bmiHeader:BITMAPINFOHEADER {biSize:size_of::<BITMAPINFOHEADER>() as u32,
            biWidth:width,biHeight:-height,biPlanes:1,biBitCount:32,biCompression:BI_RGB, ..Default::default()},
            ..Default::default()};
        let Some(_saved)=SavedDc::new(dc) else {return false;};
        // Dirty clipping applies to both the bitmap and the mark; the dimensions
        // are identical on both sides of the call, so nothing is rescaled.
        let clip=unsafe {IntersectClipRect(dc,dirty.left,dirty.top,dirty.right,dirty.bottom)};
        if clip==0 {return false;}
        let n=unsafe {StretchDIBits(dc,r.left,r.top,width,height,0,0,width,height,
            self.marked.as_ptr().cast(),&info,DIB_RGB_COLORS,SRCCOPY)};
        n!=0 && n != -1
    }
}

struct ReviewUi {
    review_clock: SharedReviewClock,
    presence: Arc<ConfirmedPresence>,
    labels: Labels,
    last_display: Cell<Option<(u64, Option<u64>)>>,
}

#[derive(Default)]
struct State {
    ui: Option<ReviewUi>,
    theme: Option<Theme>,
    window: Cell<HWND>,
    deny: Cell<HWND>,
    approve: Cell<HWND>,
    pause: Cell<HWND>,
    countdown: Cell<HWND>,
    visible: Cell<bool>,
    error: Cell<Option<DialogError>>,
    answer: Cell<Option<DialogDecision>>,
    approve_guard_until: Cell<Option<Instant>>,
    approve_latch: Cell<bool>,
    picture: RefCell<Option<ReviewPicture>>,
    picture_drawn: Cell<bool>,
    minimized: Cell<bool>,
    moving: Cell<bool>,
    close_pressed: Cell<bool>,
    close_pointer: Cell<Option<u16>>,
}

impl State {
    fn picture_ready(&self) -> bool { self.picture_drawn.get() || self.picture.borrow().is_none() }

    fn picture_failed(&self) {
        self.picture_drawn.set(false);
        self.error.set(Some(display_failure("display:window_action_picture")));
        let h=self.approve.get();
        if !h.is_null() {unsafe {EnableWindow(h,0);}}
        self.end_modal_loop();
    }

    fn paint_picture(&self, dc:HDC, client:RECT, dirty:RECT) {
        let Some(rect)=self.picture.borrow().as_ref().map(|p|p.rect) else{return;};
        if rect.left<client.left || rect.top<client.top || rect.right>client.right || rect.bottom>client.bottom {
            self.picture_failed(); return;
        }
        if !intersects(rect,dirty) {return;}
        let drawn=self.picture.borrow().as_ref().is_some_and(|p|p.draw(dc,dirty));
        if !drawn {self.picture_failed();return;}
        if rect.left>=dirty.left && rect.top>=dirty.top && rect.right<=dirty.right && rect.bottom<=dirty.bottom {
            self.picture_drawn.set(true);
            let h=self.approve.get();
            if !h.is_null() && self.approve_guard_until.get().is_none() && self.error.get().is_none() {
                unsafe {EnableWindow(h,1);}
            }
        }
    }

    fn outcome(&self, now: Instant) -> Option<Result<DialogDecision, DialogError>> {
        let ui = self.ui.as_ref()?;
        if ui.presence.valid_until(now).is_none() {
            return Some(Err(invalidated("ui_presence")));
        }
        if let Some(error) = self.error.get() {
            return Some(Err(error));
        }
        let Ok(timer) = ui.review_clock.lock() else { return Some(Err(invalidated("ui_review_clock"))) };
        let expired = timer.expired(now);
        match self.answer.get() {
            Some(DialogDecision::Approve) if expired => Some(Err(invalidated("ui_approval_expired"))),
            Some(answer) => Some(Ok(answer)),
            None if expired => Some(Ok(DialogDecision::Expired)),
            None => None,
        }
    }

    fn guard_approval(&self, now: Instant) {
        let approve = self.approve.get();
        if !approve.is_null() {
            self.approve_guard_until.set(Some(now + APPROVAL_GUARD));
            // SAFETY: Approve is a live child control owned by this UI thread.
            unsafe { EnableWindow(approve, 0); }
        }
    }

    fn end_modal_loop(&self) {
        // SAFETY: GetCapture queries mouse capture on the current UI thread.
        let capture = unsafe { GetCapture() };
        if let Some(target) = self.modal_cancel_target(capture) {
            // SAFETY: target is a live window belonging to this review on the current UI thread.
            unsafe { SendMessageW(target, WM_CANCELMODE, 0, 0); }
        }
    }

    fn modal_cancel_target(&self, capture: HWND) -> Option<HWND> {
        let hwnd = self.window.get();
        if hwnd.is_null() {
            return None;
        }
        if capture.is_null() {
            return self.moving.get().then_some(hwnd);
        }
        // SAFETY: both handles are queried on the owning thread to check review ancestry.
        (capture == hwnd || unsafe { IsChild(hwnd, capture) } != 0).then_some(capture)
    }

    fn timer_tick(&self, now: Instant) {
        if let Some(outcome) = self.outcome(now) {
            match outcome {
                Ok(answer) => self.answer.set(Some(answer)),
                Err(error) => self.error.set(Some(error)),
            }
            self.end_modal_loop();
            return;
        }
        if self.approve_guard_until.get().is_some_and(|until| now >= until) {
            self.approve_guard_until.set(None);
            // SAFETY: Approve is a live child control of the timer's window.
            if self.picture_ready() { unsafe { EnableWindow(self.approve.get(), 1); } }
        }
        if let Err(error) = self.refresh_time(now) {
            self.error.set(Some(error));
            self.end_modal_loop();
        }
    }

    fn refresh_time(&self, now: Instant) -> Result<(), DialogError> {
        let ui = self.ui.as_ref().ok_or_else(|| unavailable("ui_state", 0))?;
        let (remaining, pause_left) = {
            let timer = ui.review_clock.lock().map_err(|_| invalidated("ui_review_clock"))?;
            let pause_left = timer.paused(now).then(|| remaining_seconds(timer.pause_left(now)));
            (timer.remaining(now), pause_left)
        };
        if let Some(theme) = &self.theme {
            theme.set_face(self.window.get(), face(remaining, pause_left.is_some()));
        }
        let seconds = remaining_seconds(remaining);
        let previous = ui.last_display.get();
        if previous == Some((seconds, pause_left)) {
            return Ok(());
        }
        let text = match pause_left {
            Some(pause_left) => (ui.labels.paused)(seconds, pause_left),
            None => (ui.labels.remaining)(seconds),
        };
        set_text(self.countdown.get(), &text, "set_text:countdown")?;
        if previous.is_none_or(|(before, _)| before != seconds) {
            set_text(self.window.get(), &(ui.labels.title)(seconds), "set_text:title")?;
        }
        // A review with a picture has no Pause button, and SetWindowTextW reports success for a null window.
        if !self.pause.get().is_null()
            && previous.is_none_or(|(_, before)| before.is_some() != pause_left.is_some())
        {
            let label = if pause_left.is_some() { ui.labels.resume } else { ui.labels.pause };
            set_text(self.pause.get(), label, "set_text:pause")?;
        }
        ui.last_display.set(Some((seconds, pause_left)));
        Ok(())
    }

    fn close(&self) {
        if self.visible.get() && self.answer.get().is_none() {
            self.answer.set(Some(DialogDecision::Closed));
        }
    }

    fn start_close_press(&self) {
        if !self.visible.get() || self.answer.get().is_some() {
            return;
        }
        let hwnd = self.window.get();
        // SAFETY: capture is requested and checked only on the window's owning UI thread.
        let captured = unsafe { SetCapture(hwnd); GetCapture() == hwnd };
        self.close_pressed.set(captured);
        if !captured {
            self.error.set(Some(DialogError::Invalidated));
        }
    }

    fn release_close_press(&self) -> bool {
        if !self.close_pressed.replace(false) {
            return false;
        }
        let hwnd = self.window.get();
        // SAFETY: release only capture belonging to this window on this thread.
        let released = !hwnd.is_null() && unsafe { GetCapture() == hwnd && ReleaseCapture() != 0 };
        if !released {
            self.error.set(Some(DialogError::Invalidated));
        }
        released
    }

    fn finish_close_press(&self, lparam: LPARAM) -> bool {
        if !self.close_pressed.get() {
            return false;
        }
        let hwnd = self.window.get();
        let mut release = POINT { x: i32::from(lparam as i16), y: i32::from((lparam >> 16) as i16) };
        // SAFETY: hwnd is live on this thread, and release is an initialized writable POINT.
        let mapped = unsafe { ClientToScreen(hwnd, &mut release) } != 0;
        let released = self.release_close_press();
        if mapped && released {
            if let (Ok(x), Ok(y)) = (i16::try_from(release.x), i16::try_from(release.y)) {
                let screen = (u32::from(x as u16) | (u32::from(y as u16) << 16)) as LPARAM;
                if hit_close(hwnd, screen) {
                    self.close();
                }
            }
        }
        true
    }
}

fn hit_close(hwnd: HWND, screen_point: LPARAM) -> bool {
    // SAFETY: the live top-level window receives its standard hit test with packed signed coordinates.
    let hit = unsafe { DefWindowProcW(hwnd, WM_NCHITTEST, 0, screen_point) };
    hit == HTCLOSE as LRESULT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptionRoute {
    Default, Ignore, Close, Press, Release, PointerPress, PointerContinue, PointerCancel,
    PointerRelease { over_close: bool },
}

fn caption_route(message: u32, wparam: WPARAM, lparam: LPARAM) -> CaptionRoute {
    match message {
        WM_CLOSE => CaptionRoute::Close,
        WM_SYSCOMMAND if wparam & 0xfff0 == SC_CLOSE as usize => CaptionRoute::Close,
        // Preserve OS idle and display policy while the review has focus.
        WM_SYSCOMMAND if matches!((wparam & 0xfff0) as u32,
            SC_MOVE | SC_MINIMIZE | SC_RESTORE | SC_SCREENSAVE | SC_MONITORPOWER) => CaptionRoute::Default,
        WM_SYSKEYDOWN if wparam == usize::from(VK_F4) && lparam & ALT_CONTEXT != 0 => CaptionRoute::Close,
        WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR if wparam == usize::from(VK_SPACE) => CaptionRoute::Ignore,
        WM_NCLBUTTONDOWN if wparam == HTCLOSE as usize => CaptionRoute::Press,
        WM_NCLBUTTONDOWN if wparam == HTCAPTION as usize || wparam == HTMINBUTTON as usize => CaptionRoute::Default,
        WM_LBUTTONUP => CaptionRoute::Release,
        WM_NCPOINTERDOWN if (wparam >> 16) as u16 == HTCLOSE as u16 => CaptionRoute::PointerPress,
        WM_NCPOINTERUP => CaptionRoute::PointerRelease { over_close: (wparam >> 16) as u16 == HTCLOSE as u16 },
        WM_POINTERUP if u32::from((wparam >> 16) as u16) & POINTER_MESSAGE_FLAG_CANCELED != 0 => CaptionRoute::PointerCancel,
        // Client releases carry flags in the high word and cannot confirm a
        // caption hit without reinterpreting DPI-dependent screen coordinates.
        WM_POINTERUP => CaptionRoute::PointerRelease { over_close: false },
        WM_POINTERCAPTURECHANGED => CaptionRoute::PointerCancel,
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERENTER | WM_POINTERLEAVE
        | WM_POINTERWHEEL | WM_POINTERHWHEEL => CaptionRoute::PointerContinue,
        // Leave size, system menus and other non-client input unavailable.
        WM_SYSCOMMAND | WM_CONTEXTMENU | WM_NCLBUTTONDOWN..=WM_NCMBUTTONDBLCLK
        | WM_NCXBUTTONDOWN..=WM_NCXBUTTONDBLCLK | WM_NCPOINTERDOWN | WM_NCPOINTERUPDATE => CaptionRoute::Ignore,
        _ => CaptionRoute::Default,
    }
}

thread_local! {
    static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let state = STATE.try_with(|entry| entry.borrow().as_ref().filter(|state| state.window.get() == hwnd).cloned())
        .ok().flatten();
    if let Some(state) = state {
        if let Some(drawn) = state.handle_drawing(hwnd, message, wparam, lparam) {
            return drawn;
        }
        if state.handle_message(message, wparam, lparam) {
            return 0;
        }
    }
    // SAFETY: the callback forwards the OS-supplied message intact to Win32 default handling.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

impl State {
    fn button(&self, id: usize) -> HWND {
        match id {
            DENY_ID => self.deny.get(),
            APPROVE_ID => self.approve.get(),
            PAUSE_ID => self.pause.get(),
            _ => null_mut(),
        }
    }

    fn handle_drawing(&self, hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let theme = self.theme.as_ref()?;
        match message {
            WM_COMMAND => {
                if lparam != 0 && lparam as HWND == theme.body.get() {
                    let focused = match u32::from((wparam >> 16) as u16) {
                        EN_SETFOCUS => Some(true),
                        EN_KILLFOCUS => Some(false),
                        _ => None,
                    };
                    if focused.is_some_and(|focused| theme.body_focus.replace(focused) != focused) {
                        theme.invalidate_body_focus(hwnd);
                    }
                }
                None // Leave all WM_COMMAND messages on the existing button path.
            }
            WM_ERASEBKGND if wparam != 0 => Some(1), // WM_PAINT fills the dirty parent area in one pass.
            WM_PAINT => {
                theme.paint(hwnd, self);
                Some(0)
            }
            WM_CTLCOLORSTATIC if wparam != 0 && lparam != 0 => {
                Some(theme.static_colors(wparam as HDC, lparam as HWND, self.countdown.get()) as LRESULT)
            }
            WM_DRAWITEM if lparam != 0 && !self.button(wparam).is_null() => {
                // SAFETY: for WM_DRAWITEM Win32 supplies a live DRAWITEMSTRUCT for this invocation.
                let item = unsafe { &*(lparam as *const DRAWITEMSTRUCT) };
                (item.CtlType == ODT_BUTTON && item.CtlID as usize == wparam && item.hwndItem == self.button(wparam)
                    && theme.draw_button(item)).then_some(1)
            }
            _ => None,
        }
    }

    fn handle_message(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        match caption_route(message, wparam, lparam) {
            CaptionRoute::Close => { self.close(); return true; }
            CaptionRoute::Ignore => return true,
            CaptionRoute::Press => { self.start_close_press(); return true; }
            CaptionRoute::Release => return self.finish_close_press(lparam),
            CaptionRoute::PointerPress => {
                if self.visible.get() && self.answer.get().is_none() && self.close_pointer.get().is_none() {
                    // Win32 implicitly captures the contacting pointer until release.
                    self.close_pointer.set(Some(wparam as u16));
                }
                return true;
            }
            CaptionRoute::PointerContinue => return self.close_pointer.get() == Some(wparam as u16),
            CaptionRoute::PointerCancel => return self.finish_pointer(wparam as u16),
            CaptionRoute::PointerRelease { over_close } => {
                let owned = self.finish_pointer(wparam as u16);
                if owned && over_close {
                    self.close();
                }
                return owned || message == WM_NCPOINTERUP;
            }
            CaptionRoute::Default => {}
        }
        match message {
            WM_COMMAND if self.visible.get() => {
                self.button_command(wparam, lparam as HWND);
                true
            }
            WM_TIMER if wparam == REVIEW_TIMER_ID => {
                self.timer_tick(Instant::now());
                true
            }
            WM_ACTIVATE if self.visible.get() && wparam as u16 != WA_INACTIVE as u16 => {
                self.guard_approval(Instant::now());
                false
            }
            WM_SIZE => {
                let minimized = wparam == SIZE_MINIMIZED as usize;
                if self.minimized.replace(minimized) && !minimized {
                    self.guard_approval(Instant::now());
                    self.reclamp_position();
                }
                false
            }
            WM_ENTERSIZEMOVE => {
                self.moving.set(true);
                false
            }
            WM_EXITSIZEMOVE => {
                self.moving.set(false);
                self.guard_approval(Instant::now());
                false
            }
            WM_MOVING | WM_SIZING => {
                // A busy nested move loop can defer lower-priority WM_TIMER messages.
                self.timer_tick(Instant::now());
                false
            }
            WM_SETTINGCHANGE if wparam == SPI_SETWORKAREA as usize => {
                self.reclamp_position();
                false
            }
            WM_WINDOWPOSCHANGING if lparam != 0 => {
                // SAFETY: Win32 provides a writable WINDOWPOS for this message, valid through this callback.
                let position = unsafe { &mut *(lparam as *mut WINDOWPOS) };
                self.clamp_position(position);
                false
            }
            WM_CAPTURECHANGED => {
                self.close_pressed.set(false);
                false
            }
            WM_CANCELMODE => {
                self.release_close_press();
                self.close_pointer.set(None);
                false
            }
            WM_NCDESTROY => {
                self.error.set(Some(DialogError::Invalidated));
                self.window.set(null_mut());
                false
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                if self.visible.get() {
                    self.error.set(Some(DialogError::Invalidated));
                }
                false
            }
            _ => false,
        }
    }

    fn button_command(&self, notification: WPARAM, source: HWND) {
        if source.is_null() || self.answer.get().is_some() || self.error.get().is_some() {
            return;
        }
        // BN_CLICKED is zero in the high word, so any other notification misses the ID.
        if notification == DENY_ID && source == self.deny.get() {
            self.answer.set(Some(DialogDecision::Deny));
            return;
        }
        if notification == APPROVE_ID {
            if source != self.approve.get() || !self.approve_latch.get() {
                return;
            }
            // SAFETY: the reserved argument is null. Reject reentrant sends from other threads.
            if unsafe { InSendMessageEx(null()) } != ISMEX_NOSEND {
                return;
            }
            self.approve_latch.set(false);
        }
        let Some(ui) = &self.ui else { return };
        let now = Instant::now();
        if self.minimized.get() || self.moving.get() || ui.presence.valid_until(now).is_none() {
            return;
        }
        let Ok(mut timer) = ui.review_clock.lock() else {
            self.error.set(Some(DialogError::Invalidated));
            return;
        };
        match notification {
            APPROVE_ID if self.approve_guard_until.get().is_none() && self.picture_ready() => {
                if timer.expired(now) {
                    self.error.set(Some(DialogError::Invalidated));
                } else {
                    // Freeze accumulated pause at the decision, before caller-side authorization checks.
                    timer.resume(now);
                    self.answer.set(Some(DialogDecision::Approve));
                }
            }
            PAUSE_ID if source == self.pause.get() && !timer.expired(now) => {
                if timer.paused(now) { timer.resume(now); } else { timer.pause(now); }
                drop(timer);
                if let Err(error) = self.refresh_time(now) {
                    self.error.set(Some(error));
                }
            }
            _ => {}
        }
    }

    fn clamp_position(&self, position: &mut WINDOWPOS) {
        if position.flags & (SWP_NOMOVE | SWP_NOSIZE) == (SWP_NOMOVE | SWP_NOSIZE) {
            return;
        }
        let hwnd = self.window.get();
        // SAFETY: the review HWND belongs to this UI thread. Win32 owns the iconic placement.
        if hwnd.is_null() || unsafe { IsIconic(hwnd) } != 0 {
            return;
        }
        let mut current = RECT::default();
        // SAFETY: the live window and writable stack rectangle are valid for this call.
        if unsafe { GetWindowRect(hwnd, &mut current) } == 0 {
            self.refuse_position(position);
            return;
        }
        let [width, height] = if position.flags & SWP_NOSIZE != 0 {
            [current.right - current.left, current.bottom - current.top]
        } else {
            [position.cx, position.cy]
        };
        let [x, y] = if position.flags & SWP_NOMOVE != 0 {
            [current.left, current.top]
        } else {
            [position.x, position.y]
        };
        let proposed = RECT { left: x, top: y, right: x.saturating_add(width), bottom: y.saturating_add(height) };
        // SAFETY: both queries use this thread's live window or the initialized proposed rectangle.
        let (nearest, current_monitor) = unsafe {
            (MonitorFromRect(&proposed, MONITOR_DEFAULTTONEAREST), MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST))
        };
        for monitor in [nearest, current_monitor] {
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            // SAFETY: `monitor` came from the system and `info` is writable with the correct size.
            if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
                continue;
            }
            let work = info.rcWork;
            if width > 0 && height > 0 && width <= work.right - work.left && height <= work.bottom - work.top {
                position.x = x.clamp(work.left, work.right - width);
                position.y = y.clamp(work.top, work.bottom - height);
                if position.x != current.left || position.y != current.top {
                    position.flags &= !SWP_NOMOVE;
                }
                return;
            }
        }
        self.refuse_position(position);
    }

    fn reclamp_position(&self) {
        let hwnd = self.window.get();
        // SAFETY: query only the live review HWND. The system manages its minimized rectangle.
        if hwnd.is_null() || self.minimized.get() || unsafe { IsIconic(hwnd) } != 0 {
            return;
        }
        let mut current = RECT::default();
        // SAFETY: this thread owns the window and `current` is a writable RECT.
        if unsafe { GetWindowRect(hwnd, &mut current) } == 0 {
            self.error.set(Some(DialogError::Invalidated));
            return;
        }
        let mut position = WINDOWPOS {
            hwnd, x: current.left, y: current.top, flags: SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER, ..Default::default()
        };
        self.clamp_position(&mut position);
        if (position.x, position.y) != (current.left, current.top) {
            // SAFETY: adjust this thread's live window inside the work area, preserving its fixed size and activation.
            if unsafe { SetWindowPos(hwnd, null_mut(), position.x, position.y, 0, 0, position.flags) } == 0 {
                self.error.set(Some(DialogError::Invalidated));
            }
        }
    }

    fn refuse_position(&self, position: &mut WINDOWPOS) {
        position.flags |= SWP_NOMOVE | SWP_NOSIZE;
        self.error.set(Some(DialogError::Invalidated));
    }

    fn finish_pointer(&self, id: u16) -> bool {
        if self.close_pointer.get() != Some(id) {
            return false;
        }
        self.close_pointer.set(None);
        true
    }
}

struct WindowClass {
    name: Vec<u16>,
    module: HINSTANCE,
}

impl WindowClass {
    fn register() -> Result<Self, DialogError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = wide(&format!("SoraCommanderOwnerReview{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        // SAFETY: null selects the current image. Save its failure before the next API call.
        let module = unsafe { GetModuleHandleW(null()) };
        let module_error = module.is_null().then(|| unavailable_win32("get_module"));
        // SAFETY: a null instance and IDC_ARROW select a predefined system cursor.
        let cursor = unsafe { LoadCursorW(null_mut(), IDC_ARROW) };
        if let Some(error) = module_error {
            return Err(error);
        }
        if cursor.is_null() {
            return Err(unavailable_win32("load_cursor"));
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc), hInstance: module, lpszClassName: name.as_ptr(),
            hCursor: cursor, hbrBackground: (COLOR_WINDOW as usize + 1) as _, ..Default::default()
        };
        // SAFETY: class and its terminated name are live during registration; the callback uses thread-local state.
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(unavailable_win32("register_class"));
        }
        Ok(Self { name, module })
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        // SAFETY: the window using this registered class is destroyed before the name is released.
        unsafe { UnregisterClassW(self.name.as_ptr(), self.module) };
    }
}

struct Window {
    class: WindowClass,
    state: Rc<State>,
    body: HWND,
    art_result: Option<mpsc::Receiver<Option<Pictures>>>,
    #[cfg(test)]
    displayed: Vec<(HWND, HWND)>,
}

struct PlannedRow<'a> {
    label: &'a str,
    value: &'a str,
    role: TextFace,
    label_bounds: [i32; 4],
    bounds: [i32; 4],
    notice: Option<usize>,
}

struct WindowLayout<'a> {
    client: RECT,
    decoration: DecorationLayout,
    rows: Vec<PlannedRow<'a>>,
    body: Option<[i32; 4]>,
    picture: Option<RECT>,
    countdown: [i32; 4],
    buttons: [[i32; 4]; 3],
}

impl Window {
    fn build(input: &WindowInput<'_>, presence: Arc<ConfirmedPresence>) -> Result<Self, DialogError> {
        Self::build_in(input, presence, None)
    }

    fn build_in(input: &WindowInput<'_>, presence: Arc<ConfirmedPresence>, work_area: Option<RECT>)
        -> Result<Self, DialogError>
    {
        write_diagnostic(StageDiagnostic::BuildStart);
        let palette = Palette::new();
        // SAFETY: DEFAULT_GUI_FONT is a predefined stock font, borrowed for the lifetime of the controls.
        let stock = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
        if stock.is_null() {
            return Err(unavailable("stock_font", 0));
        }
        let class = WindowClass::register()?;
        let title = wide(&(input.display.labels.title)(DIALOG_BUDGET.as_secs()));
        // SAFETY: the parent/class arguments are valid, both strings terminated, and WS_VISIBLE is absent.
        let hwnd = unsafe {
            CreateWindowExW(0, class.name.as_ptr(), title.as_ptr(), WINDOW_STYLE, 0, 0, 1, 1,
                null_mut(), null_mut(), class.module, null())
        };
        if hwnd.is_null() {
            return Err(unavailable_win32("create_window"));
        }
        let state = Rc::new(State {
            ui: Some(ReviewUi {
                review_clock: Arc::clone(input.review_clock), presence, labels: input.display.labels,
                last_display: Cell::default(),
            }),
            theme: Some(Theme {
                palette, fonts: Fonts::new(hwnd, stock), words: input.display.header,
                layout: Cell::default(), secondary: RefCell::default(), notices: Cell::default(),
                body: Cell::default(), body_focus: Cell::default(), pictures: OnceCell::new(),
                face: Cell::default(), ui_session: GdiPlus::start(),
            }),
            ..State::default()
        });
        state.window.set(hwnd);
        let mut window = Self {
            class, state, body: null_mut(), art_result: None,
            #[cfg(test)]
            displayed: Vec::new(),
        };
        let won_slot = STATE.with(|entry| {
            let mut entry = entry.borrow_mut();
            if entry.is_some() { return false; }
            *entry = Some(Rc::clone(&window.state));
            true
        });
        if !won_slot {
            return Err(unavailable("window_state_slot", 0));
        }
        // SAFETY: these DWM attributes each take a 32-bit value and apply to this thread's own HWND.
        // Unsupported attributes leave the standard caption alone.
        for (attribute, value) in [(DWMWA_USE_IMMERSIVE_DARK_MODE, 1u32),
            (DWMWA_CAPTION_COLOR, BACKGROUND), (DWMWA_TEXT_COLOR, PRIMARY)]
        {
            unsafe { DwmSetWindowAttribute(hwnd, attribute as u32, std::ptr::from_ref(&value).cast(), size_of::<u32>() as u32) };
        }
        let work = window.layout(input, work_area)?;
        // An explicit synthetic work area is used by hidden tests that must not activate the window.
        if work_area.is_none() { window.focus(window.state.deny.get())?; }
        let now = Instant::now();
        window.state.guard_approval(now);
        window.state.refresh_time(now)?;
        // SAFETY: this non-callback timer posts WM_TIMER to the live window on its owning UI thread.
        if unsafe { SetTimer(hwnd, REVIEW_TIMER_ID, POLL_MS, None) } == 0 {
            return Err(unavailable_win32("set_timer"));
        }
        let rect = observed_window_rect(hwnd).unwrap_or_default();
        // SAFETY: SM_CMONITORS queries the display monitor count and takes no pointers.
        let monitors = unsafe { GetSystemMetrics(SM_CMONITORS) };
        write_diagnostic(StageDiagnostic::Built { rect, work, monitors });
        Ok(window)
    }

    fn theme(&self) -> &Theme {
        self.state.theme.as_ref().expect("built window theme")
    }

    fn request_art(&mut self, assets: [&'static [u8]; 3]) {
        if self.theme().band_width() == 0 {
            return;
        }
        let (result, receiver) = mpsc::channel();
        write_diagnostic(StageDiagnostic::ArtRequested);
        // The detached decoder owns only embedded bytes and its result sender. Review timing and decisions stay on the UI thread.
        if thread::Builder::new().spawn(move || {
            let pictures = Pictures::load(assets);
            let ok = pictures.is_some();
            let _ = result.send(pictures);
            write_diagnostic(StageDiagnostic::ArtDone { ok });
        }).is_ok() {
            self.art_result = Some(receiver);
        } else {
            write_diagnostic(StageDiagnostic::ArtDone { ok: false });
        }
    }

    fn collect_art(&mut self) {
        let Some(receiver) = &self.art_result else { return };
        let pictures = match receiver.try_recv() {
            Ok(pictures) => pictures,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.art_result = None;
        if let Some(pictures) = pictures {
            if self.theme().pictures.set(pictures).is_ok() {
                self.theme().invalidate_band(self.state.window.get());
            }
        }
    }

    fn layout(&mut self, input: &WindowInput<'_>, work_area: Option<RECT>) -> Result<RECT, DialogError> {
        let mut work = work_area.unwrap_or_default();
        let mut frame = RECT::default();
        // SAFETY: SPI_GETWORKAREA writes only to this initialized, writable RECT.
        let got_work = work_area.is_some() || unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, std::ptr::from_mut(&mut work).cast(), 0) != 0
        };
        let work_error = (!got_work).then(|| unavailable_win32("get_work_area"));
        // SAFETY: the frame RECT is initialized and writable.
        let got_frame = unsafe { AdjustWindowRectEx(&mut frame, WINDOW_STYLE, 0, 0) };
        if let Some(error) = work_error {
            return Err(error);
        }
        if got_frame == 0 {
            return Err(unavailable_win32("adjust_window_rect"));
        }
        let (frame_width, frame_height) = rect_size(frame);
        let work_size = rect_size(work);
        let plan = plan_layout(work_size, (frame_width, frame_height), |width, max_height, band, full| {
            if band && input.display.picture.is_some() { return Err(DialogError::Display); }
            self.measure_layout(input, width, max_height, band, full)
        })?;
        self.theme().layout.set(Some(plan.decoration));
        *self.state.picture.borrow_mut() = input.display.picture.as_deref().zip(plan.picture)
            .map(|(p, r)| ReviewPicture::new(p, r));
        for row in plan.rows {
            let (label_control, value_style) = if row.label.is_empty() { (null_mut(), STATIC_STYLE) } else {
                let control = self.control(w!("STATIC"), row.label, STATIC_STYLE, 0, row.label_bounds, TextFace::Ui, "create_control:row_label")?;
                self.theme().secondary.borrow_mut().push(control);
                (control, STATIC_STYLE | SS_EDITCONTROL)
            };
            let value_control = self.control(w!("STATIC"), row.value, value_style, 0, row.bounds, row.role, "create_control:row_value")?;
            if let Some(index) = row.notice {
                let mut notices = self.theme().notices.get();
                notices[index] = value_control;
                self.theme().notices.set(notices);
            }
            #[cfg(test)]
            self.displayed.push((label_control, value_control));
            #[cfg(not(test))]
            let _ = label_control;
        }
        if let Some((body, bounds)) = input.display.body.as_deref().zip(plan.body) {
            self.body = self.read_only_body(body, bounds).map_err(|error| display_in_work_area(error, work_size))?;
            self.theme().body.set(self.body);
        }

        let labels = &input.display.labels;
        self.state.countdown.set(self.control(w!("STATIC"), "", STATIC_STYLE, 0, plan.countdown, TextFace::Ui, "create_control:countdown")?);
        let button_style = BS_OWNERDRAW as u32 | WS_TABSTOP;
        let [deny_bounds, approve_bounds, pause_bounds] = plan.buttons;
        let deny = self.control(w!("BUTTON"), labels.deny, button_style, DENY_ID, deny_bounds, TextFace::Ui, "create_control:deny")?;
        let approve = self.control(w!("BUTTON"), labels.approve, button_style | WS_DISABLED, APPROVE_ID, approve_bounds, TextFace::Ui, "create_control:approve")?;
        let pause = if input.display.picture.is_none() {
            self.control(w!("BUTTON"), labels.pause, button_style, PAUSE_ID, pause_bounds, TextFace::Ui, "create_control:pause")?
        } else { null_mut() };
        self.state.deny.set(deny);
        self.state.approve.set(approve);
        self.state.pause.set(pause);
        let outer_width = plan.client.right + frame_width;
        let outer_height = plan.client.bottom + frame_height;
        // SAFETY: own hidden window, bounded geometry inside the primary work area, no activation or z-order change.
        if unsafe { SetWindowPos(self.state.window.get(), null_mut(), work.right - outer_width - PAD,
            work.top + (work_size.1 - outer_height) / 2, outer_width, outer_height, SWP_NOACTIVATE | SWP_NOZORDER) } == 0
        {
            return Err(unavailable_win32("set_window_pos"));
        }
        if let Some(error) = self.state.error.get() { return Err(error); }
        Ok(work)
    }

    fn measure_layout<'a>(&self, input: &WindowInput<'a>, width: i32, max_height: i32, band: bool, full: bool)
        -> Result<WindowLayout<'a>, DialogError>
    {
        // Prefer the corner footer. If it cannot fit, keep the earlier footer for the same card.
        match self.measure_layout_in(input, width, max_height, band, full, true) {
            Err(DialogError::Display) => {
                REVIEW_DIAGNOSTIC.set(None);
                self.measure_layout_in(input, width, max_height, band, full, false)
            }
            result => result,
        }
    }

    fn measure_layout_in<'a>(&self, input: &WindowInput<'a>, width: i32, max_height: i32, band: bool, full: bool,
        corner: bool) -> Result<WindowLayout<'a>, DialogError>
    {
        let hwnd = self.state.window.get();
        let fonts = &self.theme().fonts;
        let measure = Measure::new(hwnd, fonts.get(TextFace::Ui))?;
        let value_measure = Measure::new(hwnd, fonts.get(TextFace::Value))?;
        let display = input.display;
        let overview_measure = if display.overview.is_empty() { None }
            else { Measure::optional(hwnd, fonts.get(TextFace::Overview)) };
        let margin = if full { FRAME_PAD } else { 5 };
        let pad = if full { PAD } else { PAD - margin };
        let label_width = if band { COMPACT_LABEL_WIDTH } else { LABEL_WIDTH };
        let mut client = RECT { right: width, bottom: max_height, ..Default::default() };
        let card = card_rect(client, band, margin);
        let left = card.left + pad;
        let right = card.right - pad;
        let content_width = right - left;
        // The corner footer pins three equal buttons to the card's inner bottom-right corner and puts the
        // countdown on the row above them.
        let wide = corner && content_width >= 3 * CORNER_BUTTON_WIDTH + 2 * CORNER_GAP;
        let button_height = if wide { CORNER_BUTTON_HEIGHT } else { BUTTON_HEIGHT };
        let value_gap = if band { COMPACT_LABEL_GAP } else { PAD };
        let value_left = left + label_width + value_gap;
        let value_width = right - value_left;
        if value_width < 160 { return Err(display_failure("display:value_width")); }
        let header = self.header_layout(&measure, card, left, right, full)?;
        let labels = &display.labels;
        let overview = display.overview.iter().enumerate().map(|(index, value)| {
            ("", value.as_str(), if index == 0 && overview_measure.is_some() { TextFace::Overview }
                else { TextFace::Ui }, index.checked_sub(1))
        });
        let values = display.rows.iter().map(|(label, value, role)| (label.as_str(), value.as_str(), *role, None));
        let id = [(labels.pending_id, input.review_id, TextFace::Value, None)];
        let after_id = display.after_id.iter().map(|value| {
            ("", value.as_str(), if value.contains('\\') { TextFace::Value } else { TextFace::Ui }, None)
        });
        let mut top = header.heading.bottom + ROW_GAP + i32::from(full) * 2;
        let mut rows = Vec::new();
        let mut notices = [None; 2];
        let footer_pad = if full { 6 } else { PAD - 4 };
        let body_min = if display.body.is_some() { FILE_BODY_MIN_HEIGHT + ROW_GAP } else { 0 };
        let row_limit = max_height - margin - pad - footer_pad - button_height - body_min;
        for (label, value, role, notice) in overview.chain(values).chain(id).chain(after_id) {
            let measured = match role { TextFace::Ui => &measure, TextFace::Value => &value_measure,
                TextFace::Overview => overview_measure.as_ref().unwrap_or(&measure) };
            let (bounds, label_bounds, bottom) = if let Some(index) = notice {
                let (box_left, text_left, text_width, y_pad) = if full { (left, left + 10, content_width - 18, 3) }
                    else { (left - 5, left, content_width, 0) };
                let h = measured.height(value, text_width)?;
                let bottom = top + h + 2 * y_pad;
                notices[index] = Some(RECT { left: box_left, top, right, bottom });
                ([text_left, top + y_pad, text_width, h], [0; 4], bottom)
            } else if label.is_empty() {
                let h = measured.height(value, content_width)?;
                ([left, top, content_width, h], [0; 4], top + h)
            } else {
                let h = measure.height(label, label_width)?.max(measured.value_height(value, value_width)?);
                ([value_left, top, value_width, h], [left, top, label_width, h], top + h)
            };
            top = bottom + ROW_GAP;
            if top > row_limit { return Err(display_failure("display:row_limit")); }
            rows.push(PlannedRow { label, value, role, label_bounds, bounds, notice });
        }
        let picture = if let Some(p) = display.picture.as_ref() {
            if p.width > content_width { return Err(display_failure("display:window_action_picture_width")); }
            let picture_left = left + (content_width-p.width)/2;
            let rect=RECT{left:picture_left,top,right:picture_left+p.width,bottom:top+p.height};
            top=rect.bottom+ROW_GAP;
            Some(rect)
        } else {None};
        let stride = BUTTON_WIDTH + ROW_GAP;
        let row_width = BUTTON_WIDTH + 2 * stride;
        let (card_width, _) = rect_size(card);
        let tight_edge = 2;
        let tight_timer_gap = 2;
        let tight_timer_width = card_width - 2 * tight_edge - tight_timer_gap - 3 * BUTTON_WIDTH;
        // The compact footer recovers the same inline timer width as the legacy 106 px button row.
        let tight_inline = !full && tight_timer_width >= 160;
        let (timer_left, inline_timer_width) = if tight_inline { (card.left + tight_edge, tight_timer_width) }
            else { (left, content_width - row_width - PAD) };
        let inline_timer = !wide && inline_timer_width >= 160;
        let timer_width = if inline_timer { inline_timer_width } else { content_width };
        let timer_height = measure.height(&(labels.remaining)(DIALOG_BUDGET.as_secs()), timer_width)?
            .max(measure.height(&(labels.paused)(DIALOG_BUDGET.as_secs(), DIALOG_PAUSE_CAP.as_secs()), timer_width)?);
        let full_row = content_width >= row_width;
        // At the smallest legacy width there is room for all three buttons with a tighter gap.
        let tight_gap = ((card_width - 2 - 3 * BUTTON_WIDTH) / 2).clamp(0, ROW_GAP);
        let tight_row = !full && card_width >= 3 * BUTTON_WIDTH + 2;
        let split = !full_row && !tight_row;
        let timer_space = if inline_timer { 0 } else { timer_height + ROW_GAP };
        let button_space = if wide { CORNER_BUTTON_HEIGHT } else if split { 2 * BUTTON_HEIGHT + ROW_GAP } else { BUTTON_HEIGHT };
        let footer_height = (timer_space + button_space).max(timer_height);
        let end_space = margin + pad + footer_height + footer_pad;
        let body = if display.body.is_some() {
            let body_height = (max_height - top - end_space - ROW_GAP).min(FILE_BODY_HEIGHT);
            if body_height < FILE_BODY_MIN_HEIGHT { return Err(display_failure("display:body_height")); }
            let bounds = [left + 1, top, content_width - 2, body_height];
            top += body_height + ROW_GAP;
            Some(bounds)
        } else { None };
        top += footer_pad;
        client.bottom = top + footer_height + margin + pad;
        if client.bottom > max_height || [labels.deny, labels.approve, labels.pause, labels.resume].into_iter()
            .any(|label| !matches!(measure.line_size(label), Ok((w, h)) if w <= BUTTON_WIDTH - PAD && h < BUTTON_HEIGHT - 4))
        {
            return Err(display_failure("display:footer_fit"));
        }
        let natural_bottom = client.bottom;
        if band { client.bottom = client.bottom.max(BANDED_MIN_CLIENT_HEIGHT); }
        // The banded minimum can stretch the client. The corner footer follows the final card bottom, and
        // a file body takes the freed height so no gap opens above the footer.
        let stretch = if wide { client.bottom - natural_bottom } else { 0 };
        let body = body.map(|[left, top, w, h]| [left, top, w, h + stretch]);
        let corner_top = client.bottom - margin - pad - CORNER_BUTTON_HEIGHT;
        let button_top = top + timer_space;
        let buttons = if wide {
            [2, 1, 0].map(|offset| [right - CORNER_BUTTON_WIDTH - offset * (CORNER_BUTTON_WIDTH + CORNER_GAP),
                corner_top, CORNER_BUTTON_WIDTH, CORNER_BUTTON_HEIGHT])
        } else if split {
            [[right - BUTTON_WIDTH - stride, button_top, BUTTON_WIDTH, BUTTON_HEIGHT],
                [right - BUTTON_WIDTH, button_top, BUTTON_WIDTH, BUTTON_HEIGHT],
                [right - BUTTON_WIDTH, button_top + BUTTON_HEIGHT + ROW_GAP, BUTTON_WIDTH, BUTTON_HEIGHT]]
        } else {
            let (stride, end) = if tight_inline { (BUTTON_WIDTH, card.right - tight_edge) }
                else if full_row { (stride, right) } else { (BUTTON_WIDTH + tight_gap, card.right - 1) };
            [2, 1, 0].map(|offset| [end - BUTTON_WIDTH - offset * stride, button_top, BUTTON_WIDTH, BUTTON_HEIGHT])
        };
        let body_rect = body.map(|[left, top, w, h]| RECT { left, top, right: left + w, bottom: top + h });
        let card_cut = if !wide && (tight_inline || (!full_row && tight_row)) { COMPACT_CARD_CUT } else { CARD_CUT };
        let decoration = DecorationLayout { card: card_rect(client, band, margin), band: band.then(|| band_rect(client)),
            card_cut, header, body: body_rect, notices };
        let (timer_left, timer_top) = if wide { (left, corner_top - ROW_GAP - timer_height) } else { (timer_left, top) };
        Ok(WindowLayout { client, decoration, rows, body, picture, countdown: [timer_left, timer_top, timer_width, timer_height], buttons })
    }

    fn header_layout(&self, ui: &Measure, card: RECT, left: i32, right: i32, full: bool)
        -> Result<HeaderLayout, DialogError>
    {
        let words = self.theme().words;
        let (badge_width, badge_height) = ui.line_size(words.badge)?;
        let badge_width = badge_width + 2 * BADGE_PAD;
        if full {
            let fonts = &self.theme().fonts;
            // A decorative measurement failure selects the compact header using the mandatory UI font.
            let large = Measure::new(ui.window, fonts.handle(&fonts.heading))
                .map_err(|_| display_failure("display:measure_heading"))?;
            let small = Measure::new(ui.window, fonts.handle(&fonts.strip))
                .map_err(|_| display_failure("display:measure_strip"))?;
            let (strip_width, strip_height) = small.line_size(HEADER_STRIP)?;
            let (heading_width, heading_height) = large.line_size(words.heading)?;
            if strip_width + badge_width + 18 > right - left || heading_width > right - left {
                return Err(display_failure("display:heading_badge_full"));
            }
            let top = card.top + 9;
            let strip = RECT { left, top, right, bottom: top + (badge_height + 6).max(strip_height + 6).max(20) };
            let badge = RECT { left: right - badge_width - 4, top: strip.top + 2, right: right - 4, bottom: strip.bottom - 2 };
            let heading = RECT { left, top: strip.bottom + 4, right, bottom: strip.bottom + 6 + heading_height };
            Ok(HeaderLayout { heading, badge, strip: Some(strip) })
        } else {
            let (heading_width, heading_height) = ui.line_size(words.heading)?;
            if heading_width + badge_width + PAD > right - left { return Err(display_failure("display:heading_badge_compact")); }
            let bottom = PAD + heading_height.max(badge_height) + 2 * HEADER_PAD;
            let heading = RECT { left, top: PAD, right: right - badge_width - PAD, bottom };
            let badge = RECT { left: right - badge_width, top: PAD, right, bottom };
            Ok(HeaderLayout { heading, badge, strip: None })
        }
    }

    fn control(
        &self, class: *const u16, value: &str, style: u32, id: usize,
        [x, y, width, height]: [i32; 4], role: TextFace, step: &'static str,
    ) -> Result<HWND, DialogError> {
        let value = wide(value);
        // SAFETY: parent is the live UI-thread window; built-in class and value are terminated; id is a child identifier.
        let hwnd = unsafe { CreateWindowExW(0, class, value.as_ptr(), WS_CHILD | WS_VISIBLE | style,
            x, y, width, height, self.state.window.get(), id as _, self.class.module, null()) };
        if hwnd.is_null() {
            return Err(unavailable_win32(step));
        }
        // SAFETY: same-thread child control. Theme fonts remain valid until the window and its children are destroyed.
        let font = self.theme().fonts.get(role);
        unsafe { SendMessageW(hwnd, WM_SETFONT, font as WPARAM, 0) };
        Ok(hwnd)
    }

    fn read_only_body(&self, value: &str, bounds: [i32; 4]) -> Result<HWND, DialogError> {
        let style = WS_TABSTOP | WS_VSCROLL
            | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32;
        let hwnd = self.control(w!("EDIT"), "", style, FILE_BODY_ID, bounds, TextFace::Value, "create_control:body")?;
        let expected = wide(value);
        // SAFETY: SetWindowTextW copies the terminated text into this thread's hidden control.
        if unsafe { SetWindowTextW(hwnd, expected.as_ptr()) } == 0 {
            return Err(display_failure("display:body_write"));
        }
        // One extra unit lets the read also detect a longer-than-expected value.
        let mut installed = vec![0; expected.len() + 1];
        // SAFETY: the same-thread edit control is live and the UTF-16 buffer is writable for the stated capacity.
        let length = unsafe { GetWindowTextW(hwnd, installed.as_mut_ptr(), installed.len() as i32) };
        if length as usize + 1 != expected.len() || installed[..expected.len()] != expected {
            return Err(display_failure("display:body_readback"));
        }
        Ok(hwnd)
    }

    fn focus(&self, child: HWND) -> Result<(), DialogError> {
        // SAFETY: both calls operate on the current UI thread's queue and its own child control.
        let focused = unsafe { SetFocus(child); GetFocus() };
        if focused == child { Ok(()) } else { Err(unavailable("focus", 0)) }
    }

    fn reveal(&self) -> Result<(), DialogError> {
        let hwnd = self.state.window.get();
        if hwnd.is_null() {
            return Err(unavailable("show_missing_window", 0));
        }
        self.state.guard_approval(Instant::now());
        // SAFETY: this is the live top-level window owned by this thread, with all controls already built.
        let visible = unsafe { ShowWindow(hwnd, SW_SHOW); IsWindowVisible(hwnd) };
        let rect = observed_window_rect(hwnd);
        // SAFETY: read-only queries on the live HWND and a borrowed screen rectangle, when available.
        let (iconic, foreground, monitor_hit) = unsafe {
            (IsIconic(hwnd) != 0, GetForegroundWindow() == hwnd,
                rect.as_ref().is_some_and(|rect| !MonitorFromRect(rect, MONITOR_DEFAULTTONULL).is_null()))
        };
        write_diagnostic(StageDiagnostic::Revealed {
            visible: visible != 0, iconic, foreground, rect: rect.unwrap_or_default(), monitor_hit,
        });
        if visible == 0 {
            return Err(unavailable("show", 0));
        }
        self.focus(self.state.deny.get())?;
        self.state.visible.set(true);
        self.state.guard_approval(Instant::now());
        let flash = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32, hwnd, dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG, uCount: 0, dwTimeout: 0,
        };
        // SAFETY: FlashWindowEx reads a sized stack descriptor for this live window. MessageBeep takes a predefined event.
        unsafe { FlashWindowEx(&flash); MessageBeep(MB_ICONEXCLAMATION); }
        Ok(())
    }

    fn dispatch_one(&self) -> Result<bool, DialogError> {
        let mut message = MSG::default();
        // SAFETY: initialized writable MSG and only this UI thread's queue.
        if unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } == 0 {
            return Ok(false);
        }
        if message.message == WM_QUIT {
            return Err(unavailable("message_quit", 0));
        }
        if matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR) {
            match caption_route(message.message, message.wParam, message.lParam) {
                CaptionRoute::Close => { self.state.close(); return Ok(true); }
                CaptionRoute::Ignore => return Ok(true),
                _ => {}
            }
            match message.wParam {
                key if key == usize::from(VK_ESCAPE) || key == usize::from(VK_RETURN) => return Ok(true),
                key if key == usize::from(VK_TAB) => {
                    if message.message == WM_KEYDOWN {
                        // SAFETY: reads the focus for the current thread's own message queue.
                        let focus = unsafe { GetFocus() };
                        self.focus(self.tab_target(focus))?;
                    }
                    return Ok(true);
                }
                _ => {}
            }
        }
        if message.message == WM_LBUTTONDBLCLK
            && [DENY_ID, APPROVE_ID, PAUSE_ID].into_iter().any(|id| self.state.button(id) == message.hwnd)
        {
            // Push buttons handled the second down like a regular press. Owner-draw otherwise sends BN_DBLCLK.
            message.message = WM_LBUTTONDOWN;
        }
        // BN_CLICKED reports an unavailable origin. Mouse and Space releases can approve here;
        // assistive technology invoking the button through UI Automation cannot approve.
        let approve = self.state.approve.get();
        let origin = if is_approve_release(&message, approve) {
            let mut source = INPUT_MESSAGE_SOURCE::default();
            // SAFETY: source is writable and the calling thread retrieved this input message.
            (unsafe { GetCurrentInputMessageSource(&mut source) } != 0).then_some(source.originId)
        } else {
            None
        };
        // SAFETY: the initialized MSG was obtained from this thread's message queue.
        unsafe { TranslateMessage(&message); }
        {
            let _clear_approval = ClearApproveLatch(&self.state.approve_latch);
            self.state.approve_latch.set(is_hardware_approve_release(&message, approve, origin));
            // SAFETY: the initialized MSG was obtained from this thread's message queue.
            unsafe { DispatchMessageW(&message); }
        }
        Ok(true)
    }

    fn tab_target(&self, focus: HWND) -> HWND {
        let deny = self.state.deny.get();
        let approve = if self.state.approve_guard_until.get().is_none() && self.state.picture_ready() { self.state.approve.get() } else { null_mut() };
        let controls = [deny, self.body, approve, self.state.pause.get()];
        // SAFETY: GetKeyState reads the Shift state for this UI thread's queue.
        let backwards = unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
        let Some(index) = controls.iter().position(|&handle| handle == focus && !handle.is_null()) else { return deny };
        let step = if backwards { controls.len() - 1 } else { 1 };
        (1..controls.len()).map(|offset| controls[(index + offset * step) % controls.len()])
            .find(|handle| !handle.is_null()).unwrap_or(deny)
    }
}

fn is_hardware_approve_release(
    message: &MSG,
    approve: HWND,
    origin: Option<INPUT_MESSAGE_ORIGIN_ID>,
) -> bool {
    origin == Some(IMO_HARDWARE) && is_approve_release(message, approve)
}

fn is_approve_release(message: &MSG, approve: HWND) -> bool {
    !approve.is_null() && message.hwnd == approve
        && (message.message == WM_LBUTTONUP
            || (message.message == WM_KEYUP && message.wParam == usize::from(VK_SPACE)))
}

struct ClearApproveLatch<'a>(&'a Cell<bool>);

impl Drop for ClearApproveLatch<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.state.visible.set(false);
        self.state.release_close_press();
        let hwnd = self.state.window.get();
        if !hwnd.is_null() {
            // SAFETY: the same UI thread owns and destroys this window and its child controls.
            unsafe { KillTimer(hwnd, REVIEW_TIMER_ID); DestroyWindow(hwnd); }
        }
        STATE.with(|entry| {
            let mut entry = entry.borrow_mut();
            if entry.as_ref().is_some_and(|saved| Rc::ptr_eq(saved, &self.state)) {
                *entry = None;
            }
        });
    }
}

fn set_text(hwnd: HWND, text: &str, step: &'static str) -> Result<(), DialogError> {
    let text = wide(text);
    // SAFETY: this thread owns the live window or control and the UTF-16 text is terminated.
    if unsafe { SetWindowTextW(hwnd, text.as_ptr()) } != 0 { Ok(()) } else { Err(unavailable_win32(step)) }
}

struct Measure {
    window: HWND,
    dc: HDC,
    previous_font: HGDIOBJ,
}

impl Measure {
    fn new(window: HWND, font: HGDIOBJ) -> Result<Self, DialogError> {
        // SAFETY: borrow the live UI-thread window's device context.
        let dc = unsafe { GetDC(window) };
        if dc.is_null() {
            return Err(unavailable("get_dc", 0));
        }
        // SAFETY: both the stock font and the borrowed context are live.
        let previous_font = unsafe { SelectObject(dc, font) };
        if previous_font.is_null() || previous_font as isize == -1 {
            // SAFETY: release the device context just acquired for this window.
            unsafe { ReleaseDC(window, dc) };
            return Err(unavailable("select_font", 0));
        }
        Ok(Self { window, dc, previous_font })
    }

    fn optional(window: HWND, font: HGDIOBJ) -> Option<Self> {
        let previous = REVIEW_DIAGNOSTIC.get();
        Self::new(window, font).inspect_err(|_| REVIEW_DIAGNOSTIC.set(previous)).ok()
    }

    fn height(&self, text: &str, width: i32) -> Result<i32, DialogError> {
        self.wrapped_height(text, width, 0)
    }

    fn value_height(&self, text: &str, width: i32) -> Result<i32, DialogError> {
        // Pair with SS_EDITCONTROL on the value control so the same text wraps while drawing.
        self.wrapped_height(text, width, DT_EDITCONTROL)
    }

    fn wrapped_height(&self, text: &str, width: i32, flags: u32) -> Result<i32, DialogError> {
        let mut rect = RECT { left: 0, top: 0, right: width, bottom: 0 };
        let text = wide(if text.is_empty() { " " } else { text });
        // SAFETY: measured without drawing or modifying the terminated text; the RECT is writable.
        let height = unsafe { DrawTextW(self.dc, text.as_ptr(), -1, &mut rect, DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | flags) };
        if height <= 0 || rect.right > width {
            return Err(display_failure("display:measure_height"));
        }
        Ok(height + 2)
    }

    fn line_size(&self, text: &str) -> Result<(i32, i32), DialogError> {
        let mut rect = RECT::default();
        let text = wide(text);
        // SAFETY: the assigned font is selected, text is terminated, and the output rectangle is writable.
        let height = unsafe { DrawTextW(self.dc, text.as_ptr(), -1, &mut rect, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX) };
        if height <= 0 || rect.right <= 0 { Err(display_failure("display:measure_line")) } else { Ok((rect.right, height)) }
    }
}

impl Drop for Measure {
    fn drop(&mut self) {
        // SAFETY: restore the previous borrowed font before releasing this window's matching borrowed context.
        unsafe { SelectObject(self.dc, self.previous_font); ReleaseDC(self.window, self.dc); }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
#[path = "dialog_tests.rs"]
mod tests;
