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
        Foundation::{HWND, POINT, RECT, VARIANT_FALSE, VARIANT_TRUE},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, SAFEARRAY},
            Ole::{SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize, SafeArrayGetLBound,
                SafeArrayGetUBound, SafeArrayGetVartype},
            Variant::{VARIANT, VT_BOOL, VT_I4, VariantClear},
        },
        UI::{
            Accessibility::{
                CUIAutomation8, UIA_IsInvokePatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId, UIA_IsScrollItemPatternAvailablePropertyId,
                UIA_IsValuePatternAvailablePropertyId, UIA_InvokePatternId, UIA_ScrollItemPatternId,
                UIA_IsTextPatternAvailablePropertyId, UIA_NativeWindowHandlePropertyId,
                UIA_ControlTypePropertyId, UIA_HasKeyboardFocusPropertyId, UIA_IsKeyboardFocusablePropertyId, UIA_TextPatternId, UIA_ValueIsReadOnlyPropertyId, UIA_IsReadOnlyAttributeId,
            },
            HiDpi::{DPI_AWARENESS_CONTEXT, GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                GA_ROOT, GUITHREADINFO, GetAncestor, GetForegroundWindow, GetGUIThreadInfo,
                GetLastActivePopup, GetWindowThreadProcessId, HTCLIENT, PostMessageW, SMTO_ABORTIFHUNG,
                SendMessageTimeoutW, SetForegroundWindow, WM_CHAR, WM_NCHITTEST, WindowFromPoint,
            },
        },
    },
    core::{GUID, HRESULT},
};

const AUTOMATION2: GUID = GUID::from_u128(0x34723aff_0c9d_49d0_9896_7ab52df8cd8a);
const INVOKE: GUID = GUID::from_u128(0xfb377fbe_8ea6_46d5_9c73_6499642d3059);
const TEXT_PATTERN: GUID = GUID::from_u128(0x32eba289_3583_42c9_9c59_3b6d9a1e9b6a);
const SCROLL_ITEM: GUID = GUID::from_u128(0xb488300f_d015_4f19_9c29_bb595e3645ef);
const MAX_TEXT_FIELDS: usize = 256;

type Raw = *mut c_void;
type NoArgument = unsafe extern "system" fn(Raw) -> HRESULT;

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

pub(super) struct Context {
    automation: Interface, // Release before CoUninitialize (fields drop in order).
    _apartment: Apartment,
    _dpi: Dpi,
}

pub(super) struct Element(Interface);

pub(super) struct Ready {
    pattern: Interface,
    call: NoArgument,
}

pub(super) struct TextReady {
    element: Element,
    pattern: Interface,
    document: Option<Interface>,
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

fn document_range(pattern:&Interface,end:Instant) -> Result<Interface,Reason> {
    time_left(end)?;
    // IUIAutomationTextPattern::get_DocumentRange (Windows SDK).
    let document=method!(pattern,7,(Raw,*mut Raw)->HRESULT);
    Interface::out(|out| unsafe {document(pattern.raw(),out)},Reason::Unavailable)
}

fn assert_writable_range(range:&Interface,end:Instant) -> Result<(),Reason> {
    time_left(end)?;
    // IUIAutomationTextRange::GetAttributeValue is slot 9. Never read GetText.
    let attribute=method!(range,9,(Raw,i32,*mut VARIANT)->HRESULT);
    let mut result=Variant(VARIANT::default());
    check(unsafe {attribute(range.raw(),UIA_IsReadOnlyAttributeId,&mut result.0)},Reason::NotSupported)?;
    let data=unsafe {result.0.Anonymous.Anonymous};
    if data.vt != VT_BOOL || unsafe {data.Anonymous.boolVal} != VARIANT_FALSE {
        // Mixed, reserved not-supported, unknown, and read-only all stop.
        return Err(Reason::NotSupported);
    }
    Ok(())
}

pub(super) struct NativeAction;
impl NativeAction {
    fn checked_document(&self,ctx:&Context,element:&Element,end:Instant)
        -> Result<(Interface,Interface),Reason> {
        let pattern=element.pattern(UIA_TextPatternId,&TEXT_PATTERN,end)?;
        let range=document_range(&pattern,end)?;
        assert_writable_range(&range,end)?;
        time_left(end)?;
        // GetEnclosingElement is slot 11. Refuse a range rooted at a different element.
        let enclosing=method!(range,11,(Raw,*mut Raw)->HRESULT);
        let enclosing=Interface::out(|out| unsafe {enclosing(range.raw(),out)},Reason::NotSupported).map(Element)?;
        if !self.same_element(ctx,element,&enclosing,end)? {return Err(Reason::TargetChanged);}
        Ok((pattern,range))
    }
}
impl Backend for NativeAction {
    type Process = OwnedHandle;
    type Pixels = Bitmap;
    type Context = Context;
    type Element = Element;
    type Ready = Ready;
    type TextReady = TextReady;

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
    fn runtime_id(&self, e: &Element, end: Instant) -> Result<Vec<i32>,Reason> {
        struct OwnedArray(NonNull<SAFEARRAY>);
        impl Drop for OwnedArray {
            fn drop(&mut self) { unsafe { SafeArrayDestroy(self.0.as_ptr()); } }
        }

        time_left(end)?;
        // UIAutomationClient.h: IUnknown slots 0..=2, SetFocus 3, GetRuntimeId 4.
        let get = method!(e.0, 4, (Raw, *mut *mut SAFEARRAY) -> HRESULT);
        let mut raw = null_mut();
        let hr = unsafe { get(e.0.raw(),&mut raw) };
        let array = NonNull::new(raw).map(OwnedArray);
        check(hr,Reason::Unavailable)?;
        let array = array.ok_or(Reason::Unavailable)?;
        time_left(end)?;
        let p = array.0.as_ptr();
        let (mut ty,mut lo,mut hi) = (0,0,0);
        if unsafe { SafeArrayGetDim(p) } != 1 { return Err(Reason::Unavailable); }
        check(unsafe { SafeArrayGetVartype(p,&mut ty) },Reason::Unavailable)?;
        if ty != VT_I4 || unsafe { SafeArrayGetElemsize(p) } != 4 { return Err(Reason::Unavailable); }
        check(unsafe { SafeArrayGetLBound(p,1,&mut lo) },Reason::Unavailable)?;
        check(unsafe { SafeArrayGetUBound(p,1,&mut hi) },Reason::Unavailable)?;
        let count = i64::from(hi)-i64::from(lo)+1;
        if !(1..=256).contains(&count) { return Err(Reason::Unavailable); }
        let mut id = Vec::with_capacity(count as usize);
        for i in lo..=hi {
            time_left(end)?;
            let mut val = 0i32;
            check(unsafe { SafeArrayGetElement(p,&i,(&mut val as *mut i32).cast()) },Reason::Unavailable)?;
            id.push(val);
        }
        Ok(id)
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
            Operation::SetText(_) | Operation::FocusOnly => {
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
            Operation::SetText(_) | Operation::FocusOnly => return Err(Reason::NotSupported),
            Operation::Scroll(_) => (UIA_ScrollItemPatternId,&SCROLL_ITEM),
        };
        let pattern = e.pattern(id,iid,end)?;
        let call = method!(pattern, 3, (Raw) -> HRESULT);
        Ok(Ready {pattern,call})
    }
    fn send(&self, ready: Ready) -> bool {
        // The invoke/scroll interface and its method are held on this apartment.
        unsafe { (ready.call)(ready.pattern.raw()) >= 0 }
    }

    fn ready_text(&self, element: Element, end: Instant) -> Result<TextReady,Reason> {
        let pattern = element.pattern(UIA_TextPatternId,&TEXT_PATTERN,end)?;
        Ok(TextReady {element,pattern,document:None})
    }

    fn verify_document(&self,ctx:&Context,element:&Element,end:Instant) -> Result<(),Reason> {
        self.checked_document(ctx,element,end).map(|_|())
    }

    fn ready_document(&self,ctx:&Context,element:Element,end:Instant) -> Result<TextReady,Reason> {
        let (pattern,range)=self.checked_document(ctx,&element,end)?;
        Ok(TextReady {element,pattern,document:Some(range)})
    }

    fn focus_window(&self, hwnd: usize, end: Instant) -> Result<FocusWindow,Reason> {
        time_left(end)?;
        let thread = unsafe { GetWindowThreadProcessId(hwnd as HWND,null_mut()) };
        if thread == 0 { return Err(Reason::TargetChanged); }
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        time_left(end)?;
        if unsafe { GetGUIThreadInfo(thread,&mut info) } == 0 || info.hwndFocus.is_null() {
            return Err(Reason::TargetChanged);
        }
        time_left(end)?;
        let mut pid = 0;
        if unsafe { GetWindowThreadProcessId(info.hwndFocus,&mut pid) } == 0 || pid == 0 {
            return Err(Reason::TargetChanged);
        }
        time_left(end)?;
        let root = unsafe { GetAncestor(info.hwndFocus,GA_ROOT) };
        Ok(FocusWindow {hwnd:info.hwndFocus as usize,pid,root:root as usize})
    }

    fn own_pid(&self) -> u32 { std::process::id() }

    fn set_focus(&self, e: &TextReady, end: Instant) -> Result<(),Reason> {
        self.set_element_focus(&e.element,end)
    }

    fn has_focus(&self, e: &TextReady, end: Instant) -> Result<Option<bool>,Reason> {
        e.element.boolean(UIA_HasKeyboardFocusPropertyId,end)
    }

    fn focused(&self, ctx: &Context, end: Instant) -> Result<Option<Element>,Reason> {
        time_left(end)?;
        // IUIAutomation::GetFocusedElement slot 8. A successful null means no focus.
        let get = method!(ctx.automation, 8, (Raw, *mut Raw) -> HRESULT);
        let mut raw = null_mut();
        check(unsafe { get(ctx.automation.raw(),&mut raw) },Reason::Unavailable)?;
        Ok(NonNull::new(raw).map(|raw| Element(Interface(raw))))
    }

    fn text_element<'a>(&self, e: &'a TextReady) -> &'a Element { &e.element }

    fn controlled(&self, e: &Element, end: Instant) -> Result<Vec<Element>,Reason> {
        time_left(end)?;
        // IUIAutomationElement::get_CurrentControllerFor slot 48. Null means no link.
        let get = method!(e.0, 48, (Raw, *mut Raw) -> HRESULT);
        let mut raw = null_mut();
        check(unsafe { get(e.0.raw(),&mut raw) },Reason::Unavailable)?;
        let Some(array) = NonNull::new(raw).map(Interface) else { return Ok(Vec::new()); };
        time_left(end)?;
        let length = method!(array, 3, (Raw, *mut i32) -> HRESULT);
        let mut n = 0;
        check(unsafe { length(array.raw(),&mut n) },Reason::Unavailable)?;
        // A field linked to many parts is not a plain search box. Unproven: the caller stops.
        if !(0..=4).contains(&n) { return Err(Reason::Unavailable); }
        (0..n as usize).map(|i| Context::nth(&array,i,end)).collect()
    }

    fn text_fields(&self, ctx: &Context, hwnd: usize, end: Instant) -> Result<Vec<Element>,Reason> {
        let root = ctx.root(hwnd,end)?;
        let auto = &ctx.automation;
        // IUIAutomation::CreatePropertyCondition slot 23, CreateOrCondition slot 28.
        let property = method!(auto, 23, (Raw, i32, VARIANT, *mut Raw) -> HRESULT);
        let kind = |id: i32| {
            time_left(end)?;
            let mut v = VARIANT::default();
            v.Anonymous.Anonymous.vt = VT_I4;
            v.Anonymous.Anonymous.Anonymous.lVal = id;
            Interface::out(|out| unsafe { property(auto.raw(),UIA_ControlTypePropertyId,v,out) },Reason::Unavailable)
        };
        let (edit,combo) = (kind(EDIT)?,kind(COMBO_BOX)?);
        time_left(end)?;
        let either = method!(auto, 28, (Raw, Raw, Raw, *mut Raw) -> HRESULT);
        let condition = Interface::out(|out| unsafe { either(auto.raw(),edit.raw(),combo.raw(),out) },Reason::Unavailable)?;
        time_left(end)?;
        // IUIAutomationElement::FindAll slot 6, TreeScope_Subtree = 7: the window element itself counts too.
        let find = method!(root.0, 6, (Raw, i32, Raw, *mut Raw) -> HRESULT);
        let array = Interface::out(|out| unsafe { find(root.0.raw(),7,condition.raw(),out) },Reason::Unavailable)?;
        time_left(end)?;
        let length = method!(array, 3, (Raw, *mut i32) -> HRESULT);
        let mut n = 0;
        check(unsafe { length(array.raw(),&mut n) },Reason::Unavailable)?;
        let n = usize::try_from(n).map_err(|_| Reason::Unavailable)?;
        // Too many fields to check in time: unproven, so the caller stops.
        if n > MAX_TEXT_FIELDS { return Err(Reason::Unavailable); }
        (0..n).map(|i| Context::nth(&array,i,end)).collect()
    }

    fn focusable(&self, e: &Element, end: Instant) -> Result<bool,Reason> {
        Ok(e.boolean(UIA_IsKeyboardFocusablePropertyId,end)? == Some(true))
    }

    fn set_element_focus(&self, e: &Element, end: Instant) -> Result<(),Reason> {
        time_left(end)?;
        // UIAutomationClient.h: IUIAutomationElement::SetFocus slot 3.
        let focus = method!(e.0, 3, (Raw) -> HRESULT);
        check(unsafe { focus(e.0.raw()) },Reason::Unavailable)
    }

    fn element_has_focus(&self, e: &Element, end: Instant) -> Result<bool,Reason> {
        Ok(e.boolean(UIA_HasKeyboardFocusPropertyId,end)? == Some(true))
    }

    fn select_text(&self, e: &TextReady, end: Instant) -> Result<(),Reason> {
        let fresh;
        let range=if let Some(held)=&e.document {
            assert_writable_range(held,end)?;
            held
        } else {
            fresh=document_range(&e.pattern,end)?;
            &fresh
        };
        time_left(end)?;
        // IUIAutomationTextRange::Select slot 16, after MoveEndpointByRange.
        let select = method!(range, 16, (Raw) -> HRESULT);
        check(unsafe { select(range.raw()) },Reason::Unavailable)
    }

    fn post_char(&self, hwnd: usize, unit: u16) -> bool {
        // One UTF-16 unit, posted only to the checked focus window.
        unsafe { PostMessageW(hwnd as HWND,WM_CHAR,usize::from(unit),1) != 0 }
    }
}


pub(crate) fn enabled_without_popup(hwnd: usize) -> Result<bool, crate::screen_capture::CaptureError> {
    let hwnd = hwnd as HWND;
    if unsafe { IsWindowEnabled(hwnd) } == 0 { return Ok(false); }
    let popup = unsafe { GetLastActivePopup(hwnd) };
    if popup.is_null() { return Err(crate::screen_capture::CaptureError::Unavailable); }
    Ok(popup == hwnd)
}

impl super::probe::ProbeBackend for NativeAction {
    fn native_scope(&self, e: &Element, state: &WindowState, end: Instant)
        -> Result<Option<()>, Reason> {
        time_left(end)?;
        let f = method!(e.0, 11, (Raw, i32, i32, *mut VARIANT) -> HRESULT);
        let mut v = Variant(VARIANT::default());
        check(unsafe {f(e.0.raw(), UIA_NativeWindowHandlePropertyId, 1, &mut v.0)},Reason::Unavailable)?;
        let data = unsafe {v.0.Anonymous.Anonymous};
        if data.vt != VT_I4 { return Err(Reason::NotSupported); }
        let handle = unsafe {data.Anonymous.lVal} as u32 as usize;
        if handle == 0 { return Ok(None); }
        time_left(end)?;
        let mut pid = 0;
        let hwnd = handle as HWND;
        if unsafe {GetWindowThreadProcessId(hwnd,&mut pid)} == 0 || pid != state.pid {
            return Err(Reason::PointRefused);
        }
        time_left(end)?;
        if unsafe {GetAncestor(hwnd,GA_ROOT)} as usize != state.hwnd {
            return Err(Reason::PointRefused);
        }
        Ok(Some(()))
    }

    fn flags(&self, e: &Element, end: Instant) -> Result<super::probe::Flags,Reason> {
        let known = |property| e.boolean(property,end)?.ok_or(Reason::NotSupported);
        Ok(super::probe::Flags {
            focused: known(UIA_HasKeyboardFocusPropertyId)?,
            focusable: known(UIA_IsKeyboardFocusablePropertyId)?,
            value: known(UIA_IsValuePatternAvailablePropertyId)?,
            text: known(UIA_IsTextPatternAvailablePropertyId)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        os::windows::process::CommandExt,
        process::{Child, Command, Stdio},
        sync::{Arc, mpsc, atomic::{AtomicBool,AtomicUsize,Ordering}},
        thread::{self,JoinHandle},
    };
    use windows_sys::{
        Win32::{
            Foundation::{LPARAM,LRESULT,WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::Input::KeyboardAndMouse::SetFocus,
            UI::WindowsAndMessaging::{
                BN_CLICKED, CBS_DROPDOWN, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_PASSWORD,
                EN_CHANGE, ES_READONLY, LB_ADDSTRING, LB_GETTOPINDEX, MSG, PM_REMOVE, PeekMessageW,
                RegisterClassW, SW_SHOW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, UnregisterClassW,
                WM_COMMAND, WM_GETTEXT, WNDCLASSW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
                WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
            },
        },
        core::w,
    };

    static CLICKED: AtomicUsize = AtomicUsize::new(0);
    const CLASS: *const u16 = w!("SoraWindowActionNativeSyntheticTest");
    const ACTIVE_CLASS: *const u16 = w!("SoraWindowActionNativeSyntheticFocusTest");
    const BUTTON_ID: usize = 501;
    const CAPTION_BUTTON_ID: usize = 506;
    static CAPTION_CLICKED: AtomicUsize = AtomicUsize::new(0);
    static OWN_EDIT_CHANGED: AtomicUsize = AtomicUsize::new(0);
    const EDIT_ID: usize = 502;

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_COMMAND && (wparam >> 16) as u32 == EN_CHANGE && wparam & 0xffff == EDIT_ID {
            OWN_EDIT_CHANGED.fetch_add(1,Ordering::SeqCst);
        }
        if msg == WM_COMMAND && (wparam >> 16) as u32 == BN_CLICKED {
            match wparam & 0xffff {
                BUTTON_ID => { CLICKED.fetch_add(1,Ordering::SeqCst); return 0; }
                CAPTION_BUTTON_ID => { CAPTION_CLICKED.fetch_add(1,Ordering::SeqCst); return 0; }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd,msg,wparam,lparam) }
    }

    const TEXT_HELPER: &str = "SORA_WINDOW_ACTION_SYNTHETIC_TEXT_CHILD";
    const TEXT_TEST: &str = "window_action::uia::tests::window_action_native_text_child_helper";
    const FIXTURE_TEXT: &str = "動作確認";

    struct TextChild(Child);
    impl Drop for TextChild {
        fn drop(&mut self) {
            // The only process we may stop is this exact child, via its owned handle.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "guarded synthetic edit helper; no-op unless spawned by the parent test"]
    fn window_action_native_text_child_helper() {
        let mode = match std::env::var(TEXT_HELPER).as_deref() {
            Ok("1")=>1, Ok("2")=>2, _=>return,
        };
        let end=Instant::now()+Duration::from_secs(15);
        let module=unsafe {GetModuleHandleW(null())};
        assert!(!module.is_null());
        let class=WNDCLASSW {hInstance:module,lpszClassName:CLASS,lpfnWndProc:Some(proc),..Default::default()};
        assert_ne!(unsafe {RegisterClassW(&class)},0);
        let _class=OwnClass(module,CLASS);
        let root=unsafe {CreateWindowExW(WS_EX_TOPMOST,CLASS,w!("Synthetic Char Target"),
            WS_OVERLAPPEDWINDOW,485,30,340,180,null_mut(),null_mut(),module,null())};
        assert!(!root.is_null());
        let _root=OwnedWindow(root);
        let edit=unsafe {CreateWindowExW(0,w!("EDIT"),w!("old synthetic draft"),
            WS_CHILD|WS_VISIBLE|WS_TABSTOP,16,16,260,28,root,EDIT_ID as *mut c_void,module,null())};
        assert!(!edit.is_null());
        let other=unsafe {CreateWindowExW(0,w!("EDIT"),w!("untouched"),
            WS_CHILD|WS_VISIBLE|WS_TABSTOP,16,56,260,28,root,509usize as *mut c_void,module,null())};
        assert!(!other.is_null());
        unsafe {ShowWindow(root,SW_SHOW); SetForegroundWindow(root); SetFocus(if mode==1 {edit} else {other});}
        println!("CHAR_READY {} {} {}",root as usize,edit as usize,other as usize);
        std::io::stdout().flush().unwrap();

        let (tx,rx)=mpsc::sync_channel(1);
        thread::spawn(move|| {
            let mut request=String::new();
            let _=std::io::stdin().read_line(&mut request);
            let _=tx.send(request);
        });
        let mut msg=MSG::default();
        while Instant::now()<end {
            while Instant::now()<end && unsafe {PeekMessageW(&mut msg,null_mut(),0,0,PM_REMOVE)}!=0 {
                unsafe {TranslateMessage(&msg); DispatchMessageW(&msg);}
            }
            if let Ok(request)=rx.try_recv() {
                if request.is_empty() {return;} // Parent dropped its pipe while stopping.
                assert_eq!(request.trim(),"read");
                // The parent posts all units before writing "read". The pipe may
                // signal just after the first drain, so drain again before observing.
                while Instant::now()<end && unsafe {PeekMessageW(&mut msg,null_mut(),0,0,PM_REMOVE)}!=0 {
                    unsafe {TranslateMessage(&msg); DispatchMessageW(&msg);}
                }
                let mut buffer=[0u16;64];
                let mut n=0;
                // Only this child reads text, only from the synthetic edit it owns.
                assert_ne!(unsafe {SendMessageTimeoutW(edit,WM_GETTEXT,buffer.len(),
                    buffer.as_mut_ptr() as isize,SMTO_ABORTIFHUNG,250,&mut n)},0);
                assert!(n<buffer.len());
                println!("CHAR_VALUE {:?}",&buffer[..n]);
                buffer.fill(0);
                n=0;
                assert_ne!(unsafe {SendMessageTimeoutW(other,WM_GETTEXT,buffer.len(),
                    buffer.as_mut_ptr() as isize,SMTO_ABORTIFHUNG,250,&mut n)},0);
                assert!(n<buffer.len());
                println!("CHAR_OTHER {:?}",&buffer[..n]);
                std::io::stdout().flush().unwrap();
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("synthetic child deadline");
    }

    fn child_line(rx: &mpsc::Receiver<String>, prefix: &str, end: Instant) -> String {
        while let Ok(line)=rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if let Some(tail)=line.strip_prefix(prefix) {return tail.to_owned();}
            if Instant::now()>=end {break;}
        }
        panic!("synthetic child did not report {prefix}");
    }

    #[test]
    #[ignore = "creates only parent and child synthetic Win32 controls"]
    fn window_action_native_chars_replace_only_checked_child_edit() { native_chars_from("1"); }

    #[test]
    #[ignore = "creates only parent and child synthetic Win32 controls"]
    fn window_action_native_chars_follow_focus_from_another_child_edit() { native_chars_from("2"); }

    fn native_chars_from(mode:&str) {
        let end=Instant::now()+Duration::from_secs(15);
        let stop=Arc::new(AtomicBool::new(false));
        let (tx,rx)=mpsc::sync_channel(1);
        let worker=thread::spawn({let stop=Arc::clone(&stop); move||fixture_window(end,stop,tx,true)});
        let fixture=Fixture{stop,worker:Some(worker)};
        let [own_root,_,own_edit,..]=rx.recv_timeout(Duration::from_secs(3)).expect("own synthetic window");
        let a=NativeAction;
        let own=a.focus_window(own_root,end).expect("own synthetic focus");
        assert_eq!((own.hwnd,own.root,own.pid),(own_edit,own_root,std::process::id()));
        assert_eq!(checked_char_target(&a,own_root,own.pid,end),Err(Reason::TargetChanged));
        let unchanged=OWN_EDIT_CHANGED.load(Ordering::SeqCst);

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child=TextChild(Command::new(std::env::current_exe().unwrap())
            .args([TEXT_TEST,"--exact","--ignored","--nocapture"])
            .env(TEXT_HELPER,mode).creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped()).stdout(Stdio::piped())
            .spawn().expect("spawn this test binary as the synthetic edit helper"));
        let stdout=child.0.stdout.take().unwrap();
        let (tx,rx)=mpsc::channel();
        thread::spawn(move|| {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {break;}
            }
        });
        let line=child_line(&rx,"CHAR_READY ",end);
        let handles=line.split_whitespace().map(|s|s.parse::<usize>().unwrap()).collect::<Vec<_>>();
        let [root,edit,other]: [usize;3]=handles.try_into().unwrap();
        let pid=child.0.id();
        let ctx=Context::new(end).unwrap();
        let element=ctx.root(edit,end).expect("synthetic child edit");
        assert_eq!(a.pid(&element,end),Ok(pid));
        assert_eq!(a.kind(&element,end),Ok(EDIT));
        let ready=a.ready_text(element,end).unwrap_or_else(|r|panic!("synthetic Edit TextPattern: {r:?}"));
        let target=checked_char_target(&a,root,pid,end).expect("checked synthetic focus");
        assert_eq!(a.front(root),Ok(true),"synthetic child must be foreground");
        assert_eq!(target,if mode=="1" {edit} else {other});
        // The real interface slots used for combo boxes: focus is readable, and a plain Edit links to nothing.
        let focused=a.focused(&ctx,end).unwrap().expect("synthetic focused element");
        let expected=ctx.root(target,end).unwrap();
        assert_eq!(a.same_element(&ctx,&focused,&expected,end),Ok(true));
        assert!(a.controlled(a.text_element(&ready),end).unwrap().is_empty());
        // Both synthetic Edit children are found, the approved one among them.
        let fields=a.text_fields(&ctx,root,end).unwrap();
        assert_eq!(fields.len(),2);
        // The search includes its own starting element: an Edit window finds itself.
        let own=a.text_fields(&ctx,edit,end).unwrap();
        assert_eq!(own.len(),1);
        assert_eq!(a.same_element(&ctx,&own[0],&ctx.root(edit,end).unwrap(),end),Ok(true));
        assert_eq!(fields.iter().filter(|f| a.same_element(&ctx,f,a.text_element(&ready),end)==Ok(true)).count(),1);
        let mut note=StopNote::at("test");
        send_chars(&a,&ctx,&ready,CharTarget{root,pid,candidate:target,document:false,combo:false},FIXTURE_TEXT,end,&mut note)
            .unwrap_or_else(|r|panic!("synthetic child stopped at {}: {r:?}",note.site));

        writeln!(child.0.stdin.as_mut().unwrap(),"read").unwrap();
        let value=child_line(&rx,"CHAR_VALUE ",end);
        assert_eq!(value,format!("{:?}",FIXTURE_TEXT.encode_utf16().collect::<Vec<_>>()));
        assert_eq!(child_line(&rx,"CHAR_OTHER ",end),format!("{:?}","untouched".encode_utf16().collect::<Vec<_>>()));
        assert_eq!(OWN_EDIT_CHANGED.load(Ordering::SeqCst),unchanged);
        drop(fixture);
    }

    struct OwnedWindow(HWND);
    impl Drop for OwnedWindow {
        fn drop(&mut self) { unsafe {DestroyWindow(self.0);} }
    }

    struct OwnClass(*mut c_void,*const u16);
    impl Drop for OwnClass {
        fn drop(&mut self) { unsafe {UnregisterClassW(self.1,self.0);} }
    }

    struct Fixture {
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true,Ordering::Release);
            // Wait briefly: the next fixture registers the same window class.
            // Never block unwinding on an OS call; the worker has its own deadline.
            let until=Instant::now()+Duration::from_secs(2);
            while self.worker.as_ref().is_some_and(|h|!h.is_finished()) && Instant::now()<until {
                thread::sleep(Duration::from_millis(5));
            }
            if self.worker.as_ref().is_some_and(|h|h.is_finished()) {
                let _ = self.worker.take().unwrap().join();
            }
        }
    }

    fn fixture_window(end: Instant, stop: Arc<AtomicBool>, tx: mpsc::SyncSender<[usize;8]>, active: bool) {
        let module = unsafe {GetModuleHandleW(null())};
        if module.is_null() { return; }
        let name = if active {ACTIVE_CLASS} else {CLASS};
        let class = WNDCLASSW {hInstance:module,lpszClassName:name,lpfnWndProc:Some(proc),..Default::default()};
        if unsafe {RegisterClassW(&class)} == 0 { return; }
        let _class = OwnClass(module,name);
        let style = WS_EX_TOPMOST | if active {0} else {WS_EX_NOACTIVATE};
        let root = unsafe {CreateWindowExW(style,name,w!("Synthetic UIA"),
            WS_OVERLAPPEDWINDOW,30,30,430,380,null_mut(),null_mut(),module,null())};
        if root.is_null() { return; }
        let _root = OwnedWindow(root);
        let child = |class,title,style,x,y,width,height,id| unsafe {
            CreateWindowExW(0,class,title,WS_CHILD|WS_VISIBLE|WS_TABSTOP|style,
                x,y,width,height,root,id as *mut c_void,module,null())
        };
        let button = child(w!("BUTTON"),w!("Synthetic button"),0,16,16,150,30,BUTTON_ID);
        let edit = child(w!("EDIT"),w!(""),0,16,56,180,26,EDIT_ID);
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
        unsafe {
            if active {
                ShowWindow(root,SW_SHOW);
                SetForegroundWindow(root);
                SetFocus(edit);
            } else {
                ShowWindow(root,SW_SHOWNOACTIVATE);
            }
        }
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
        let worker=thread::spawn({let stop=Arc::clone(&stop); move ||fixture_window(end,stop,tx,false)});
        let mut fixture=Fixture{stop,worker:Some(worker)};
        let [_root,button,edit,pass,readonly,list,caption,combo]=rx.recv_timeout(Duration::from_secs(3)).expect("synthetic window");
        let a=NativeAction;
        {
            let ctx=Context::new(end).unwrap();
            let click=Operation::Click;
            let set=Operation::SetText("動作確認".into());
            let button=ctx.root(button,end).unwrap();
            assert_eq!(a.kind(&button,end),Ok(BUTTON));
            let edit_id = a.runtime_id(&ctx.root(edit,end).unwrap(),end).unwrap();
            assert!(!edit_id.is_empty());
            assert_eq!(a.runtime_id(&ctx.root(edit,end).unwrap(),end).unwrap(),edit_id);
            assert_ne!(a.runtime_id(&button,end).unwrap(),edit_id);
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
            }
            let combo_element=ctx.root(combo,end).unwrap();
            let combo_again=ctx.root(combo,end).unwrap();
            let edit_element=ctx.root(edit,end).unwrap();
            assert_eq!(a.same_element(&ctx,&combo_element,&combo_again,end),Ok(true));
            assert_eq!(a.same_element(&ctx,&combo_element,&edit_element,end),Ok(false));
            assert_eq!(a.kind(&combo_element,end),Ok(COMBO_BOX));
            assert!(allows(&set,a.facts(&combo_element,COMBO_BOX,&set,end).unwrap()));
            assert!(!allows(&click,a.facts(&combo_element,COMBO_BOX,&click,end).unwrap()));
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
