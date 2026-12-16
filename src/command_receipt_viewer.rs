// Isolated, read-only Win32 result viewer. No production entry is registered.
// The opt-in trial uses one synthetic receipt in memory or a pinned fixture.
// No request ID argument; no result enters stdout/stderr/clipboard.
use super::*;
use crate::{
    broker_link::OwnerEvidence,
    windows_broker_identity::{local_owner_evidence, process_elevated},
    windows_broker_pipe::broker_pipe_present,
};
use std::{cell::Cell, mem::size_of_val, ptr::{null, null_mut}, time::{SystemTime, UNIX_EPOCH}};
use windows_sys::{w, Win32::{
    Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{BeginPaint, COLOR_WINDOW, EndPaint, InvalidateRect, PAINTSTRUCT, TextOutW, UpdateWindow},
    System::{
        Console::{GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        JobObjects::IsProcessInJob,
        LibraryLoader::GetModuleHandleW,
        RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSGetActiveConsoleSessionId,
            WTSRegisterSessionNotification, WTSUnRegisterSessionNotification},
        StationsAndDesktops::{CloseDesktop, DESKTOP_READOBJECTS, GetProcessWindowStation,
            GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME},
        Threading::{GetCurrentProcess, GetCurrentThreadId},
    },
    UI::{
        Controls::EM_SETLIMITTEXT,
        Input::{GetCurrentInputMessageSource, IMO_HARDWARE, INPUT_MESSAGE_SOURCE,
            KeyboardAndMouse::{GetFocus, SetFocus, VK_F8}},
        WindowsAndMessaging::{CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
            GetForegroundWindow, GetMessageW, GetSystemMetrics,
            GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowTextW,
            IsWindow, IsWindowVisible, MSG, RegisterClassW, SendMessageW,
            SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, TranslateMessage,
            UnregisterClassW, CW_USEDEFAULT, ES_AUTOHSCROLL,
            GWLP_USERDATA, SM_REMOTESESSION, SW_SHOW, WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE,
            WM_ACTIVATE, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_ENTERMENULOOP,
            WM_ENTERSIZEMOVE, WM_KEYUP, WM_PAINT, WM_PRINT,
            WM_PRINTCLIENT, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_BORDER, WS_CAPTION,
            WS_CHILD, WS_EX_TOOLWINDOW, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE},
    },
}};

const CLASS: windows_sys::core::PCWSTR = w!("SoraCommanderPrivateReceiptWindow");
const WM_CHECK: usize = 1;

#[derive(Debug, PartialEq, Eq)]
enum ViewerError { Unavailable }

struct State {
    value: Cell<Option<DisplayReceipt>>,
    closed: Cell<bool>,
}

fn output_is_local_console() -> bool {
    [STD_INPUT_HANDLE,STD_OUTPUT_HANDLE,STD_ERROR_HANDLE].into_iter().all(|id| {
        let mut mode=0;
        unsafe { GetConsoleMode(GetStdHandle(id),&mut mode) != 0 }
    })
}

fn outside_job() -> bool {
    let mut in_job=0;
    unsafe { IsProcessInJob(GetCurrentProcess(),null_mut(),&mut in_job)!=0 && in_job==0 }
}

fn named_object(object: HANDLE, expected: &str) -> bool {
    if object.is_null() { return false; }
    let mut name=[0u16;64];
    let mut needed=0;
    let ok=unsafe { GetUserObjectInformationW(object,UOI_NAME,name.as_mut_ptr().cast(),
        size_of_val(&name) as u32,&mut needed) };
    let n=needed as usize / 2;
    ok!=0 && needed%2==0 && (2..=name.len()).contains(&n) && name[n-1]==0
        && String::from_utf16(&name[..n-1]).is_ok_and(|name| name.eq_ignore_ascii_case(expected))
}

fn physical_desktop(owner: &OwnerEvidence) -> bool {
    unsafe {
        if GetSystemMetrics(SM_REMOTESESSION) != 0 || WTSGetActiveConsoleSessionId() != owner.session
            || !named_object(GetProcessWindowStation(),"WinSta0")
            || !named_object(GetThreadDesktop(GetCurrentThreadId()),"Default")
        { return false; }
        let desktop=OpenInputDesktop(0,0,DESKTOP_READOBJECTS);
        if desktop.is_null() { return false; }
        let expected=named_object(desktop,"Default");
        CloseDesktop(desktop);
        expected
    }
}

fn capture_excluded(hwnd: HWND) -> bool {
    let mut affinity=0;
    unsafe { GetWindowDisplayAffinity(hwnd,&mut affinity) != 0 && affinity==WDA_EXCLUDEFROMCAPTURE }
}

fn presence(hwnd: HWND) -> Option<Presence> {
    let owner=local_owner_evidence().ok()?;
    let local=physical_desktop(&owner);
    let broker_present=broker_pipe_present(&owner.pipe_name()).ok()?;
    Some(Presence {
        owner, local_interactive_desktop:Some(local), elevated:Some(process_elevated().ok()?),
        broker_present:Some(broker_present), viewer_foreground:Some(unsafe {
            IsWindowVisible(hwnd)!=0 && GetForegroundWindow()==hwnd
        }), capture_excluded:Some(capture_excluded(hwnd)),
        private_output_only:Some(output_is_local_console()), outside_job:Some(outside_job()),
    })
}

fn gesture(message: &MSG, edit: HWND, hardware: bool) -> bool {
    hardware && !edit.is_null() && message.hwnd==edit && message.message==WM_KEYUP
        && message.wParam==usize::from(VK_F8)
}

fn id_from_edit(edit: HWND) -> Option<String> {
    // Space for 33 chars plus NUL: 33 chars cannot be truncated into a valid ID.
    let mut text=[0u16;34];
    let n=unsafe { GetWindowTextW(edit,text.as_mut_ptr(),text.len() as i32) };
    if n!=32 { return None; }
    let id=String::from_utf16(&text[..32]).ok()?;
    valid_id(&id).then_some(id)
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Completed=>"COMPLETED", Outcome::Failed=>"FAILED",
        Outcome::OutputLimit=>"OUTPUT_LIMIT", Outcome::Timeout=>"TIMEOUT",
        Outcome::Cancelled=>"CANCELLED", Outcome::OutputIncomplete=>"OUTPUT_INCOMPLETE",
        Outcome::Denied=>"DENIED", Outcome::ReviewExpired=>"REVIEW_EXPIRED",
        Outcome::ReviewClosed=>"REVIEW_CLOSED", Outcome::NotStarted=>"NOT_STARTED",
        Outcome::OutcomeUnknown=>"OUTCOME_UNKNOWN",
    }
}

fn display_line(value: DisplayReceipt) -> String {
    match value {
        DisplayReceipt::Hold=>"HOLD（未確認）".into(),
        DisplayReceipt::Result(Lookup::Found{outcome,observed_at_utc}) =>
            format!("{} (UTC Unix seconds: {observed_at_utc})",outcome_name(outcome)),
        DisplayReceipt::Result(Lookup::NotFound)=>"NOT_FOUND (does not prove that it did not run)".into(),
    }
}

unsafe fn draw(hwnd: HWND, state: &State) {
    let mut paint=PAINTSTRUCT::default();
    // Only own paint uses the result; never pass it to a text control or window title.
    let dc=unsafe { BeginPaint(hwnd,&mut paint) };
    if dc.is_null() { return; }
    let hint:Vec<u16>="Enter the original 32-character request ID, then press F8.".encode_utf16().collect();
    unsafe { TextOutW(dc,12,12,hint.as_ptr(),hint.len() as i32); }
    if unsafe { GetForegroundWindow()==hwnd } && capture_excluded(hwnd) {
        if let Some(value)=state.value.get() {
            let line:Vec<u16>=display_line(value).encode_utf16().collect();
            unsafe { TextOutW(dc,12,84,line.as_ptr(),line.len() as i32); }
        }
    }
    unsafe { EndPaint(hwnd,&paint); }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Interprocess print requests must not reach the custom painter.
    if matches!(message,WM_PRINT|WM_PRINTCLIENT) { return 0; }
    let raw=unsafe { GetWindowLongPtrW(hwnd,GWLP_USERDATA) } as *const State;
    if let Some(state)=unsafe { raw.as_ref() } {
        match message {
            WM_PAINT => { unsafe { draw(hwnd,state); } return 0; }
            WM_ACTIVATE if (w as u16)==WA_INACTIVE as u16 => {
                state.value.set(None);
                unsafe { InvalidateRect(hwnd,null(),1); }
            }
            // Native modal loops can pause the outer message loop and timer checks.
            WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
                state.value.set(None);
                unsafe { InvalidateRect(hwnd,null(),1); UpdateWindow(hwnd); }
            }
            WM_ENDSESSION | WM_WTSSESSION_CHANGE => {
                state.value.set(None);
                state.closed.set(true);
                return 0;
            }
            WM_DESTROY => {
                state.value.set(None);
                state.closed.set(true);
            }
            WM_CLOSE => {
                state.value.set(None);
                state.closed.set(true);
                return 0;
            }
            _=>{}
        }
    }
    unsafe { DefWindowProcW(hwnd,message,w,l) }
}

fn unix_now() -> Result<u64,StoreError> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|_|Hold::InvalidClock)?.as_secs())
}

fn run(path: &Path) -> Result<(),ViewerError> {
    run_private(w!("Sora Commander - Local Receipt"),|lease,id| {
        recover(&NativeSnapshot::open(path,lease)?,id,unix_now()?)
    })
}

// Neither trial accepts an external path, ID, status or timestamp.
#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
const TRIAL_ID: &str = "0123456789abcdef0123456789abcdef";

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
fn trial_lookup(id: &str, now: u64) -> Result<Lookup,StoreError> {
    let mut one=Receipts::default();
    one.record(Receipt::new(TRIAL_ID,Outcome::Completed,now)?,now)?;
    let bytes=one.to_bytes(now)?;
    Ok(Receipts::from_bytes(&bytes,now)?.lookup(id,now)?)
}

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
const FIXTURE_TIME: u64 = 1_797_321_600; // Fixed synthetic clock; never a real observation.

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
fn trial_parent() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("receipt-viewer-persistence-trial-v1")
}

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
fn fixture_receipt() -> Result<Receipt,Hold> {
    Receipt::new(TRIAL_ID,Outcome::Completed,FIXTURE_TIME)
}

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
fn fixture_bytes() -> Result<Vec<u8>,Hold> {
    let mut one=Receipts::default();
    one.record(fixture_receipt()?,FIXTURE_TIME)?;
    one.to_bytes(FIXTURE_TIME)
}

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
fn checked_trial_lookup(store: &impl Snapshot,id: &str) -> Result<Lookup,StoreError> {
    if !valid_id(id) { return Err(Hold::InvalidId.into()); }
    // Reject every snapshot other than the exact fake receipt. No fallback to
    // an in-memory result, a real path, or a second read when it is missing.
    let bytes=store.read_published()?.ok_or(Hold::InvalidFormat)?;
    if bytes!=fixture_bytes()? { return Err(Hold::InvalidFormat.into()); }
    Ok(Receipts::from_bytes(&bytes,FIXTURE_TIME)?.lookup(id,FIXTURE_TIME)?)
}

#[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
pub(super) fn run_trial(persisted: bool) -> bool {
    if persisted {
        return run_private(w!("Sora Commander - SYNTHETIC receipt restart"),|lease,id| {
            let path=crate::owner_storage::owner_storage_path(&trial_parent());
            checked_trial_lookup(&NativeSnapshot::open(&path,lease)?,id)
        }).is_ok();
    }
    // Freeze the observation instant for this process, not on each F8.
    let now=unix_now();
    run_private(w!("Sora Commander - SYNTHETIC receipt trial"),|_,id| {
        trial_lookup(id,*now.as_ref().map_err(|_|Hold::InvalidClock)?)
    }).is_ok()
}

fn run_private(title: windows_sys::core::PCWSTR,
    lookup: impl Fn(&OwnerLease,&str) -> Result<Lookup,StoreError>,
) -> Result<(),ViewerError> {
    let owner=local_owner_evidence().map_err(|_|ViewerError::Unavailable)?;
    if !owner.eligible() || !physical_desktop(&owner) || !output_is_local_console()
        || process_elevated().ok()!=Some(false) || !outside_job()
    { return Err(ViewerError::Unavailable); }
    let _broker_lease=OwnerLease::acquire(&owner).map_err(|_|ViewerError::Unavailable)?;
    let receipts_lease=OwnerLease::acquire_command_receipts(&owner).map_err(|_|ViewerError::Unavailable)?;
    if broker_pipe_present(&owner.pipe_name()).ok()!=Some(false) {
        return Err(ViewerError::Unavailable);
    }
    // Nothing opens the storage path until the reveal message passes the gate.
    let state=Box::new(State{value:Cell::new(None),closed:Cell::new(false)});
    // The class and both windows belong to this UI thread. The HWND holds a
    // borrowed pointer removed synchronously before the box is dropped.
    unsafe {
        let module=GetModuleHandleW(null());
        if module.is_null() {return Err(ViewerError::Unavailable);}
        let class=WNDCLASSW { lpfnWndProc:Some(window_proc),hInstance:module,
            lpszClassName:CLASS,hbrBackground:(COLOR_WINDOW as usize+1) as _,..Default::default() };
        if RegisterClassW(&class)==0 {return Err(ViewerError::Unavailable);}
        let hwnd=CreateWindowExW(WS_EX_TOOLWINDOW,CLASS,title,
            WS_CAPTION|WS_SYSMENU,CW_USEDEFAULT,CW_USEDEFAULT,570,165,
            null_mut(),null_mut(),module,null());
        let mut registered=false;
        let result=(|| {
            if hwnd.is_null() { return Err(ViewerError::Unavailable); }
            let state_ptr=(&*state as *const State) as isize;
            SetWindowLongPtrW(hwnd,GWLP_USERDATA,state_ptr);
            if GetWindowLongPtrW(hwnd,GWLP_USERDATA)!=state_ptr {return Err(ViewerError::Unavailable);}
            registered=WTSRegisterSessionNotification(hwnd,NOTIFY_FOR_THIS_SESSION)!=0;
            if !registered || SetWindowDisplayAffinity(hwnd,WDA_EXCLUDEFROMCAPTURE)==0
                || !capture_excluded(hwnd) || SetTimer(hwnd,WM_CHECK,150,None)==0
            { return Err(ViewerError::Unavailable); }
            let edit=CreateWindowExW(0,w!("EDIT"),w!(""),WS_CHILD|WS_VISIBLE|WS_BORDER|WS_TABSTOP|ES_AUTOHSCROLL as u32,
                12,40,525,26,hwnd,null_mut(),module,null());
            if edit.is_null() { return Err(ViewerError::Unavailable); }
            SendMessageW(edit,EM_SETLIMITTEXT,33,0);
            ShowWindow(hwnd,SW_SHOW);
            SetFocus(edit);
            while !state.closed.get() && IsWindow(hwnd)!=0 {
                let mut msg=MSG::default();
                let result=GetMessageW(&mut msg,null_mut(),0,0);
                if result<0 { return Err(ViewerError::Unavailable); }
                if result==0 { break; }
                if msg.hwnd==hwnd && msg.message==WM_TIMER && msg.wParam==WM_CHECK {
                    if state.value.get().is_some() && !presence(hwnd).is_some_and(|p|p.eligible(&owner)) {
                        state.value.set(None);
                        state.closed.set(true);
                    }
                    continue;
                }
                if gesture(&msg,edit,true) {
                    let mut source=INPUT_MESSAGE_SOURCE::default();
                    let hardware=GetCurrentInputMessageSource(&mut source)!=0 && source.originId==IMO_HARDWARE;
                    if gesture(&msg,edit,hardware) && GetFocus()==edit {
                        state.value.set(None);
                        if let Some(id)=id_from_edit(edit) {
                            reveal_to_viewer(&owner,&id,InputOrigin::Hardware,|| presence(hwnd),|id| lookup(&receipts_lease,id),|value|state.value.set(Some(value)));
                        }
                        InvalidateRect(hwnd,null(),1);
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            Ok(())
        })();
        if !hwnd.is_null() && IsWindow(hwnd)!=0 {
            if registered { WTSUnRegisterSessionNotification(hwnd); }
            SetWindowLongPtrW(hwnd,GWLP_USERDATA,0);
            DestroyWindow(hwnd);
        }
        UnregisterClassW(CLASS,module);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    #[ignore = "creates and destroys one hidden synthetic Win32 viewer; no files or live input"]
    fn command_receipts_native_viewer_hidden_window_rejects_print_and_clears_on_lock() {
        let state=Box::new(State{value:Cell::new(Some(DisplayReceipt::Result(Lookup::NotFound))),closed:Cell::new(false)});
        // This window is never shown and the test never enables a reveal.
        unsafe {
            let module=GetModuleHandleW(null());
            assert!(!module.is_null());
            let class=WNDCLASSW{lpfnWndProc:Some(window_proc),hInstance:module,
                lpszClassName:CLASS,..Default::default()};
            assert_ne!(RegisterClassW(&class),0);
            let hwnd=CreateWindowExW(WS_EX_TOOLWINDOW,CLASS,w!("Receipt test"),WS_CAPTION,
                0,0,80,80,null_mut(),null_mut(),module,null());
            assert!(!hwnd.is_null());
            assert_eq!(IsWindowVisible(hwnd),0);
            SetWindowLongPtrW(hwnd,GWLP_USERDATA,(&*state as *const State) as isize);
            assert_eq!(SendMessageW(hwnd,WM_PRINT,0,0),0);
            assert_eq!(SendMessageW(hwnd,WM_PRINTCLIENT,0,0),0);
            assert_eq!(state.value.get(),Some(DisplayReceipt::Result(Lookup::NotFound)));
            SendMessageW(hwnd,WM_ENTERSIZEMOVE,0,0);
            assert_eq!(state.value.get(),None);
            state.value.set(Some(DisplayReceipt::Hold));
            SendMessageW(hwnd,WM_WTSSESSION_CHANGE,0,0);
            assert!(state.closed.get());
            assert_eq!(state.value.get(),None);
            SetWindowLongPtrW(hwnd,GWLP_USERDATA,0);
            assert_ne!(DestroyWindow(hwnd),0);
            assert_ne!(UnregisterClassW(CLASS,module),0);
        }
    }

    #[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
    #[test]
    fn command_receipts_trial_only_returns_one_synthetic_receipt() {
        let now=1_795_000_000;
        assert_eq!(trial_lookup(TRIAL_ID,now),Ok(Lookup::Found{
            outcome:Outcome::Completed,observed_at_utc:now}));
        assert_eq!(trial_lookup("ffffffffffffffffffffffffffffffff",now),Ok(Lookup::NotFound));
        assert!(trial_lookup("bad",now).is_err());
    }

    #[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
    #[test]
    fn command_receipts_trial_rejects_missing_malformed_or_substituted_snapshot() {
        struct Fixture(Option<Vec<u8>>);
        impl Snapshot for Fixture {
            fn read_published(&self) -> Result<Option<Vec<u8>>,StoreError> { Ok(self.0.clone()) }
            fn publish(&mut self,_:&[u8]) -> Result<(),StoreError> { panic!("read only") }
        }
        let good=Fixture(Some(fixture_bytes().unwrap()));
        assert_eq!(checked_trial_lookup(&good,TRIAL_ID),Ok(Lookup::Found{
            outcome:Outcome::Completed,observed_at_utc:FIXTURE_TIME}));
        assert_eq!(checked_trial_lookup(&good,"ffffffffffffffffffffffffffffffff"),Ok(Lookup::NotFound));
        let mut other=Receipts::default();
        other.record(Receipt::new(TRIAL_ID,Outcome::Failed,FIXTURE_TIME).unwrap(),FIXTURE_TIME).unwrap();
        for bytes in [None,Some(b"{".to_vec()),Some(other.to_bytes(FIXTURE_TIME).unwrap())] {
            assert_eq!(checked_trial_lookup(&Fixture(bytes),TRIAL_ID),Err(Hold::InvalidFormat.into()));
        }
    }

    // This prepare/verify tool exists only in the test executable with the
    // explicit feature, explicit ignored-test filter and an explicit action.
    #[cfg(all(feature = "receipt-viewer-trial", debug_assertions))]
    #[test]
    #[ignore = "opt-in synthetic fixture preparation; never launches the viewer"]
    fn command_receipts_prepare_or_verify_persisted_trial_fixture() {
        use crate::owner_storage::{ensure_owner_storage,owner_storage_path};
        let Some(action)=std::env::var_os("SORA_SYNTHETIC_RECEIPT_FIXTURE_ACTION") else {
            eprintln!("SKIP: no explicit synthetic fixture action");
            return;
        };
        let parent=trial_parent();
        let lease=OwnerLease::acquire_synthetic(r"Local\SoraCommanderSyntheticReceiptFixtureV1").unwrap();
        if action=="prepare" {
            let path=ensure_owner_storage(&parent).unwrap();
            let mut store=NativeSnapshot::open(&path,&lease).unwrap();
            if store.read_published().unwrap().is_none() {
                let (tx,rx)=queue();
                assert_eq!(offer(&tx,fixture_receipt().unwrap()),Offer::Queued);
                assert_eq!(drain(&mut store,&rx,FIXTURE_TIME),Ok(1));
            }
        } else {
            assert_eq!(action,"verify");
        }
        let store=NativeSnapshot::open(&owner_storage_path(&parent),&lease).unwrap();
        assert_eq!(checked_trial_lookup(&store,TRIAL_ID),Ok(Lookup::Found{
            outcome:Outcome::Completed,observed_at_utc:FIXTURE_TIME}));
    }

    #[test]
    fn command_receipts_native_viewer_requires_exact_gesture_and_never_formats_id() {
        let edit=1usize as HWND;
        let valid=MSG{hwnd:edit,message:WM_KEYUP,wParam:usize::from(VK_F8),..Default::default()};
        assert!(gesture(&valid,edit,true));
        assert!(!gesture(&valid,edit,false));
        assert!(!gesture(&valid,2usize as HWND,true));
        let wrong=MSG{wParam:13,..valid};
        assert!(!gesture(&wrong,edit,true));
        assert_eq!(display_line(DisplayReceipt::Result(Lookup::Found{outcome:Outcome::OutcomeUnknown,observed_at_utc:7})),
            "OUTCOME_UNKNOWN (UTC Unix seconds: 7)");
        assert_eq!(display_line(DisplayReceipt::Result(Lookup::NotFound)),"NOT_FOUND (does not prove that it did not run)");
        assert_eq!(display_line(DisplayReceipt::Hold),"HOLD（未確認）");
    }
}
