//! The only Win32/UI Automation boundary of window_action.
use super::*;
use crate::screen_capture::{Bitmap, CaptureBackend, Native};
use std::{
    ffi::c_void,
    os::windows::io::OwnedHandle,
    ptr::{NonNull, null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, POINT, RECT, SysAllocStringLen, SysFreeString, VARIANT_FALSE, VARIANT_TRUE},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
            Variant::{VARIANT, VT_BOOL, VariantClear},
        },
        UI::{
            Accessibility::{
                CUIAutomation8, UIA_IsInvokePatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId, UIA_IsScrollItemPatternAvailablePropertyId,
                UIA_IsValuePatternAvailablePropertyId, UIA_InvokePatternId, UIA_ScrollItemPatternId,
                UIA_ValueIsReadOnlyPropertyId, UIA_ValuePatternId,
            },
            HiDpi::{DPI_AWARENESS_CONTEXT, GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetForegroundWindow, GetLastActivePopup, HTCLIENT,
                SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetForegroundWindow, WM_NCHITTEST, WindowFromPoint,
            },
        },
    },
    core::{BSTR, GUID, HRESULT},
};

const AUTOMATION2: GUID = GUID::from_u128(0x34723aff_0c9d_49d0_9896_7ab52df8cd8a);
const INVOKE: GUID = GUID::from_u128(0xfb377fbe_8ea6_46d5_9c73_6499642d3059);
const VALUE: GUID = GUID::from_u128(0xa94cd8b1_0844_4cd6_9d2d_640537ab39e9);
const SCROLL_ITEM: GUID = GUID::from_u128(0xb488300f_d015_4f19_9c29_bb595e3645ef);

type Raw = *mut c_void;
type NoArgument = unsafe extern "system" fn(Raw) -> HRESULT;
type TextArgument = unsafe extern "system" fn(Raw, *const u16) -> HRESULT;

struct Interface(NonNull<c_void>);
impl Interface {
    fn raw(&self) -> Raw { self.0.as_ptr() }

    // All callers use the named interface's SDK slot and ABI below.
    unsafe fn slot(&self, index: usize) -> *const c_void {
        unsafe { *(*self.raw().cast::<*const *const c_void>()).add(index) }
    }

    fn out(f: impl FnOnce(*mut Raw) -> HRESULT, reason: Reason) -> Result<Self,Reason> {
        let mut raw = null_mut();
        check(f(&mut raw),reason)?;
        NonNull::new(raw).map(Self).ok_or(reason)
    }

    fn query(&self, iid: &GUID, end: Instant) -> Result<Self,Reason> {
        time_left(end)?;
        let f = method!(self, 0, (Raw, *const GUID, *mut Raw) -> HRESULT);
        Self::out(|out| unsafe { f(self.raw(),iid,out) },Reason::NotSupported)
    }
}

macro_rules! com_method {
    ($this:expr, $slot:expr, ($($ty:ty),*) -> $out:ty) => {{
        // SAFETY: fixed interface slot and signature from UIAutomationClient.h.
        unsafe { std::mem::transmute::<*const c_void,unsafe extern "system" fn($($ty),*) -> $out>(
            $this.slot($slot)
        ) }
    }};
}
use com_method as method;

impl Drop for Interface {
    fn drop(&mut self) {
        let release = method!(self, 2, (Raw) -> u32);
        // SAFETY: this wrapper owns exactly one reference in the current apartment.
        unsafe { release(self.raw()); }
    }
}

struct Apartment;
impl Apartment {
    fn new(end: Instant) -> Result<Self,Reason> {
        time_left(end)?;
        // SAFETY: current thread only; both S_OK and S_FALSE require balancing.
        check(unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) },Reason::Unavailable)?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) { unsafe { CoUninitialize(); } }
}

struct Dpi(DPI_AWARENESS_CONTEXT);
impl Drop for Dpi {
    fn drop(&mut self) { unsafe { SetThreadDpiAwarenessContext(self.0); } }
}

struct Variant(VARIANT);
impl Drop for Variant {
    fn drop(&mut self) { unsafe { VariantClear(&mut self.0); } }
}

struct Text(BSTR);
impl Text {
    fn new(text: &str, end: Instant) -> Result<Self,Reason> {
        time_left(end)?;
        let utf16: Vec<_> = text.encode_utf16().collect();
        let len = u32::try_from(utf16.len()).map_err(|_| Reason::TextRefused)?;
        // SAFETY: valid for len UTF-16 units; allocation owns its copy and terminator.
        let buf = unsafe { SysAllocStringLen(utf16.as_ptr(),len) };
        if buf.is_null() { Err(Reason::Unavailable) } else { Ok(Self(buf)) }
    }
}
impl Drop for Text {
    fn drop(&mut self) { unsafe { SysFreeString(self.0); } }
}

pub(super) struct Context {
    automation: Interface, // Release before CoUninitialize (fields drop in order).
    _apartment: Apartment,
    _dpi: Dpi,
}

pub(super) struct Element(Interface);

enum Call {
    NoArgument(NoArgument),
    Text(TextArgument,Text),
}
pub(super) struct Ready {
    pattern: Interface,
    call: Call,
}

impl Ready {
    fn send(self) -> bool {
        // SAFETY: the function and interface were chosen together, with arguments
        // already prepared in the same apartment. Exactly one provider method.
        unsafe {
            match &self.call {
                Call::NoArgument(f) => f(self.pattern.raw()) >= 0,
                Call::Text(f, text) => f(self.pattern.raw(),text.0) >= 0,
            }
        }
    }
}

fn check(hr: HRESULT, reason: Reason) -> Result<(),Reason> {
    if hr >= 0 { Ok(()) } else { Err(reason) }
}
fn time_left(end: Instant) -> Result<Duration,Reason> {
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() { Err(Reason::Timeout) } else { Ok(left) }
}
fn point(p: Point) -> POINT { POINT {x:p[0],y:p[1]} }

impl Context {
    fn new(end: Instant) -> Result<Self,Reason> {
        time_left(end)?;
        let dpi = Dpi(unsafe { GetThreadDpiAwarenessContext() });
        if dpi.0.is_null() { return Err(Reason::Unavailable); }
        time_left(end)?;
        Native.prepare().map_err(capture_reason)?;
        let apartment = Apartment::new(end)?;
        time_left(end)?;
        let automation = Interface::out(|out| unsafe {
            CoCreateInstance(&CUIAutomation8,null_mut(),CLSCTX_INPROC_SERVER,&AUTOMATION2,out)
        },Reason::Unavailable)?;
        time_left(end)?;
        let auto_focus = method!(automation, 59, (Raw, i32) -> HRESULT);
        check(unsafe { auto_focus(automation.raw(),0) },Reason::Unavailable)?;
        time_left(end)?;
        let connection = method!(automation, 61, (Raw, u32) -> HRESULT);
        check(unsafe { connection(automation.raw(),2_000) },Reason::Unavailable)?;
        time_left(end)?;
        let transaction = method!(automation, 63, (Raw, u32) -> HRESULT);
        check(unsafe { transaction(automation.raw(),4_000) },Reason::Unavailable)?;
        Ok(Self { automation, _apartment:apartment, _dpi:dpi })
    }

    fn root(&self, hwnd: usize, end: Instant) -> Result<Element,Reason> {
        time_left(end)?;
        let auto = &self.automation;
        let f = method!(auto, 6, (Raw, HWND, *mut Raw) -> HRESULT);
        Interface::out(|out| unsafe {f(auto.raw(),hwnd as HWND,out)},Reason::Unavailable).map(Element)
    }

    fn descendants(&self, hwnd: usize, end: Instant) -> Result<(Interface,usize),Reason> {
        let root = self.root(hwnd,end)?;
        let auto = &self.automation;
        time_left(end)?;
        let view = method!(auto, 18, (Raw, *mut Raw) -> HRESULT);
        let condition = Interface::out(|out| unsafe {view(auto.raw(),out)},Reason::Unavailable)?;
        time_left(end)?;
        let find = method!(root.0, 6, (Raw, i32, Raw, *mut Raw) -> HRESULT);
        let array = Interface::out(|out| unsafe {find(root.0.raw(),4,condition.raw(),out)},Reason::Unavailable)?;
        time_left(end)?;
        let length = method!(array, 3, (Raw, *mut i32) -> HRESULT);
        let mut n = 0;
        check(unsafe {length(array.raw(),&mut n)},Reason::Unavailable)?;
        let n = usize::try_from(n).map_err(|_| Reason::Unavailable)?;
        Ok((array,n))
    }

    fn nth(array: &Interface, i: usize, end: Instant) -> Result<Element,Reason> {
        time_left(end)?;
        let n = i32::try_from(i).map_err(|_| Reason::Unavailable)?;
        let get = method!(array, 4, (Raw, i32, *mut Raw) -> HRESULT);
        Interface::out(|out| unsafe {get(array.raw(),n,out)},Reason::Unavailable).map(Element)
    }
}

impl Element {
    fn boolean(&self, property: i32, end: Instant) -> Result<Option<bool>,Reason> {
        time_left(end)?;
        let f = method!(self.0, 11, (Raw, i32, i32, *mut VARIANT) -> HRESULT);
        let mut v = Variant(VARIANT::default());
        check(unsafe {f(self.0.raw(),property,1,&mut v.0)},Reason::Unavailable)?;
        // Only a non-default VT_BOOL with an actual VARIANT_BOOL counts as known.
        let data = unsafe { v.0.Anonymous.Anonymous };
        if data.vt != VT_BOOL { return Ok(None); }
        Ok(match unsafe {data.Anonymous.boolVal} {
            VARIANT_FALSE => Some(false),
            VARIANT_TRUE => Some(true),
            _ => None,
        })
    }

    fn int(&self, index: usize, end: Instant) -> Result<i32,Reason> {
        // Only the SDK getters for PID, control type and IsEnabled share this signature.
        debug_assert!(matches!(index,20|21|28));
        time_left(end)?;
        let f = method!(self.0, index, (Raw, *mut i32) -> HRESULT);
        let mut value = 0;
        check(unsafe {f(self.0.raw(),&mut value)},Reason::Unavailable)?;
        Ok(value)
    }

    fn rect(&self, end: Instant) -> Result<Rect,Reason> {
        time_left(end)?;
        let f = method!(self.0, 43, (Raw, *mut RECT) -> HRESULT);
        let mut r = RECT::default();
        check(unsafe {f(self.0.raw(),&mut r)},Reason::Unavailable)?;
        Ok(Rect([r.left,r.top,r.right,r.bottom]))
    }

    fn pattern(&self, id: i32, iid: &GUID, end: Instant) -> Result<Interface,Reason> {
        time_left(end)?;
        let f = method!(self.0, 16, (Raw, i32, *mut Raw) -> HRESULT);
        let unknown = Interface::out(|out| unsafe {f(self.0.raw(),id,out)},Reason::NotSupported)?;
        unknown.query(iid,end)
    }
}

pub(super) struct NativeAction;
impl Backend for NativeAction {
    type Process = OwnedHandle;
    type Pixels = Bitmap;
    type Context = Context;
    type Element = Element;
    type Ready = Ready;

    fn now(&self) -> Instant { Instant::now() }
    fn sleep(&self, duration: Duration) { std::thread::sleep(duration); }
    fn prepare(&self, deadline: Instant) -> Result<Context,Reason> { Context::new(deadline) }
    fn observe(&self, app: &str) -> Result<Observed<OwnedHandle>,CaptureError> { Native.observe(app) }
    fn draw(&self, o: &Observed<OwnedHandle>, size: (usize,usize)) -> Result<Bitmap,CaptureError> { Native.draw(o,size) }
    fn enabled_without_popup(&self, hwnd: usize) -> Result<bool,Reason> {
        enabled_without_popup(hwnd).map_err(capture_reason)
    }
    fn front(&self, hwnd: usize) -> Result<bool,Reason> {
        Ok(unsafe {GetForegroundWindow() == hwnd as HWND})
    }
    fn raise(&self, hwnd: usize) -> Result<(),Reason> {
        // A false result is not retried. The foreground poll decides.
        unsafe {SetForegroundWindow(hwnd as HWND);}
        Ok(())
    }
    fn warm(&self, ctx: &Context, hwnd: usize, deadline: Instant) -> Result<(),Reason> {
        let _ = ctx.descendants(hwnd,deadline)?;
        Ok(())
    }
    fn point_root(&self, p: Point, deadline: Instant) -> Result<usize,Reason> {
        time_left(deadline)?;
        let hit = unsafe {WindowFromPoint(point(p))};
        if hit.is_null() { return Err(Reason::PointRefused); }
        time_left(deadline)?;
        Ok(unsafe {GetAncestor(hit,GA_ROOT)} as usize)
    }
    fn client_hit(&self, hwnd: usize, p: Point, deadline: Instant) -> Result<bool,Reason> {
        // WM_NCHITTEST uses signed 16-bit screen coordinates. Never truncate.
        let x = i16::try_from(p[0]).map_err(|_| Reason::PointRefused)?;
        let y = i16::try_from(p[1]).map_err(|_| Reason::PointRefused)?;
        let lparam = ((u32::from(y as u16)<<16)|u32::from(x as u16)) as isize;
        let ms = time_left(deadline)?.as_millis().min(1_000);
        if ms == 0 { return Err(Reason::Timeout); }
        let mut result = 0;
        Ok(unsafe {SendMessageTimeoutW(hwnd as HWND,WM_NCHITTEST,0,lparam,
            SMTO_ABORTIFHUNG,ms as u32,&mut result)} != 0 && result as u32 == HTCLIENT)
    }
    fn element(&self, ctx: &Context, p: Point, deadline: Instant) -> Result<Element,Reason> {
        time_left(deadline)?;
        let a = &ctx.automation;
        let f = method!(a, 7, (Raw, POINT, *mut Raw) -> HRESULT);
        Interface::out(|out| unsafe {f(a.raw(),point(p),out)},Reason::Unavailable).map(Element)
    }
    fn pid(&self, e: &Element, deadline: Instant) -> Result<u32,Reason> {
        let n = e.int(20,deadline).map_err(|r| if r == Reason::Timeout {r} else {Reason::PointRefused})?;
        u32::try_from(n).map_err(|_| Reason::PointRefused)
    }
    fn kind(&self, e: &Element, deadline: Instant) -> Result<i32,Reason> { e.int(21,deadline) }
    fn same_element(&self, ctx: &Context, first: &Element, second: &Element, end: Instant) -> Result<bool,Reason> {
        time_left(end)?;
        let a = &ctx.automation;
        let compare = method!(a, 3, (Raw, Raw, Raw, *mut i32) -> HRESULT);
        let mut equal = 0;
        check(unsafe { compare(a.raw(),first.0.raw(),second.0.raw(),&mut equal) },Reason::Unavailable)?;
        Ok(equal != 0)
    }
    fn parent(&self, ctx: &Context, e: &Element, end: Instant) -> Result<Option<Element>,Reason> {
        time_left(end)?;
        let a = &ctx.automation;
        let get_walker = method!(a, 14, (Raw, *mut Raw) -> HRESULT);
        let walker = Interface::out(|out| unsafe { get_walker(a.raw(),out) },Reason::Unavailable)?;
        time_left(end)?;
        let get_parent = method!(walker, 3, (Raw, Raw, *mut Raw) -> HRESULT);
        let mut parent = null_mut();
        check(unsafe { get_parent(walker.raw(),e.0.raw(),&mut parent) },Reason::Unavailable)?;
        // A successful null result is the end of the control-view tree.
        Ok(NonNull::new(parent).map(|raw| Element(Interface(raw))))
    }
    fn rect(&self, e: &Element, end: Instant) -> Result<Rect,Reason> { e.rect(end) }
    fn facts(&self, e: &Element, kind: i32, op: &Operation, end: Instant) -> Result<Facts,Reason> {
        let password = e.boolean(UIA_IsPasswordPropertyId,end)?;
        let mut facts = Facts {kind,enabled:false,password,invoke:false,value:false,read_only:None};
        match op {
            Operation::Click => {
                facts.enabled = e.int(28,end)? != 0;
                facts.invoke = e.boolean(UIA_IsInvokePatternAvailablePropertyId,end)? == Some(true);
            }
            Operation::SetText(_) => {
                facts.enabled = e.int(28,end)? != 0;
                facts.value = e.boolean(UIA_IsValuePatternAvailablePropertyId,end)? == Some(true);
                if facts.value { facts.read_only = e.boolean(UIA_ValueIsReadOnlyPropertyId,end)?; }
            }
            Operation::Scroll(_) => {}
        }
        Ok(facts)
    }
    fn items(&self, ctx: &Context, hwnd: usize, end: Instant) -> Result<Vec<(ScrollItem,Element)>,Reason> {
        let (array,n) = ctx.descendants(hwnd,end)?;
        if n > MAX_DESCENDANTS { return Err(Reason::NotSupported); }
        let mut items = Vec::new();
        for i in 0..n {
            let e = Context::nth(&array,i,end)?;
            let offscreen = e.boolean(UIA_IsOffscreenPropertyId,end)?;
            if offscreen != Some(true) { continue; }
            let supported = e.boolean(UIA_IsScrollItemPatternAvailablePropertyId,end)? == Some(true);
            if !supported { continue; }
            let rect = e.rect(end)?;
            items.push((ScrollItem {rect,offscreen,supported},e));
        }
        Ok(items)
    }
    fn ready(&self, e: &Element, op: &Operation, end: Instant) -> Result<Ready,Reason> {
        let (id,iid) = match op {
            Operation::Click => (UIA_InvokePatternId,&INVOKE),
            Operation::SetText(_) => (UIA_ValuePatternId,&VALUE),
            Operation::Scroll(_) => (UIA_ScrollItemPatternId,&SCROLL_ITEM),
        };
        let pattern = e.pattern(id,iid,end)?;
        let call = match op {
            Operation::SetText(text) => Call::Text(
                method!(pattern, 3, (Raw,*const u16) -> HRESULT), Text::new(text,end)?),
            _ => Call::NoArgument(method!(pattern, 3, (Raw) -> HRESULT)),
        };
        Ok(Ready {pattern,call})
    }
    fn send(&self, ready: Ready) -> bool { ready.send() }
}


pub(crate) fn enabled_without_popup(hwnd: usize) -> Result<bool, crate::screen_capture::CaptureError> {
    let hwnd = hwnd as HWND;
    if unsafe { IsWindowEnabled(hwnd) } == 0 { return Ok(false); }
    let popup = unsafe { GetLastActivePopup(hwnd) };
    if popup.is_null() { return Err(crate::screen_capture::CaptureError::Unavailable); }
    Ok(popup == hwnd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, mpsc, atomic::{AtomicBool,AtomicUsize,Ordering}},
        thread::{self,JoinHandle},
    };
    use windows_sys::{
        Win32::{
            Foundation::{LPARAM,LRESULT,WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                BN_CLICKED, CBS_DROPDOWN, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_PASSWORD,
                ES_READONLY, GetWindowTextW, LB_ADDSTRING, LB_GETTOPINDEX, MSG, PM_REMOVE, PeekMessageW,
                RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, UnregisterClassW,
                WM_COMMAND, WNDCLASSW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
                WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
            },
        },
        core::w,
    };

    static CLICKED: AtomicUsize = AtomicUsize::new(0);
    const CLASS: *const u16 = w!("SoraWindowActionNativeSyntheticTest");
    const BUTTON_ID: usize = 501;
    const CAPTION_BUTTON_ID: usize = 506;
    static CAPTION_CLICKED: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_COMMAND && (wparam >> 16) as u32 == BN_CLICKED {
            match wparam & 0xffff {
                BUTTON_ID => { CLICKED.fetch_add(1,Ordering::SeqCst); return 0; }
                CAPTION_BUTTON_ID => { CAPTION_CLICKED.fetch_add(1,Ordering::SeqCst); return 0; }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd,msg,wparam,lparam) }
    }

    struct OwnedWindow(HWND);
    impl Drop for OwnedWindow {
        fn drop(&mut self) { unsafe {DestroyWindow(self.0);} }
    }

    struct OwnClass(*mut c_void);
    impl Drop for OwnClass {
        fn drop(&mut self) { unsafe {UnregisterClassW(CLASS,self.0);} }
    }

    struct Fixture {
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true,Ordering::Release);
            // Don't block unwinding on an OS call. A responsive worker removes
            // its own windows immediately; its own deadline also ends the pump.
            if self.worker.as_ref().is_some_and(|h|h.is_finished()) {
                let _ = self.worker.take().unwrap().join();
            }
        }
    }

    fn fixture_window(end: Instant, stop: Arc<AtomicBool>, tx: mpsc::SyncSender<[usize;8]>) {
        let module = unsafe {GetModuleHandleW(null())};
        if module.is_null() { return; }
        let class = WNDCLASSW {hInstance:module,lpszClassName:CLASS,lpfnWndProc:Some(proc),..Default::default()};
        if unsafe {RegisterClassW(&class)} == 0 { return; }
        let _class = OwnClass(module);
        let root = unsafe {CreateWindowExW(WS_EX_TOPMOST|WS_EX_NOACTIVATE,CLASS,w!("Synthetic UIA"),
            WS_OVERLAPPEDWINDOW,30,30,430,380,null_mut(),null_mut(),module,null())};
        if root.is_null() { return; }
        let _root = OwnedWindow(root);
        let child = |class,title,style,x,y,width,height,id| unsafe {
            CreateWindowExW(0,class,title,WS_CHILD|WS_VISIBLE|WS_TABSTOP|style,
                x,y,width,height,root,id as *mut c_void,module,null())
        };
        let button = child(w!("BUTTON"),w!("Synthetic button"),0,16,16,150,30,BUTTON_ID);
        let edit = child(w!("EDIT"),w!(""),0,16,56,180,26,502);
        let pass = child(w!("EDIT"),w!(""),ES_PASSWORD as u32,16,90,180,26,503);
        let readonly = child(w!("EDIT"),w!("fixture"),ES_READONLY as u32,16,124,180,26,504);
        let list = child(w!("LISTBOX"),w!(""),WS_VSCROLL,16,164,180,110,505);
        let caption_button = child(w!("BUTTON"),w!(""),0,205,16,150,30,CAPTION_BUTTON_ID);
        let combo = child(w!("COMBOBOX"),w!(""),CBS_DROPDOWN as u32,205,60,175,160,508);
        if [button,edit,pass,readonly,list,caption_button,combo].iter().any(|h|h.is_null()) { return; }
        let caption = unsafe { CreateWindowExW(0,w!("STATIC"),w!("Synthetic caption"),WS_CHILD|WS_VISIBLE,
            8,5,130,20,caption_button,507usize as *mut c_void,module,null()) };
        if caption.is_null() { return; }

        for i in 0..80 {
            if stop.load(Ordering::Acquire) || Instant::now() >= end { return; }
            let s: Vec<u16> = format!("Synthetic row {i}").encode_utf16().chain([0]).collect();
            let mut value=0;
            if unsafe {SendMessageTimeoutW(list,LB_ADDSTRING,0,s.as_ptr() as isize,
                SMTO_ABORTIFHUNG,100,&mut value)} == 0 || (value as isize) < 0 { return; }
        }
        unsafe {ShowWindow(root,SW_SHOWNOACTIVATE);}
        if tx.send([root,button,edit,pass,readonly,list,caption,combo].map(|h|h as usize)).is_err() { return; }
        let mut msg = MSG::default();
        while !stop.load(Ordering::Acquire) && Instant::now() < end {
            while !stop.load(Ordering::Acquire) && Instant::now() < end
                && unsafe {PeekMessageW(&mut msg,null_mut(),0,0,PM_REMOVE)} != 0 {
                unsafe {TranslateMessage(&msg); DispatchMessageW(&msg);}
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "Mio only: creates one visible synthetic Win32 window; never use on an application"]
    fn window_action_native_own_controls_only() {
        let end=Instant::now()+Duration::from_secs(19);
        CLICKED.store(0,Ordering::SeqCst);
        CAPTION_CLICKED.store(0,Ordering::SeqCst);
        let stop=Arc::new(AtomicBool::new(false));
        let (tx,rx)=mpsc::sync_channel(1);
        let worker=thread::spawn({let stop=Arc::clone(&stop); move ||fixture_window(end,stop,tx)});
        let mut fixture=Fixture{stop,worker:Some(worker)};
        let [_root,button,edit,pass,readonly,list,caption,combo]=rx.recv_timeout(Duration::from_secs(3)).expect("synthetic window");
        let a=NativeAction;
        {
            let ctx=Context::new(end).unwrap();
            let click=Operation::Click;
            let set=Operation::SetText("動作確認".into());
            let button=ctx.root(button,end).unwrap();
            assert_eq!(a.kind(&button,end),Ok(BUTTON));
            assert!(allows(&click,a.facts(&button,BUTTON,&click,end).unwrap()));
            assert!(a.send(a.ready(&button,&click,end).unwrap()));
            while CLICKED.load(Ordering::SeqCst)==0 && Instant::now()<end {
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(CLICKED.load(Ordering::SeqCst),1);
            assert_eq!(CAPTION_CLICKED.load(Ordering::SeqCst),0);
            let caption=ctx.root(caption,end).unwrap();
            assert_eq!(a.kind(&caption,end),Ok(TEXT));
            assert!(!allows(&click,a.facts(&caption,TEXT,&click,end).unwrap()));
            let Rect([l,t,r,b])=a.rect(&caption,end).unwrap();
            assert!(l < r && t < b);
            let middle=[l+(r-l)/2,t+(b-t)/2];
            let parent=a.parent(&ctx,&caption,end).unwrap().expect("synthetic caption button");
            assert_eq!(a.pid(&parent,end),Ok(std::process::id()));
            assert_eq!(a.kind(&parent,end),Ok(BUTTON));
            assert!(contains_point(a.rect(&parent,end).unwrap(),middle));
            assert!(allows(&click,a.facts(&parent,BUTTON,&click,end).unwrap()));
            assert!(a.send(a.ready(&parent,&click,end).unwrap()));
            while CAPTION_CLICKED.load(Ordering::SeqCst)==0 && Instant::now()<end {
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(CAPTION_CLICKED.load(Ordering::SeqCst),1);
            assert_eq!(CLICKED.load(Ordering::SeqCst),1);
            for (hwnd,password,read_only) in [(edit,false,false),(pass,true,false),(readonly,false,true)] {
                let e=ctx.root(hwnd,end).unwrap();
                assert_eq!(a.kind(&e,end),Ok(EDIT));
                let f=a.facts(&e,EDIT,&set,end).unwrap();
                assert_eq!(f.password,Some(password));
                if !password {assert_eq!(f.read_only,Some(read_only));}
                assert_eq!(allows(&set,f),!password && !read_only);
                if !password && !read_only {assert!(a.send(a.ready(&e,&set,end).unwrap()));}
            }
            time_left(end).unwrap();
            let mut buffer=[0u16;64];
            // The sole value read is the edit made and owned by this test. Production
            // never queries an existing field's text, including the other test edits.
            let n=unsafe{GetWindowTextW(edit as HWND,buffer.as_mut_ptr(),buffer.len() as i32)};
            assert!(n>0);
            assert_eq!(String::from_utf16(&buffer[..n as usize]).unwrap(),"動作確認");
            let combo_element=ctx.root(combo,end).unwrap();
            let combo_again=ctx.root(combo,end).unwrap();
            let edit_element=ctx.root(edit,end).unwrap();
            assert_eq!(a.same_element(&ctx,&combo_element,&combo_again,end),Ok(true));
            assert_eq!(a.same_element(&ctx,&combo_element,&edit_element,end),Ok(false));
            assert_eq!(a.kind(&combo_element,end),Ok(COMBO_BOX));
            assert!(allows(&set,a.facts(&combo_element,COMBO_BOX,&set,end).unwrap()));
            assert!(!allows(&click,a.facts(&combo_element,COMBO_BOX,&click,end).unwrap()));
            assert!(a.send(a.ready(&combo_element,&set,end).unwrap()));
            time_left(end).unwrap();
            let n=unsafe{GetWindowTextW(combo as HWND,buffer.as_mut_ptr(),buffer.len() as i32)};
            assert!(n>0);
            assert_eq!(String::from_utf16(&buffer[..n as usize]).unwrap(),"動作確認");
            let top_index=|| {
                let mut n=0;
                let ms=time_left(end).unwrap().as_millis().min(500).max(1) as u32;
                assert_ne!(unsafe{SendMessageTimeoutW(list as HWND,LB_GETTOPINDEX,0,0,
                    SMTO_ABORTIFHUNG,ms,&mut n)},0);
                n
            };
            let before=top_index();
            let (array,n)=ctx.descendants(list,end).unwrap();
            let row=(0..n).find_map(|i|{
                let e=Context::nth(&array,i,end).unwrap();
                (e.boolean(UIA_IsOffscreenPropertyId,end).unwrap()==Some(true)
                    && e.boolean(UIA_IsScrollItemPatternAvailablePropertyId,end).unwrap()==Some(true)).then_some(e)
            }).expect("synthetic offscreen ScrollItem");
            assert_eq!(a.pid(&row,end),Ok(std::process::id()));
            assert!(a.send(a.ready(&row,&Operation::Scroll(Direction::Down),end).unwrap()));
            assert!(top_index()>before);
            assert_eq!(CLICKED.load(Ordering::SeqCst),1);
            assert_eq!(CAPTION_CLICKED.load(Ordering::SeqCst),1);
        }
        fixture.stop.store(true,Ordering::Release);
        let h=fixture.worker.take().unwrap();
        while !h.is_finished() && Instant::now()<end { thread::sleep(Duration::from_millis(5)); }
        assert!(h.is_finished(),"synthetic worker did not stop before deadline");
        h.join().unwrap();
    }
}
