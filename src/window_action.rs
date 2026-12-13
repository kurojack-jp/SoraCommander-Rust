//! Window-action core. The caller owns approval, deadlines and worker admission.
mod uia;
pub(crate) use uia::enabled_without_popup;

use crate::{
    broker_link::OwnerEvidence,
    screen_capture::{CaptureError, Observed, Rect, WindowState},
};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    sync::{Arc, atomic::{AtomicU8, Ordering}},
    time::{Duration, Instant},
};

const PATCH_EDGE: usize = 96;
const TILE_EDGE: usize = 12;
const MAX_DESCENDANTS: usize = 4_000;
const POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction { Up, Down }

pub(crate) enum Operation {
    Click,
    Scroll(Direction),
    SetText(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    TargetChanged, OtherWindow, NotInFront, PointRefused, NotSupported, TextRefused,
    Timeout, Unavailable, Stopped,
}

impl Reason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::TargetChanged => "TARGET_CHANGED",
            Self::OtherWindow => "OTHER_WINDOW",
            Self::NotInFront => "NOT_IN_FRONT",
            Self::PointRefused => "POINT_REFUSED",
            Self::NotSupported => "NOT_SUPPORTED",
            Self::TextRefused => "TEXT_REFUSED",
            Self::Timeout => "TIMEOUT",
            Self::Unavailable => "UNAVAILABLE",
            Self::Stopped => "STOPPED",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery { Sent, Unknown, NotStarted(Reason) }

// Diagnostic data contains no app, input text, pixels, or raw process identifiers.
pub(crate) struct StopNote {
    pub(crate) site: &'static str,
    raised: bool,
    attempts: u8,
    detail: StopDetail,
    progress: Option<Arc<StopProgress>>,
}

// A sleeping or stuck worker still has one terminal result. Share only its
// completed diagnostic steps, without locking or exposing any captured data.
#[derive(Default)]
pub(crate) struct StopProgress(AtomicU8);

impl StopProgress {
    const RAISED: u8 = 1;
    const COMPARED: u8 = 2;

    pub(crate) fn snapshot(&self, site: &'static str) -> StopNote {
        let flags=self.0.load(Ordering::Relaxed);
        StopNote { raised:flags & Self::RAISED != 0,
            attempts:u8::from(flags & Self::COMPARED != 0), ..StopNote::at(site) }
    }
}

enum StopDetail {
    None,
    Capture(CaptureError),
    State {
        fields: u8,
        window: [Rect; 2],
        client: [Rect; 2],
        dpi: [u32; 2],
    },
    Patch(u64),
}

impl StopNote {
    pub(crate) fn at(site: &'static str) -> Self {
        Self { site, raised: false, attempts: 0, detail: StopDetail::None, progress: None }
    }

    pub(crate) fn tracking(site: &'static str, progress: Arc<StopProgress>) -> Self {
        Self { progress: Some(progress), ..Self::at(site) }
    }

    pub(crate) fn worker_panicked(&mut self) {
        self.site="worker_panic";
        self.detail=StopDetail::None;
    }

    fn mark_raised(&mut self) {
        self.raised=true;
        if let Some(progress)=&self.progress { progress.0.fetch_or(StopProgress::RAISED,Ordering::Relaxed); }
    }

    fn compare_state(
        &mut self, before: &WindowState, after: &WindowState, owner_changed: bool,
    ) -> Result<(), Reason> {
        if !owner_changed && before == after { return Ok(()); }
        let fields = [before.hwnd != after.hwnd, before.pid != after.pid,
            before.created != after.created, before.window != after.window,
            before.client != after.client, before.dpi != after.dpi, owner_changed];
        let fields = fields.into_iter().enumerate()
            .fold(0, |mask, (i, changed)| mask | (u8::from(changed) << i));
        self.detail = StopDetail::State { fields, window: [before.window,after.window],
            client: [before.client,after.client], dpi: [before.dpi,after.dpi] };
        Err(Reason::TargetChanged)
    }

    fn compare_patch(&mut self, before: &Patch, after: &Patch) -> Result<(), Reason> {
        let matches=before.matches(after);
        self.attempts = 1; // Each path performs at most one comparison.
        if let Some(progress)=&self.progress { progress.0.fetch_or(StopProgress::COMPARED,Ordering::Relaxed); }
        if matches { return Ok(()); }
        let mask = before.tiles.iter().zip(&after.tiles).enumerate()
            .fold(0, |mask, (i, (a,b))| mask | (u64::from(a != b) << i));
        self.detail = StopDetail::Patch(mask);
        Err(Reason::TargetChanged)
    }

    pub(crate) fn line<'a>(&'a self, reason: &'a str, id: &'a str, elapsed: Duration)
        -> impl fmt::Display + 'a
    {
        let action = id.get(..8).filter(|s| s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')));
        fmt::from_fn(move |f| {
            write!(f, "[DIAG] window_action stop={reason} site={}", self.site)?;
            match &self.detail {
                StopDetail::None => {}
                StopDetail::Capture(error) => write!(f, "_{error:?}")?,
                StopDetail::State { fields, window, client, dpi } => {
                    write!(f, " changed=")?;
                    let mut separator = "";
                    for (i, name) in ["hwnd","pid","created","window","client","dpi","owner"].iter().enumerate() {
                        if fields & (1 << i) != 0 {
                            write!(f, "{separator}{name}")?;
                            separator = ",";
                        }
                    }
                    for (i, name, [before,after]) in [(3,"window",window),(4,"client",client)] {
                        if fields & (1 << i) != 0 {
                            let [a,b,c,d] = before.0;
                            let [e,g,h,j] = after.0;
                            write!(f, " {name}={a},{b},{c},{d}:{e},{g},{h},{j}")?;
                        }
                    }
                    if fields & (1 << 5) != 0 {
                        write!(f, " dpi={}:{}", dpi[0],dpi[1])?;
                    }
                }
                StopDetail::Patch(mask) => write!(f, " tiles={} mask={mask:016x}", mask.count_ones())?,
            }
            write!(f, " raised={} attempts={} ms={}", u8::from(self.raised), self.attempts, elapsed.as_millis())?;
            if let Some(action) = action { write!(f, " action={action}")?; }
            Ok(())
        })
    }
}

pub(crate) type Point = [i32; 2];

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Patch {
    pub(crate) origin: [u32; 2], // Physical pixels in the window picture.
    pub(crate) tiles: [[u8; 8]; 64],
}
impl Patch {
    fn matches(&self, other: &Self) -> bool {
        self.origin == other.origin
            && self.tiles.iter().zip(&other.tiles).filter(|(a,b)| a != b).take(7).count() <= 6
    }
}

pub(crate) struct Preview {
    pub(crate) rgb: Vec<u8>,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) point: [usize; 2],
}

pub(crate) struct Target {
    pub(crate) owner: OwnerEvidence,
    pub(crate) state: WindowState,
    pub(crate) picture: [u32; 2],
    pub(crate) point: [u32; 2],
    pub(crate) patch: Patch,
}

pub(crate) struct Inspection<P> {
    app: String,
    operation: Operation,
    point: Point,
    observed: Observed<P>,
    patch: Patch,
    preview: Preview,
}

impl<P> Inspection<P> {
    #[cfg(test)]
    pub(crate) fn state(&self) -> &WindowState { &self.observed.state }
    pub(crate) fn preview(&self) -> &Preview { &self.preview }
    pub(crate) fn operation(&self) -> &Operation { &self.operation }
}

pub(crate) fn inspect_target(
    app: &str, target: &Target, operation: Operation, deadline: Instant, stop: &mut StopNote,
) -> Result<Inspection<std::os::windows::io::OwnedHandle>, Reason> {
    inspect_diagnosed(&uia::NativeAction, app, target, operation, deadline, stop)
}

pub(crate) fn deliver(
    inspected: Inspection<std::os::windows::io::OwnedHandle>, deadline: Instant,
    issue: impl FnOnce() -> bool, stop: &mut StopNote,
) -> Delivery {
    deliver_diagnosed(&uia::NativeAction, inspected, deadline, issue, stop)
}

fn text_size(text: &str) -> bool { text.len() <= 512 }

fn allowed_char(c: char) -> bool {
    matches!(u32::from(c),
        0x20..=0x7e | 0x3001..=0x3002 | 0x3005 | 0x300c..=0x300f |
        0x3041..=0x3096 | 0x309d..=0x309e | 0x30a1..=0x30fe |
        0x4e00..=0x9fff | 0x20000..=0x2a6df | 0xff01..=0xff5e)
}

pub(crate) fn valid_text(text: &str) -> bool {
    !text.is_empty() && text_size(text) && text.chars().count() <= 128
        && text.chars().all(allowed_char) && text.bytes().any(|b| b != b' ')
}

pub(crate) fn physical_point(window: Rect, picture: [u32; 2], point: [u32; 2]) -> Option<Point> {
    fn axis(start: i32, end: i32, image: u32, p: u32) -> Option<i32> {
        let extent = i64::from(end).checked_sub(i64::from(start))?;
        if extent <= 0 || p >= image { return None; }
        let num = i64::from(p).checked_mul(2)?.checked_add(1)?.checked_mul(extent)?;
        let den = i64::from(image).checked_mul(2)?;
        i32::try_from(i64::from(start).checked_add(num.checked_div(den)?)?).ok()
    }
    let [l,t,r,b] = window.0;
    Some([axis(l,r,picture[0],point[0])?, axis(t,b,picture[1],point[1])?])
}

struct Frame<'a> {
    bgra: &'a [u8],
    size: [usize; 2],
    point: [usize; 2],
    client: [usize; 4], // Bounds in the original window bitmap, right/bottom exclusive.
}

impl<'a> Frame<'a> {
    fn new(bgra: &'a [u8], window: Rect, client: Rect, point: Point) -> Option<Self> {
        let (w,h) = window.size().ok()?;
        if !window.contains_rect(client) { return None; }
        let [l,t,_,_] = window.0;
        let offset = |coord, start| usize::try_from(i64::from(coord) - i64::from(start)).ok();
        let [cl,ct,cr,cb] = client.0;
        let client = [offset(cl,l)?,offset(ct,t)?,offset(cr,l)?,offset(cb,t)?];
        let x = offset(point[0],l)?;
        let y = offset(point[1],t)?;
        (x < w && y < h && bgra.len() == w.checked_mul(h)?.checked_mul(4)?)
            .then_some(Self { bgra, size: [w,h], point: [x,y], client })
    }

    fn origin(&self, w: usize, h: usize) -> [usize; 2] {
        [self.point[0].saturating_sub(w/2).min(self.size[0]-w),
         self.point[1].saturating_sub(h/2).min(self.size[1]-h)]
    }

    fn rgb(&self, x: usize, y: usize) -> [u8; 3] {
        let i = (y*self.size[0]+x)*4;
        [self.bgra[i+2], self.bgra[i+1], self.bgra[i]]
    }

    fn patch(&self) -> Option<Patch> {
        let [l,t,r,b] = self.client;
        let [px,py] = self.point;
        if r-l < PATCH_EDGE || b-t < PATCH_EDGE || !(l..r).contains(&px) || !(t..b).contains(&py) {
            return None;
        }
        let x = px.saturating_sub(PATCH_EDGE/2).clamp(l,r-PATCH_EDGE);
        let y = py.saturating_sub(PATCH_EDGE/2).clamp(t,b-PATCH_EDGE);
        let tiles = std::array::from_fn(|i| {
            let mut hash = Sha256::new();
            hash.update(b"sora-window-action-tile-v1\0");
            hash.update([i as u8]);
            let tx = x + (i%8)*TILE_EDGE;
            let ty = y + (i/8)*TILE_EDGE;
            for j in ty..ty+TILE_EDGE {
                for k in tx..tx+TILE_EDGE { hash.update(self.rgb(k,j)); }
            }
            hash.finalize()[..8].try_into().expect("SHA-256 prefix")
        });
        Some(Patch { origin: [x as u32,y as u32], tiles })
    }

    fn preview(&self) -> Preview {
        let (width,height) = (self.size[0].min(640), self.size[1].min(240));
        let [x,y] = self.origin(width,height);
        let mut rgb = Vec::with_capacity(width*height*3);
        for j in y..y+height {
            for k in x..x+width { rgb.extend(self.rgb(k,j)); }
        }
        Preview { rgb, width, height, point: [self.point[0]-x,self.point[1]-y] }
    }
}

pub(crate) fn picture_patch(bgra: &[u8], window: Rect, client: Rect, point: Point) -> Option<Patch> {
    Frame::new(bgra, window, client, point)?.patch()
}

#[derive(Clone, Copy)]
struct ScrollItem { rect: Rect, offscreen: Option<bool>, supported: bool }

fn choose_scroll(list: &[ScrollItem], point: Point, dir: Direction) -> Option<usize> {
    let [x,y] = point;
    list.iter().enumerate().filter_map(|(i,item)| {
        let [l,t,r,b] = item.rect.0;
        if item.offscreen != Some(true) || !item.supported || l >= r || t >= b || !(l..r).contains(&x) {
            return None;
        }
        let position = match dir {
            Direction::Down if t >= y => i64::from(t),
            Direction::Up if b <= y => -i64::from(b),
            _ => return None,
        };
        let area = (i128::from(r)-i128::from(l)) * (i128::from(b)-i128::from(t));
        Some((position,area,i))
    }).min().map(|(_,_,i)| i)
}

const BUTTON: i32 = 50000;
const COMBO_BOX: i32 = 50003;
const EDIT: i32 = 50004;
const HYPERLINK: i32 = 50005;
const LIST_ITEM: i32 = 50007;
const MENU_ITEM: i32 = 50011;
const TAB_ITEM: i32 = 50019;
const TEXT: i32 = 50020;
const GROUP: i32 = 50026;
const PANE: i32 = 50033;

fn click_kind(kind: i32) -> bool {
    matches!(kind, BUTTON | HYPERLINK | MENU_ITEM | LIST_ITEM | TAB_ITEM)
}

fn contains_point(rect: Rect, [x, y]: Point) -> bool {
    let [left, top, right, bottom] = rect.0;
    left <= x && x < right && top <= y && y < bottom
}

#[derive(Clone, Copy)]
struct Facts {
    kind: i32,
    enabled: bool,
    password: Option<bool>,
    invoke: bool,
    value: bool,
    read_only: Option<bool>,
}

fn allows(op: &Operation, f: Facts) -> bool {
    match op {
        Operation::Click => click_kind(f.kind)
            && f.enabled && f.invoke && f.password != Some(true),
        Operation::SetText(_) => matches!(f.kind, EDIT | COMBO_BOX) && f.enabled && f.value
            && f.read_only == Some(false) && f.password == Some(false),
        Operation::Scroll(_) => f.password != Some(true),
    }
}

trait Backend {
    type Process;
    type Pixels: AsRef<[u8]>;
    type Context;
    type Element;
    type Ready;

    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
    fn prepare(&self, deadline: Instant) -> Result<Self::Context, Reason>;
    fn observe(&self, app: &str) -> Result<Observed<Self::Process>, CaptureError>;
    fn draw(&self, o: &Observed<Self::Process>, size: (usize,usize)) -> Result<Self::Pixels, CaptureError>;
    fn enabled_without_popup(&self, hwnd: usize) -> Result<bool, Reason>;
    fn front(&self, hwnd: usize) -> Result<bool, Reason>;
    fn raise(&self, hwnd: usize) -> Result<(), Reason>;
    fn warm(&self, ctx: &Self::Context, hwnd: usize, deadline: Instant) -> Result<(), Reason>;
    fn point_root(&self, point: Point, deadline: Instant) -> Result<usize, Reason>;
    fn client_hit(&self, hwnd: usize, point: Point, deadline: Instant) -> Result<bool, Reason>;
    fn element(&self, ctx: &Self::Context, point: Point, deadline: Instant) -> Result<Self::Element, Reason>;
    fn pid(&self, e: &Self::Element, deadline: Instant) -> Result<u32, Reason>;
    fn kind(&self, e: &Self::Element, deadline: Instant) -> Result<i32, Reason>;
    fn same_element(&self, ctx: &Self::Context, first: &Self::Element, second: &Self::Element, end: Instant)
        -> Result<bool, Reason>;
    fn parent(&self, ctx: &Self::Context, e: &Self::Element, end: Instant) -> Result<Option<Self::Element>, Reason>;
    fn rect(&self, e: &Self::Element, end: Instant) -> Result<Rect, Reason>;
    fn facts(&self, e: &Self::Element, kind: i32, op: &Operation, deadline: Instant) -> Result<Facts, Reason>;
    fn items(&self, ctx: &Self::Context, hwnd: usize, deadline: Instant)
        -> Result<Vec<(ScrollItem, Self::Element)>, Reason>;
    fn ready(&self, e: &Self::Element, op: &Operation, deadline: Instant) -> Result<Self::Ready, Reason>;
    fn send(&self, ready: Self::Ready) -> bool;
}

fn capture_reason(e: CaptureError) -> Reason {
    match e {
        CaptureError::WindowNotFound | CaptureError::WindowNotUnique |
        CaptureError::WindowMinimized | CaptureError::WindowChanged => Reason::TargetChanged,
        CaptureError::CaptureTimeout => Reason::Timeout,
        _ => Reason::Unavailable,
    }
}

fn step<T>(b: &impl Backend, deadline: Instant, f: impl FnOnce() -> Result<T, Reason>) -> Result<T, Reason> {
    if b.now() >= deadline { return Err(Reason::Timeout); }
    let ret = f();
    if b.now() >= deadline { return Err(Reason::Timeout); }
    ret
}

fn capture_step<T>(
    b: &impl Backend, end: Instant, stop: &mut StopNote, f: impl FnOnce() -> Result<T, CaptureError>,
) -> Result<T, Reason> {
    step(b,end,|| f().map_err(|error| {
        stop.detail = StopDetail::Capture(error);
        capture_reason(error)
    }))
}

fn inspect_diagnosed<B: Backend>(
    b: &B, app: &str, target: &Target, operation: Operation, end: Instant, stop: &mut StopNote,
) -> Result<Inspection<B::Process>, Reason> {
    stop.site = "inspect_text";
    if let Operation::SetText(text) = &operation {
        if !valid_text(text) { return Err(Reason::TextRefused); }
    }
    stop.site = "inspect_prepare";
    let ctx = step(b,end,|| b.prepare(end))?;
    stop.site = "inspect_capture";
    let first = capture_step(b,end,stop,|| b.observe(app))?;
    stop.site = "inspect_point";
    let point = physical_point(first.state.window,target.picture,target.point).ok_or(Reason::PointRefused)?;
    stop.site = "inspect_size";
    let size = first.state.window.size().map_err(capture_reason)?;
    stop.site = "inspect_capture";
    let pixels = capture_step(b,end,stop,|| b.draw(&first,size))?;
    let second = capture_step(b,end,stop,|| b.observe(app))?;
    stop.site = "inspect_state_pair";
    stop.compare_state(&first.state,&second.state,first.owner != second.owner)?;
    stop.site = "inspect_popup";
    if !step(b,end,|| b.enabled_without_popup(first.state.hwnd))? { return Err(Reason::OtherWindow); }
    stop.site = "inspect_state_vs_picture";
    stop.compare_state(&target.state,&first.state,target.owner != first.owner)?;
    stop.site = "inspect_point";
    let patch = picture_patch(pixels.as_ref(),first.state.window,first.state.client,point)
        .ok_or(Reason::PointRefused)?;
    stop.site = "inspect_patch_vs_picture";
    stop.compare_patch(&target.patch,&patch)?;
    let preview = Frame::new(pixels.as_ref(),first.state.window,first.state.client,point)
        .ok_or(Reason::PointRefused)?.preview();
    stop.site = "inspect_warm";
    let warm = step(b,end,|| b.warm(&ctx,first.state.hwnd,end));
    if warm == Err(Reason::Timeout) { return Err(Reason::Timeout); }
    Ok(Inspection { app: app.to_owned(), operation, point, observed: first, patch, preview })
}

fn caption_button<B: Backend>(
    b: &B, ctx: &B::Context, mut element: B::Element, pid: u32, point: Point, end: Instant,
) -> Result<B::Element, Reason> {
    for _ in 0..3 {
        let parent = step(b,end,|| b.parent(ctx,&element,end))?.ok_or(Reason::NotSupported)?;
        if step(b,end,|| b.pid(&parent,end))? != pid { return Err(Reason::NotSupported); }
        let kind = step(b,end,|| b.kind(&parent,end))?;
        if matches!(kind, TEXT | GROUP) {
            element = parent;
            continue;
        }
        if !click_kind(kind) { return Err(Reason::NotSupported); }
        // The first clickable kind decides, even when it cannot actually be pressed.
        let rect = step(b,end,|| b.rect(&parent,end))?;
        if !contains_point(rect,point) { return Err(Reason::NotSupported); }
        let facts = step(b,end,|| b.facts(&parent,kind,&Operation::Click,end))?;
        if !allows(&Operation::Click,facts) { return Err(Reason::NotSupported); }
        return Ok(parent);
    }
    Err(Reason::NotSupported)
}

fn deliver_diagnosed<B: Backend>(
    b: &B, inspected: Inspection<B::Process>, end: Instant, issue: impl FnOnce() -> bool,
    stop: &mut StopNote,
) -> Delivery {
    let mut preflight = || -> Result<(B::Ready, B::Context), Reason> {
        stop.site = "deliver_prepare";
        let ctx = step(b,end,|| b.prepare(end))?;
        stop.site = "deliver_capture";
        let o = capture_step(b,end,stop,|| b.observe(&inspected.app))?;
        stop.site = "deliver_state_start";
        stop.compare_state(&inspected.observed.state,&o.state,inspected.observed.owner != o.owner)?;
        let hwnd = o.state.hwnd;
        stop.site = "deliver_popup";
        if !step(b,end,|| b.enabled_without_popup(hwnd))? { return Err(Reason::OtherWindow); }
        stop.site = "deliver_activate";
        if !step(b,end,|| b.front(hwnd))? {
            let until = b.now().checked_add(Duration::from_secs(1)).unwrap_or(end).min(end);
            step(b,until,|| {
                b.raise(hwnd)?;
                stop.mark_raised();
                Ok(())
            }).map_err(|e| activation_failure(e,until,end))?;
            loop {
                let front = step(b,until,|| b.front(hwnd)).map_err(|e| activation_failure(e,until,end))?;
                if front { break; }
                step(b,until,|| { b.sleep(POLL.min(until.saturating_duration_since(b.now()))); Ok(()) })
                    .map_err(|e| activation_failure(e,until,end))?;
            }
        }
        stop.site = "deliver_size";
        let size = o.state.window.size().map_err(capture_reason)?;
        stop.site = "deliver_capture";
        let pixels = capture_step(b,end,stop,|| b.draw(&o,size))?;
        stop.site = "deliver_point";
        let patch = picture_patch(pixels.as_ref(),o.state.window,o.state.client,inspected.point).ok_or(Reason::PointRefused)?;
        stop.site = if stop.raised { "deliver_patch_after_raise" } else { "deliver_patch_no_raise" };
        stop.compare_patch(&inspected.patch,&patch)?;
        stop.site = "deliver_capture";
        let after_draw = capture_step(b,end,stop,|| b.observe(&inspected.app))?;
        stop.site = "deliver_state_after_draw";
        stop.compare_state(&o.state,&after_draw.state,o.owner != after_draw.owner)?;
        drop(after_draw);
        stop.site = "deliver_hit_test";
        if step(b,end,|| b.point_root(inspected.point,end))? != hwnd
            || !step(b,end,|| b.client_hit(hwnd,inspected.point,end))?
        { return Err(Reason::PointRefused); }

        let op = &inspected.operation;
        let confirm = matches!(op, Operation::Click | Operation::SetText(_));
        let until = b.now().checked_add(Duration::from_secs(2)).unwrap_or(end).min(end);
        let mut retrying = false;
        let mut previous: Option<(B::Element, i32)> = None;
        let retry_error = |e| if e == Reason::Timeout && until < end { Reason::NotSupported } else { e };
        stop.site = "deliver_element";
        let (element, kind) = loop {
            let cap = if retrying { until } else { end };
            let get = || -> Result<_,Reason> {
                let element = step(b,cap,|| b.element(&ctx,inspected.point,cap))?;
                if step(b,cap,|| b.pid(&element,cap))? != o.state.pid { return Err(Reason::PointRefused); }
                let kind = step(b,cap,|| b.kind(&element,cap))?;
                Ok((element,kind))
            };
            let (element,kind) = get().map_err(|e| if retrying { retry_error(e) } else { e })?;
            if kind == PANE {
                previous = None;
            } else if !confirm {
                break (element,kind);
            } else {
                if let Some((first, first_kind)) = previous.take() {
                    if first_kind == kind && step(b,cap,|| b.same_element(&ctx,&first,&element,cap))
                        .map_err(retry_error)?
                    {
                        break (element,kind);
                    }
                }
                previous = Some((element,kind));
            }
            retrying = true;
            step(b,until,|| { b.sleep(POLL.min(until.saturating_duration_since(b.now()))); Ok(()) })
                .map_err(retry_error)?;
        };
        stop.site = "deliver_rect";
        if confirm {
            let rect = step(b,end,|| b.rect(&element,end))?;
            if !contains_point(rect,inspected.point) { return Err(Reason::NotSupported); }
        }
        stop.site = "deliver_facts";
        let facts = step(b,end,|| b.facts(&element,kind,op,end))?;
        let element = if matches!(op, Operation::Click) && kind == TEXT {
            if facts.password == Some(true) { return Err(Reason::NotSupported); }
            stop.site = "deliver_caption";
            caption_button(b,&ctx,element,o.state.pid,inspected.point,end)?
        } else {
            if !allows(op,facts) { return Err(Reason::NotSupported); }
            element
        };

        stop.site = "deliver_scroll";
        let selected = if let Operation::Scroll(dir) = op {
            let items = step(b,end,|| b.items(&ctx,hwnd,end))?;
            if items.len() > MAX_DESCENDANTS { return Err(Reason::NotSupported); }
            let geometry: Vec<_> = items.iter().map(|(item,_)| *item).collect();
            let idx = choose_scroll(&geometry,inspected.point,*dir).ok_or(Reason::NotSupported)?;
            let (_,selected) = items.into_iter().nth(idx).ok_or(Reason::NotSupported)?;
            // Do not search past a chosen element belonging to another process.
            if step(b,end,|| b.pid(&selected,end))? != o.state.pid { return Err(Reason::PointRefused); }
            selected
        } else { element };
        stop.site = "deliver_ready";
        let ready = step(b,end,|| b.ready(&selected,op,end))?;
        drop(selected);
        stop.site = "deliver_capture";
        let after_ready = capture_step(b,end,stop,|| b.observe(&inspected.app))?;
        stop.site = "deliver_state_after_ready";
        stop.compare_state(&o.state,&after_ready.state,o.owner != after_ready.owner)?;
        drop(after_ready);
        stop.site = "deliver_front";
        if !step(b,end,|| b.front(hwnd))? { return Err(Reason::NotInFront); }
        Ok((ready,ctx))
    };
    let (ready,_ctx) = match preflight() {
        Ok(pair) => pair,
        Err(reason) => return Delivery::NotStarted(reason),
    };
    // _ctx outlives the prepared COM call; on early stop release the call first.
    stop.site = "deliver_deadline";
    if b.now() >= end {
        drop(ready);
        return Delivery::NotStarted(Reason::Timeout);
    }
    stop.site = "deliver_issue";
    if !issue() {
        drop(ready);
        return Delivery::NotStarted(Reason::Stopped);
    }
    if b.send(ready) { Delivery::Sent } else { Delivery::Unknown }
}

fn activation_failure(e: Reason, cap: Instant, end: Instant) -> Reason {
    if e == Reason::Timeout && cap < end { Reason::NotInFront } else { e }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell,RefCell};

    fn inspect_with<B: Backend>(b: &B, app: &str, target: &Target, op: Operation, end: Instant)
        -> Result<Inspection<B::Process>, Reason>
    {
        inspect_diagnosed(b,app,target,op,end,&mut StopNote::at("inspect"))
    }

    fn deliver_with<B: Backend>(b: &B, inspected: Inspection<B::Process>, end: Instant,
        issue: impl FnOnce() -> bool) -> Delivery
    {
        deliver_diagnosed(b,inspected,end,issue,&mut StopNote::at("deliver"))
    }

    fn owner() -> OwnerEvidence {
        OwnerEvidence { sid:"fixture".into(),session:1,authentication_id:(2,3),active:true,unlocked:true }
    }

    fn state() -> WindowState {
        WindowState { hwnd:1,pid:7,created:11,window:Rect([-8,-1088,120,-960]),
            client:Rect([-8,-1088,120,-960]),dpi:96 }
    }
    fn target() -> Target {
        let state = state();
        let point = [18,20];
        let physical = physical_point(state.window,[128,128],point).unwrap();
        let patch = picture_patch(&vec![0;128*128*4],state.window,state.client,physical).unwrap();
        Target { owner:owner(),state,picture:[128,128],point,patch }
    }
    fn facts(kind: i32) -> Facts {
        Facts {kind, enabled:true,password:Some(false),invoke:true,value:true,read_only:Some(false)}
    }
    fn item(rect:[i32;4]) -> ScrollItem {
        ScrollItem {rect:Rect(rect),offscreen:Some(true),supported:true}
    }

    #[test]
    fn text_character_and_size_boundaries() {
        for (first,last) in [(0x20,0x7e),(0x3001,0x3002),(0x3005,0x3005),(0x300c,0x300f),
            (0x3041,0x3096),(0x309d,0x309e),(0x30a1,0x30fe),(0x4e00,0x9fff),
            (0x20000,0x2a6df),(0xff01,0xff5e)] {
            for n in [first,last] { assert!(valid_text(&format!("A{}",char::from_u32(n).unwrap()))); }
            for n in [first-1,last+1] { assert!(!allowed_char(char::from_u32(n).unwrap())); }
        }
        assert!(valid_text(&"a".repeat(128)));
        assert!(!valid_text(&"a".repeat(129)));
        let all = "\u{20000}".repeat(128);
        assert_eq!(all.len(),512);
        assert!(valid_text(&all));
        let one_more = all + "a";
        assert_eq!(one_more.len(),513);
        assert!(!text_size(&one_more)); // 513 bytes also exceeds the 128-scalar cap.
        assert!(!valid_text(&one_more));
        for s in [""," ","  ","a\nb","a\rb","a\tb","a\0","a\u{3099}","a\u{200b}","a\u{202e}","a\u{7f}"] {
            assert!(!valid_text(s), "accepted a refused input");
        }
        for s in ["１回目！","様々"," 動作確認 ","\u{2a6df}"] { assert!(valid_text(s)); }
    }

    #[test]
    fn integer_point_mapping_and_edges() {
        let same = Rect([-8,-1088,1928,-40]);
        assert_eq!(physical_point(same,[1936,1048],[18,20]),Some([10,-1068]));
        assert_eq!(physical_point(same,[1936,1048],[0,0]),Some([-8,-1088]));
        assert_eq!(physical_point(same,[1936,1048],[1935,1047]),Some([1927,-41]));
        assert_eq!(physical_point(same,[1936,1048],[1936,1047]),None);
        assert_eq!(physical_point(same,[1936,1048],[1935,1048]),None);
        assert_eq!(physical_point(same,[0,1048],[0,0]),None);
        for dpi in [120,144] {
            let s = WindowState {dpi,window:Rect([-8,-1088,12,-1058]),..state()};
            assert_eq!(physical_point(s.window,[10,10],[2,3]),Some([-3,-1078]));
        }
        assert_eq!(physical_point(Rect([i32::MIN,0,i32::MAX,1]),[u32::MAX,1],[u32::MAX-1,0]),None);
    }

    #[test]
    fn raw_tiles_compare_six_but_not_seven_and_keep_origin() {
        let mut pixels = vec![0;112*120*4];
        let r = Rect([0,0,112,120]);
        let base = picture_patch(&pixels,r,r,[0,0]).unwrap();
        assert_eq!(base.origin,[0,0]);
        pixels[3] = 123; // alpha ignored
        assert!(base == picture_patch(&pixels,r,r,[0,0]).unwrap());
        for x in 0..6 { pixels[x*12*4] = 255; }
        let six = picture_patch(&pixels,r,r,[0,0]).unwrap();
        assert!(base.matches(&six));
        pixels[6*12*4] = 255;
        assert!(!base.matches(&picture_patch(&pixels,r,r,[0,0]).unwrap()));
        assert!(!base.matches(&Patch { origin:[1,0],tiles:base.tiles }));
        assert_eq!(picture_patch(&pixels,r,r,[111,119]).unwrap().origin,[16,24]);
        assert!(picture_patch(&vec![0;95*96*4],Rect([0,0,95,96]),Rect([0,0,95,96]),[0,0]).is_none());
        assert!(picture_patch(&vec![0;96*95*4],Rect([0,0,96,95]),Rect([0,0,96,95]),[0,0]).is_none());
    }

    const INSET_WINDOW: Rect = Rect([184,-1054,1419,-120]);
    const INSET_CLIENT: Rect = Rect([192,-1054,1411,-128]);
    const INSET_POINT: Point = [222,-188];

    #[test]
    fn window_action_patch_ignores_only_non_client_pixels() {
        let (w,h) = INSET_WINDOW.size().unwrap();
        let base = vec![0;w*h*4];
        let mut frames = base.clone();
        for row in frames.chunks_exact_mut(w*4) {
            row[..8*4].fill(255);
        }
        // Equal window/client bounds reproduce the previous window-relative clamp.
        let old = picture_patch(&base,INSET_WINDOW,INSET_WINDOW,INSET_POINT).unwrap();
        let old_changed = picture_patch(&frames,INSET_WINDOW,INSET_WINDOW,INSET_POINT).unwrap();
        let mask = old.tiles.iter().zip(old_changed.tiles.iter()).enumerate()
            .fold(0u64, |mask,(i,(a,b))| mask | (u64::from(a != b) << i));
        assert_eq!(old.origin,[0,818]);
        assert_eq!((mask.count_ones(),mask),(8,0x0101_0101_0101_0101));
        assert!(!old.matches(&old_changed));

        let patch = picture_patch(&base,INSET_WINDOW,INSET_CLIENT,INSET_POINT).unwrap();
        let unchanged = picture_patch(&frames,INSET_WINDOW,INSET_CLIENT,INSET_POINT).unwrap();
        assert_eq!(patch.origin,[8,818]);
        assert!(patch.matches(&unchanged));
        for i in 0..7 {
            frames[(818*w+8+i*TILE_EDGE)*4] = 255;
        }
        assert!(!patch.matches(&picture_patch(&frames,INSET_WINDOW,INSET_CLIENT,INSET_POINT).unwrap()));
    }

    #[test]
    fn window_action_patch_refuses_outside_points_and_invalid_client_bounds() {
        let (w,h) = INSET_WINDOW.size().unwrap();
        let pixels = vec![0;w*h*4];
        for point in [[184,-188],[191,-188],[222,-128],[222,-121],[1411,-188]] {
            assert!(picture_patch(&pixels,INSET_WINDOW,INSET_CLIENT,point).is_none());
        }
        for client in [Rect([192,-248,287,-128]),Rect([192,-223,288,-128]),
                       Rect([183,-1054,1411,-128]),Rect([192,-1054,1420,-128]),
                       Rect([192,-1055,1411,-128]),Rect([192,-1054,1411,-119]),
                       Rect([192,-1054,192,-128])] {
            assert!(picture_patch(&pixels,INSET_WINDOW,client,INSET_POINT).is_none());
        }
        let exact = Rect([192,-224,288,-128]);
        assert_eq!(picture_patch(&pixels,INSET_WINDOW,exact,INSET_POINT).unwrap().origin,[8,830]);
    }

    #[test]
    fn window_action_host_wire_and_broker_inspect_agree_with_client_inset() {
        use crate::{broker_wire::window_action::Submission, screen_capture::ActionPicture};
        let (w,h) = INSET_WINDOW.size().unwrap();
        let s = WindowState { window:INSET_WINDOW,client:INSET_CLIENT,..state() };
        let pixels = vec![0;w*h*4];
        let p = [38,866];
        let b = Fake { image:Some((s.clone(),pixels.clone())),..Fake::new() };
        let picture = ActionPicture::from_capture(DIAG_ID.into(),[1235,934],s,pixels,b.now());
        assert!(picture.wire_fields([7,866]).is_none());
        let mut fields = picture.wire_fields(p).unwrap();
        fields.insert("action_id".into(),serde_json::json!(DIAG_ID));
        fields.insert("operation".into(),serde_json::json!("click"));
        let (mut target,op) = Submission::parse(&fields).unwrap().into_target(owner()).unwrap();
        let inspected = inspect_with(&b,"fixture",&target,op,b.end()).unwrap_or_else(|r|panic!("{r:?}"));
        assert_eq!(inspected.patch.origin,[8,818]);
        assert_eq!(inspected.patch.origin,target.patch.origin);
        assert_eq!(inspected.patch.tiles,target.patch.tiles);
        assert_eq!(&*b.trace.borrow(),INSPECT);

        target.point=[7,866];
        assert_eq!(inspect_with(&b,"fixture",&target,Operation::Click,b.end()).err(),Some(Reason::PointRefused));
    }

    #[test]
    fn preview_crop_and_marker_at_all_corners() {
        let mut pixels = vec![0; 720*270*4];
        let r = Rect([-8,-4,712,266]);
        for (x,y) in [(0,0),(719,0),(0,269),(719,269)] {
            let idx = (y*720+x)*4;
            pixels[idx..idx+4].copy_from_slice(&[1,2,3,255]);
            let p = Frame::new(&pixels,r,r,[x as i32-8,y as i32-4]).unwrap().preview();
            assert_eq!([p.width,p.height],[640,240]);
            assert_eq!(p.point,[if x==0 {0} else {639},if y==0 {0} else {239}]);
            let q = (p.point[1]*p.width+p.point[0])*3;
            assert_eq!(&p.rgb[q..q+3], &[3,2,1]);
        }
        let p = Frame::new(&pixels,r,r,[350,120]).unwrap().preview();
        assert_eq!(p.point,[320,120]);
    }

    #[test]
    fn scroll_directions_tiebreak_and_invalid_candidates() {
        let mut list = vec![
            item([0,20,10,30]),item([0,20,8,24]),item([0,20,8,24]),
            item([1,0,10,4]),item([1,10,10,15]),item([1,13,5,15]),
            item([10,19,16,30]),item([0,18,9,18]),
            ScrollItem{offscreen:Some(false),..item([0,19,10,22])},
            ScrollItem{offscreen:None,..item([0,19,10,22])},
            ScrollItem{supported:false,..item([0,19,10,22])},
        ];
        assert_eq!(choose_scroll(&list,[3,18],Direction::Down),Some(1));
        assert_eq!(choose_scroll(&list,[3,18],Direction::Up),Some(5));
        assert_eq!(choose_scroll(&list,[100,18],Direction::Up),None);
        list[1].offscreen = None;
        assert_eq!(choose_scroll(&list,[3,20],Direction::Down),Some(2));
        assert_eq!(choose_scroll(&[item([0,0,3,2])],[3,2],Direction::Up),None);
    }

    #[test]
    fn element_policy_matrix() {
        for kind in 50000..=50041 {
            for password in [None,Some(true),Some(false)] {
                for enabled in [true,false] {
                    for has_pattern in [true,false] {
                        for read_only in [None,Some(true),Some(false)] {
                            let f = Facts {kind,enabled,password,invoke:has_pattern,value:has_pattern,read_only};
                            assert_eq!(allows(&Operation::Click,f),
                                [50000,50005,50007,50011,50019].contains(&kind)
                                && enabled && password != Some(true) && has_pattern);
                            assert_eq!(allows(&Operation::Scroll(Direction::Up),f),password != Some(true));
                            assert_eq!(allows(&Operation::SetText("x".into()),f),
                                matches!(kind, 50003 | 50004) && enabled && password == Some(false)
                                && has_pattern && read_only == Some(false));
                        }
                    }
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    struct FakeParent { id: usize, pid: u32, rect: Rect, facts: Facts }

    fn parent_of(kind: i32) -> FakeParent {
        FakeParent { id: 0, pid: 7, rect: state().window, facts: facts(kind) }
    }

    #[derive(Clone, Copy)]
    struct Reading { identity: usize, pid: u32, rect: Rect, facts: Facts }

    fn reading(identity: usize, kind: i32) -> Reading {
        Reading { identity,pid:7,rect:state().window,facts:facts(kind) }
    }

    struct Fake {
        clock: Cell<Instant>,
        trace: RefCell<Vec<&'static str>>,
        fail: Cell<Option<usize>>,
        stall: Cell<Option<usize>>,
        changed: Cell<Option<usize>>,
        capture_error: Cell<Option<(usize,CaptureError)>>,
        image: Option<(WindowState,Vec<u8>)>,
        front: Cell<bool>,
        raise_works: Cell<bool>,
        other: Cell<bool>,
        covered: Cell<bool>,
        nonclient: Cell<bool>,
        pane: Cell<u32>,
        candidate_pid: Cell<u32>,
        anchor_pid: Cell<u32>,
        facts: Cell<Facts>,
        parents: Vec<FakeParent>,
        readings: Vec<Reading>,
        read_index: Cell<usize>,
        checked_handles: RefCell<Vec<(&'static str,usize)>>,
        draw_changed: Cell<bool>,
        delivery: Cell<bool>,
        sent: Cell<Option<usize>>,
        text: RefCell<Option<String>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {clock:Cell::new(Instant::now()),trace:RefCell::new(Vec::new()),
                fail:Cell::new(None),stall:Cell::new(None),changed:Cell::new(None),capture_error:Cell::new(None),image:None,
                front:Cell::new(false),raise_works:Cell::new(true),other:Cell::new(false),
                covered:Cell::new(false),nonclient:Cell::new(false),pane:Cell::new(0),
                candidate_pid:Cell::new(7),anchor_pid:Cell::new(7),facts:Cell::new(facts(BUTTON)),parents:Vec::new(),readings:Vec::new(),read_index:Cell::new(0),checked_handles:RefCell::new(Vec::new()),
                draw_changed:Cell::new(false),delivery:Cell::new(true),sent:Cell::new(None),text:RefCell::new(None)}
        }
        fn caption(mut parents: Vec<FakeParent>) -> Self {
            let mut b = Self::new();
            b.facts.set(facts(TEXT));
            for (index,parent) in parents.iter_mut().enumerate() { parent.id = 200 + index; }
            b.parents = parents;
            b
        }
        fn scripted(readings: Vec<Reading>) -> Self {
            let mut b=Self::new();
            b.readings=readings;
            b
        }
        fn reading(&self, handle: usize) -> Option<&Reading> {
            let index=handle.checked_sub(1000)?;
            Some(&self.readings[index % self.readings.len()])
        }
        fn log(&self, s: &'static str) -> Result<usize,Reason> {
            let mut trace = self.trace.borrow_mut();
            let i = trace.len();
            trace.push(s);
            if self.stall.get() == Some(i) { self.clock.set(self.clock.get()+Duration::from_secs(30)); }
            if self.fail.get() == Some(i) { return Err(Reason::Unavailable); }
            Ok(i)
        }
        fn end(&self) -> Instant { self.now()+Duration::from_secs(10) }
        fn inspected(&self, op: Operation) -> Inspection<()> {
            let result = inspect_with(self,"fixture",&target(),op,self.end()).unwrap_or_else(|r| panic!("{r:?}"));
            self.trace.borrow_mut().clear();
            result
        }
        fn go(&self, i: Inspection<()>, allow: bool) -> Delivery {
            deliver_with(self,i,self.end(),|| {self.log("issue").unwrap(); allow})
        }
    }

    impl Backend for Fake {
        type Process=(); type Pixels=Vec<u8>; type Context=(); type Element=usize; type Ready=usize;
        fn now(&self)->Instant { self.clock.get() }
        fn sleep(&self,d:Duration) { self.trace.borrow_mut().push("sleep"); self.clock.set(self.now()+d); }
        fn prepare(&self,_:Instant)->Result<(),Reason> { self.log("prepare").map(|_|()) }
        fn observe(&self,_:&str)->Result<Observed<()>,CaptureError> {
            let i=self.log("observe").map_err(|_| CaptureError::Unavailable)?;
            if let Some((index,error)) = self.capture_error.get() {
                if index == i { return Err(error); }
            }
            let mut s=self.image.as_ref().map_or_else(state,|(s,_)|s.clone());
            if self.changed.get()==Some(i) { s.created+=1; }
            Ok(Observed{owner:owner(),state:s,process:()})
        }
        fn draw(&self,_:&Observed<()>,_:(usize,usize))->Result<Vec<u8>,CaptureError> {
            let i=self.log("draw").map_err(|_| CaptureError::Unavailable)?;
            if let Some((index,error)) = self.capture_error.get() {
                if index == i { return Err(error); }
            }
            Ok(self.image.as_ref().map_or_else(||vec![u8::from(self.draw_changed.get());128*128*4],
                |(_,pixels)|pixels.clone()))
        }
        fn enabled_without_popup(&self,_:usize)->Result<bool,Reason> { self.log("popup")?; Ok(!self.other.get()) }
        fn front(&self,_:usize)->Result<bool,Reason> { self.log("front")?; Ok(self.front.get()) }
        fn raise(&self,_:usize)->Result<(),Reason> { self.log("raise")?; self.front.set(self.raise_works.get()); Ok(()) }
        fn warm(&self,_:&(),_:usize,_:Instant)->Result<(),Reason> { self.log("warm").map(|_|()) }
        fn point_root(&self,_:Point,_:Instant)->Result<usize,Reason> { self.log("root")?; Ok(if self.covered.get(){2}else{1}) }
        fn client_hit(&self,_:usize,_:Point,_:Instant)->Result<bool,Reason> { self.log("client")?; Ok(!self.nonclient.get()) }
        fn element(&self,_:&(),_:Point,_:Instant)->Result<usize,Reason> {
            self.log("element")?;
            if !self.readings.is_empty() {
                let index=self.read_index.get();
                self.read_index.set(index+1);
                return Ok(1000+index);
            }
            let n=self.pane.get();
            if n>0 { self.pane.set(n-1); Ok(100) } else { Ok(101) }
        }
        fn pid(&self,e:&usize,_:Instant)->Result<u32,Reason> {
            self.log("pid")?;
            Ok(if let Some(r)=self.reading(*e) {r.pid}
                else if let Some(p)=self.parents.iter().find(|p| p.id==*e) {p.pid}
                else if *e==102 {self.candidate_pid.get()} else if *e==103 {7} else {self.anchor_pid.get()})
        }
        fn kind(&self,e:&usize,_:Instant)->Result<i32,Reason> {
            self.log("kind")?;
            Ok(if let Some(r)=self.reading(*e) {r.facts.kind}
                else if *e==100 {PANE} else if *e==101 {self.facts.get().kind}
                else {self.parents.iter().find(|p| p.id==*e).expect("chain element").facts.kind})
        }
        fn facts(&self,e:&usize,kind:i32,_:&Operation,_:Instant)->Result<Facts,Reason> {
            self.log("facts")?;
            self.checked_handles.borrow_mut().push(("facts",*e));
            if let Some(r)=self.reading(*e) {
                assert_eq!(kind,r.facts.kind);
                return Ok(r.facts);
            }
            if *e==101 { return Ok(Facts{kind,..self.facts.get()}); }
            let f=self.parents.iter().find(|p| p.id==*e).expect("facts only for anchor or a parent").facts;
            assert_eq!(kind,f.kind);
            Ok(f)
        }
        fn same_element(&self,_:&(),a:&usize,b:&usize,_:Instant)->Result<bool,Reason> {
            self.log("same")?;
            let identity=|e:usize| self.reading(e).map_or(e,|r|r.identity);
            Ok(identity(*a)==identity(*b))
        }
        fn parent(&self,_:&(),e:&usize,_:Instant)->Result<Option<usize>,Reason> {
            self.log("parent")?;
            let index = if *e==101 || self.reading(*e).is_some() {0} else { self.parents.iter().position(|p| p.id==*e).expect("parent chain")+1 };
            Ok(self.parents.get(index).map(|p|p.id))
        }
        fn rect(&self,e:&usize,_:Instant)->Result<Rect,Reason> {
            self.log("rect")?;
            self.checked_handles.borrow_mut().push(("rect",*e));
            if let Some(r)=self.reading(*e) { return Ok(r.rect); }
            if *e==101 { return Ok(state().window); }
            Ok(self.parents.iter().find(|p|p.id==*e).expect("parent rectangle").rect)
        }
        fn items(&self,_:&(),_:usize,_:Instant)->Result<Vec<(ScrollItem,usize)>,Reason> {
            self.log("items")?;
            Ok(vec![(item([0,-1060,50,-1030]),102),(item([0,-1029,50,-1000]),103)])
        }
        fn ready(&self,e:&usize,op:&Operation,_:Instant)->Result<usize,Reason> {
            self.log("ready")?;
            self.checked_handles.borrow_mut().push(("ready",*e));
            if let Operation::SetText(s)=op {self.text.replace(Some(s.clone()));}
            Ok(*e)
        }
        fn send(&self,e:usize)->bool {
            self.log("send").unwrap();
            self.checked_handles.borrow_mut().push(("send",e));
            self.sent.set(Some(e));
            self.delivery.get()
        }
    }

    const CAPTION_DELIVER: &[&str] = &["prepare","observe","popup","front","raise","front","draw","observe",
        "root","client","element","pid","kind","sleep","element","pid","kind","same","rect","facts",
        "parent","pid","kind","rect","facts","ready",
        "observe","front","issue","send"];

    fn calls(b: &Fake, name: &str) -> usize {
        b.trace.borrow().iter().filter(|&&s|s==name).count()
    }

    #[test]
    fn caption_click_checks_and_presses_the_same_parent() {
        let b=Fake::caption(vec![parent_of(BUTTON)]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::Sent);
        assert_eq!(&*b.trace.borrow(),CAPTION_DELIVER);
        assert_eq!(b.sent.get(),Some(200));
        for kind in [BUTTON,HYPERLINK,MENU_ITEM,LIST_ITEM,TAB_ITEM] {
            let b=Fake::caption(vec![parent_of(kind)]);
            assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::Sent);
            assert_eq!(b.sent.get(),Some(200));
            assert_eq!(calls(&b,"parent"),1);
        }
    }

    #[test]
    fn caption_click_passes_through_text_and_group_only_within_three_parents() {
        for (kinds,want) in [(vec![TEXT,BUTTON],Some(201)),(vec![GROUP,HYPERLINK],Some(201)),
                             (vec![TEXT,GROUP,TAB_ITEM],Some(202)),(vec![GROUP,TEXT,GROUP,BUTTON],None)] {
            // Even a group reporting Invoke must not be picked.
            let b=Fake::caption(kinds.iter().copied().map(parent_of).collect());
            let actual=b.go(b.inspected(Operation::Click),true);
            assert_eq!(b.sent.get(),want);
            assert_eq!(actual,if want.is_some(){Delivery::Sent}else{Delivery::NotStarted(Reason::NotSupported)});
            assert_eq!(calls(&b,"parent"),kinds.len().min(3));
            assert_eq!(calls(&b,"ready"),usize::from(want.is_some()));
        }
        let b=Fake::caption(vec![parent_of(GROUP)]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(b.sent.get(),None);
        assert_eq!(calls(&b,"rect"),1);
    }

    #[test]
    fn caption_click_never_climbs_past_an_ineligible_or_deciding_kind() {
        for kind in 50000..=50041 {
            if matches!(kind, TEXT | GROUP) || [BUTTON,HYPERLINK,MENU_ITEM,LIST_ITEM,TAB_ITEM].contains(&kind) { continue; }
            let b=Fake::caption(vec![parent_of(kind),parent_of(BUTTON)]);
            assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported),"{kind}");
            assert_eq!(calls(&b,"parent"),1);
            assert_eq!(b.trace.borrow().last(),Some(&"kind"));
            assert_eq!(b.sent.get(),None);
        }
        let mut p=parent_of(BUTTON);
        p.facts.enabled=false;
        let b=Fake::caption(vec![p,parent_of(LIST_ITEM)]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(calls(&b,"parent"),1);
        assert_eq!(b.trace.borrow().last(),Some(&"facts"));
        assert_eq!(b.sent.get(),None);
    }

    #[test]
    fn caption_click_checks_password_pattern_and_same_process_in_order() {
        for (enabled,invoke,password,want) in [(true,false,None,false),(true,true,Some(true),false),(true,true,None,true)] {
            let mut p=parent_of(BUTTON);
            p.facts=Facts{enabled,invoke,password,..p.facts};
            let b=Fake::caption(vec![p,parent_of(LIST_ITEM)]);
            assert_eq!(b.go(b.inspected(Operation::Click),true),
                if want {Delivery::Sent} else {Delivery::NotStarted(Reason::NotSupported)});
            assert_eq!(b.sent.get(),want.then_some(200));
            assert_eq!(calls(&b,"parent"),1);
        }
        for (password,want) in [(Some(true),false),(None,true)] {
            let b=Fake::caption(vec![parent_of(BUTTON)]);
            b.facts.set(Facts{enabled:false,invoke:false,password,..facts(TEXT)});
            assert_eq!(b.go(b.inspected(Operation::Click),true),
                if want {Delivery::Sent} else {Delivery::NotStarted(Reason::NotSupported)});
            assert_eq!(calls(&b,"parent"),usize::from(want));
        }
        let foreign=FakeParent{pid:99,..parent_of(BUTTON)};
        for (chain,n) in [(vec![foreign],1),(vec![parent_of(TEXT),foreign],2)] {
            let b=Fake::caption(chain);
            assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
            assert_eq!(calls(&b,"parent"),n);
            assert_eq!(calls(&b,"kind"),n+1);
            assert_eq!(b.trace.borrow().last(),Some(&"pid"));
        }
    }

    #[test]
    fn caption_click_requires_the_point_inside_a_nonempty_parent() {
        for (rect,want) in [([10,-1068,11,-1067],true),([9,-1069,10,-1067],false),
                           ([9,-1069,11,-1068],false),([10,-1068,10,-1067],false),
                           ([10,-1068,11,-1068],false)] {
            let b=Fake::caption(vec![FakeParent{rect:Rect(rect),..parent_of(BUTTON)},parent_of(LIST_ITEM)]);
            assert_eq!(b.go(b.inspected(Operation::Click),true),
                if want {Delivery::Sent} else {Delivery::NotStarted(Reason::NotSupported)});
            assert_eq!(calls(&b,"parent"),1);
            if !want { assert_eq!(b.trace.borrow().last(),Some(&"rect")); }
        }
        let b=Fake::caption(vec![]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(b.trace.borrow().last(),Some(&"parent"));
    }

    #[test]
    fn caption_click_does_not_change_other_operations_or_the_pane_wait() {
        let b=Fake::caption(vec![parent_of(BUTTON)]);
        assert_eq!(b.go(b.inspected(Operation::SetText("x".into())),true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(&*b.trace.borrow(),&DELIVER[..20]);
        assert_eq!(b.go(b.inspected(Operation::Scroll(Direction::Down)),true),Delivery::Sent);
        assert_eq!(b.sent.get(),Some(102));
        assert_eq!(calls(&b,"parent"),0);
        for kind in [GROUP,EDIT,50002] {
            let b=Fake::caption(vec![parent_of(BUTTON)]);
            b.facts.set(facts(kind));
            assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
            assert_eq!(&*b.trace.borrow(),&DELIVER[..20]);
        }
        let b=Fake::caption(vec![parent_of(BUTTON)]);
        b.pane.set(1);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::Sent);
        let trace=b.trace.borrow();
        assert_eq!(&trace[10..21],["element","pid","kind","sleep","element","pid","kind","sleep","element","pid","kind"]);
        assert_eq!(&trace[21..],&CAPTION_DELIVER[17..]);
        assert_eq!(b.sent.get(),Some(200));
    }

    #[test]
    fn caption_click_fails_closed_at_every_step_and_on_the_final_observation() {
        let issue=CAPTION_DELIVER.iter().position(|&s|s=="issue").unwrap();
        for k in 0..issue {
            if CAPTION_DELIVER[k]=="sleep" { continue; }
            for stall in [false,true] {
                let b=Fake::caption(vec![parent_of(BUTTON)]);
                let i=b.inspected(Operation::Click);
                let failure=if stall {
                    b.stall.set(Some(k));
                    if matches!(k,4|5) {Reason::NotInFront} else if (14..=17).contains(&k) {Reason::NotSupported} else {Reason::Timeout}
                } else {b.fail.set(Some(k));Reason::Unavailable};
                assert_eq!(b.go(i,true),Delivery::NotStarted(failure));
                assert_eq!(&*b.trace.borrow(),&CAPTION_DELIVER[..=k]);
                assert_eq!(b.sent.get(),None);
            }
        }
        let b=Fake::caption(vec![parent_of(BUTTON)]);
        let last=CAPTION_DELIVER.iter().rposition(|&s|s=="observe").unwrap();
        let i=b.inspected(Operation::Click);
        b.changed.set(Some(last));
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(&*b.trace.borrow(),&CAPTION_DELIVER[..=last]);
        assert_eq!(b.sent.get(),None);
    }

    #[test]
    fn settles_group_then_field_or_button_using_only_the_latest_reading() {
        for kind in [BUTTON,EDIT,COMBO_BOX] {
            let op=|| if kind==BUTTON { Operation::Click } else { Operation::SetText("動作確認".into()) };
            let steady=Fake::scripted(vec![reading(2,kind)]);
            assert_eq!(steady.go(steady.inspected(op()),true),Delivery::Sent);
            assert_eq!(&*steady.trace.borrow(),DELIVER);
            let good=reading(2,kind);
            // The two handles for identity 2 differ. The earlier one would fail the rectangle check.
            let b=Fake::scripted(vec![reading(1,GROUP),Reading{rect:Rect([0,0,0,0]),..good},good]);
            assert_eq!(b.go(b.inspected(op()),true),Delivery::Sent);
            assert_eq!(calls(&b,"element"),3);
            assert_eq!(calls(&b,"same"),1);
            assert_eq!(calls(&b,"send"),1);
            assert_eq!(&*b.checked_handles.borrow(),&[("rect",1002),("facts",1002),("ready",1002),("send",1002)]);
            if kind!=BUTTON {
                assert_eq!(b.text.borrow().as_deref(),Some("動作確認"));
            }
        }
        // A consistently reported group is rejected without waiting for a better kind.
        let b=Fake::scripted(vec![reading(1,GROUP),reading(1,GROUP),reading(2,BUTTON)]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(calls(&b,"element"),2);
        assert_eq!(calls(&b,"facts"),1);
    }

    #[test]
    fn combobox_accepts_only_writable_nonpassword_value_fields_and_never_clicks() {
        let op=|| Operation::SetText("動作確認".into());
        let f=facts(COMBO_BOX);
        for (properties,pass) in [(f,true),(Facts{read_only:Some(true),..f},false),
            (Facts{read_only:None,..f},false),(Facts{password:Some(true),..f},false),
            (Facts{password:None,..f},false),(Facts{enabled:false,..f},false),(Facts{value:false,..f},false)] {
            let b=Fake::scripted(vec![Reading{facts:properties,..reading(5,COMBO_BOX)}]);
            let reply=b.go(b.inspected(op()),true);
            assert_eq!(reply,if pass {Delivery::Sent} else {Delivery::NotStarted(Reason::NotSupported)});
            assert_eq!(calls(&b,"send"),usize::from(pass));
            assert_eq!(calls(&b,"parent"),0);
        }
        let b=Fake::scripted(vec![reading(5,COMBO_BOX)]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(calls(&b,"parent"),0);
        assert_eq!(calls(&b,"send"),0);
    }

    #[test]
    fn stabilization_replaces_nonmatching_candidates_and_clears_them_on_panes() {
        let a=reading(1,BUTTON);
        let other=reading(2,BUTTON);
        for (readings,n) in [(vec![a,other,other],3),(vec![a,reading(3,PANE),a,a],4)] {
            let b=Fake::scripted(readings);
            assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::Sent);
            assert_eq!(calls(&b,"element"),n);
            assert_eq!(calls(&b,"same"),if n==3 {2} else {1});
            assert_eq!(b.sent.get(),Some(1000+n-1));
        }
        for (budget,reason) in [(Duration::from_secs(10),Reason::NotSupported),(Duration::from_millis(150),Reason::Timeout)] {
            let b=Fake::scripted(vec![a,other]);
            let i=b.inspected(Operation::Click);
            assert_eq!(deliver_with(&b,i,b.now()+budget,|| panic!("unsettled")),Delivery::NotStarted(reason));
            assert_eq!(b.trace.borrow().last(),Some(&"sleep"));
            assert_eq!(calls(&b,"facts"),0);
            assert_eq!(calls(&b,"send"),0);
        }
    }

    #[test]
    fn stabilization_refuses_a_foreign_second_reading_before_kind() {
        let b=Fake::scripted(vec![reading(1,BUTTON),Reading{pid:8,..reading(1,BUTTON)}]);
        assert_eq!(b.go(b.inspected(Operation::Click),true),Delivery::NotStarted(Reason::PointRefused));
        assert_eq!(calls(&b,"element"),2);
        assert_eq!(calls(&b,"kind"),1);
        assert_eq!(calls(&b,"same"),0);
        assert_eq!(b.trace.borrow().last(),Some(&"pid"));
    }

    #[test]
    fn settled_rectangle_is_checked_before_facts_even_for_captions() {
        for kind in [BUTTON,TEXT,EDIT,COMBO_BOX] {
            let op=|| if matches!(kind,BUTTON|TEXT) { Operation::Click } else { Operation::SetText("x".into()) };
            for (rect,pass) in [([10,-1068,11,-1067],true),([9,-1069,10,-1067],false),
                ([9,-1069,11,-1068],false),([10,-1068,10,-1067],false),([10,-1068,11,-1068],false)] {
                let mut b=Fake::scripted(vec![Reading{rect:Rect(rect),..reading(1,kind)}]);
                b.parents=vec![FakeParent{id:200,..parent_of(BUTTON)}];
                assert_eq!(b.go(b.inspected(op()),true),
                    if pass {Delivery::Sent} else {Delivery::NotStarted(Reason::NotSupported)});
                if !pass {
                    assert_eq!(b.trace.borrow().last(),Some(&"rect"));
                    assert_eq!(calls(&b,"facts"),0);
                    assert_eq!(calls(&b,"parent"),0);
                    assert_eq!(calls(&b,"send"),0);
                }
            }
        }
    }

    #[test]
    fn scroll_keeps_the_entire_prior_trace_including_pane_wait() {
        for panes in [0,2] {
            let mut readings=vec![reading(1,PANE);panes];
            readings.push(Reading{rect:Rect([0,0,0,0]),..reading(2,TEXT)});
            let b=Fake::scripted(readings);
            assert_eq!(b.go(b.inspected(Operation::Scroll(Direction::Down)),true),Delivery::Sent);
            let expected=SCROLL_DELIVER[..10].iter().copied()
                .chain(["element","pid","kind","sleep"].repeat(panes))
                .chain(SCROLL_DELIVER[10..].iter().copied()).collect::<Vec<_>>();
            assert_eq!(&*b.trace.borrow(),&expected);
            assert_eq!(b.sent.get(),Some(102));
        }
    }

    const INSPECT: &[&str] = &["prepare","observe","draw","observe","popup","warm"];
    const DELIVER: &[&str] = &["prepare","observe","popup","front","raise","front","draw","observe",
        "root","client","element","pid","kind","sleep","element","pid","kind","same","rect","facts",
        "ready","observe","front","issue","send"];
    const SCROLL_DELIVER: &[&str] = &["prepare","observe","popup","front","raise","front","draw","observe",
        "root","client","element","pid","kind","facts","items","pid","ready","observe","front","issue","send"];
    #[test]
    fn inspect_covered_and_warm_failure_does_not_prevent_review() {
        let b=Fake::new(); b.covered.set(true); b.fail.set(Some(5));
        let i=inspect_with(&b,"fixture",&target(),Operation::Click,b.end()).unwrap_or_else(|r| panic!("{r:?}"));
        assert_eq!(i.state(),&state());
        assert_eq!(i.preview().point,[18,20]);
        assert_eq!(&*b.trace.borrow(),INSPECT);
        for k in 0..INSPECT.len()-1 {
            let b=Fake::new(); b.fail.set(Some(k));
            assert_eq!(inspect_with(&b,"fixture",&target(),Operation::Click,b.end()).err(),Some(Reason::Unavailable));
            assert_eq!(&*b.trace.borrow(),&INSPECT[..=k]);
        }
        for k in 0..INSPECT.len() {
            let b=Fake::new(); b.stall.set(Some(k));
            assert_eq!(inspect_with(&b,"fixture",&target(),Operation::Click,b.end()).err(),Some(Reason::Timeout));
            assert_eq!(&*b.trace.borrow(),&INSPECT[..=k]);
        }
    }

    #[test]
    fn order_one_raise_issue_and_call_or_stop() {
        let b=Fake::new(); let i=b.inspected(Operation::Click);
        assert_eq!(b.go(i,true),Delivery::Sent);
        assert_eq!(&*b.trace.borrow(),DELIVER); assert_eq!(b.sent.get(),Some(101));
        let b=Fake::new(); let i=b.inspected(Operation::Click); b.front.set(true);
        assert_eq!(b.go(i,false),Delivery::NotStarted(Reason::Stopped));
        assert!(!b.trace.borrow().contains(&"raise")); assert_eq!(b.trace.borrow().last(),Some(&"issue"));
        assert_eq!(b.sent.get(),None);
        let b=Fake::new(); let i=b.inspected(Operation::Click); b.delivery.set(false);
        assert_eq!(b.go(i,true),Delivery::Unknown); assert_eq!(&*b.trace.borrow(),DELIVER);
        let b=Fake::new(); let i=b.inspected(Operation::Click); b.raise_works.set(false);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::NotInFront));
        assert_eq!(b.trace.borrow().iter().filter(|&&s|s=="raise").count(),1);
        assert!(!b.trace.borrow().contains(&"draw"));
    }

    #[test]
    fn each_delivery_step_failure_and_expiration_are_terminal_before_issue() {
        let issue = DELIVER.iter().position(|&s|s=="issue").unwrap();
        for k in 0..issue {
            if DELIVER[k]=="sleep" { continue; }
            let b=Fake::new(); let i=b.inspected(Operation::Click); b.fail.set(Some(k));
            assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::Unavailable));
            assert_eq!(&*b.trace.borrow(),&DELIVER[..=k]);
            let b=Fake::new(); let i=b.inspected(Operation::Click); b.stall.set(Some(k));
            assert_eq!(b.go(i,true),Delivery::NotStarted(if matches!(k,4|5) {Reason::NotInFront} else if (14..=17).contains(&k) {Reason::NotSupported} else {Reason::Timeout}));
            assert_eq!(&*b.trace.borrow(),&DELIVER[..=k]);
        }
        let b=Fake::new(); let i=b.inspected(Operation::Click);
        assert_eq!(deliver_with(&b,i,b.now(),|| panic!("expired")),Delivery::NotStarted(Reason::Timeout));
        assert!(b.trace.borrow().is_empty());
    }

    #[test]
    fn each_observation_refuses_changed_identity_and_pixel_patch() {
        for idx in [1,3] {
            let b=Fake::new(); b.changed.set(Some(idx));
            assert_eq!(inspect_with(&b,"fixture",&target(),Operation::Click,b.end()).err(),Some(Reason::TargetChanged));
            assert!(!b.trace.borrow().contains(&"warm"));
        }
        for idx in [1,7,21] {
            let b=Fake::new(); let i=b.inspected(Operation::Click); b.changed.set(Some(idx));
            assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
            assert_eq!(b.trace.borrow().last(),Some(&"observe"));
        }
        let b=Fake::new(); let i=b.inspected(Operation::Click); b.draw_changed.set(true);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(b.trace.borrow().last(),Some(&"draw"));
    }

    const DIAG_ID: &str = "0123abcd999999999999999999999999";

    #[test]
    fn diagnostic_sites_distinguish_state_capture_and_patch() {
        for (case,site,detail) in [
            ("pair","inspect_state_pair"," changed=created"),
            ("picture","inspect_state_vs_picture"," changed=created,dpi dpi=144:96"),
            ("patch","inspect_patch_vs_picture"," tiles=64 mask=ffffffffffffffff"),
        ] {
            let b=Fake::new();
            let mut target=target();
            match case {
                "pair"=>b.changed.set(Some(3)),
                "picture"=>{ target.state.created+=1; target.state.dpi=144; }
                _=>b.draw_changed.set(true),
            }
            let mut stop=StopNote::at("inspect");
            let result=inspect_diagnosed(&b,"private.app", &target,Operation::SetText("private text".into()),b.end(),&mut stop);
            let error=result.err().unwrap();
            assert_eq!(error,Reason::TargetChanged);
            let attempts=usize::from(case=="patch");
            assert_eq!(stop.line(error.code(),DIAG_ID,Duration::ZERO).to_string(),
                format!("[DIAG] window_action stop=TARGET_CHANGED site={site}{detail} raised=0 attempts={attempts} ms=0 action=0123abcd"));
        }

        for (idx,site,raised,attempts) in [
            (1,"deliver_state_start",0,0),
            (7,"deliver_state_after_draw",1,1),
            (21,"deliver_state_after_ready",1,1),
        ] {
            let b=Fake::new();
            let i=b.inspected(Operation::Click);
            b.changed.set(Some(idx));
            let mut stop=StopNote::at("deliver");
            let start=b.now();
            assert_eq!(deliver_diagnosed(&b,i,b.end(),||panic!("no issue"),&mut stop),
                Delivery::NotStarted(Reason::TargetChanged));
            let ms=if idx==21 {100} else {0};
            assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,b.now()-start).to_string(),
                format!("[DIAG] window_action stop=TARGET_CHANGED site={site} changed=created raised={raised} attempts={attempts} ms={ms} action=0123abcd"));
        }

        for (already_front,site,raised) in [(true,"deliver_patch_no_raise",0),(false,"deliver_patch_after_raise",1)] {
            let b=Fake::new();
            let i=b.inspected(Operation::Click);
            b.front.set(already_front);
            b.draw_changed.set(true);
            let mut stop=StopNote::at("deliver");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),||panic!("no issue"),&mut stop),
                Delivery::NotStarted(Reason::TargetChanged));
            assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,Duration::ZERO).to_string(),
                format!("[DIAG] window_action stop=TARGET_CHANGED site={site} tiles=64 mask=ffffffffffffffff raised={raised} attempts=1 ms=0 action=0123abcd"));
            assert_eq!(calls(&b,"draw"),1);
            assert_eq!(calls(&b,"sleep"),0);
        }

        for (index,error,name,raised,attempts) in [
            (1,CaptureError::WindowNotFound,"WindowNotFound",0,0),
            (6,CaptureError::WindowChanged,"WindowChanged",1,0),
            (7,CaptureError::WindowNotUnique,"WindowNotUnique",1,1),
            (21,CaptureError::WindowMinimized,"WindowMinimized",1,1),
        ] {
            let b=Fake::new();
            let i=b.inspected(Operation::Click);
            b.capture_error.set(Some((index,error)));
            let mut stop=StopNote::at("deliver");
            let start=b.now();
            assert_eq!(deliver_diagnosed(&b,i,b.end(),||panic!("no issue"),&mut stop),
                Delivery::NotStarted(Reason::TargetChanged));
            let ms=if index==21 {100} else {0};
            assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,b.now()-start).to_string(),
                format!("[DIAG] window_action stop=TARGET_CHANGED site=deliver_capture_{name} raised={raised} attempts={attempts} ms={ms} action=0123abcd"));
        }
    }

    #[test]
    fn diagnostic_late_snapshot_contains_only_completed_delivery_steps() {
        let progress=Arc::new(StopProgress::default());
        let mut stop=StopNote::tracking("deliver",Arc::clone(&progress));
        stop.mark_raised();
        let patch=target().patch;
        assert_eq!(stop.compare_patch(&patch,&patch),Ok(()));
        let line=progress.snapshot("deliver_expired").line("TIMEOUT",DIAG_ID,Duration::from_secs(16)).to_string();
        assert_eq!(line,"[DIAG] window_action stop=TIMEOUT site=deliver_expired raised=1 attempts=1 ms=16000 action=0123abcd");
    }

    #[test]
    fn diagnostic_state_line_includes_only_allowed_numbers_and_field_names() {
        let mut stop=StopNote::at("deliver_state_start");
        let before=state();
        let after=WindowState { hwnd:115555,pid:225555,created:335555,
            window:Rect([-8,-1088,121,-960]),client:Rect([-7,-1087,120,-961]),dpi:120 };
        assert_eq!(stop.compare_state(&before,&after,true),Err(Reason::TargetChanged));
        assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,Duration::from_millis(2)).to_string(),
            "[DIAG] window_action stop=TARGET_CHANGED site=deliver_state_start changed=hwnd,pid,created,window,client,dpi,owner window=-8,-1088,120,-960:-8,-1088,121,-960 client=-8,-1088,120,-960:-7,-1087,120,-961 dpi=96:120 raised=0 attempts=0 ms=2 action=0123abcd");
        assert!(!stop.line("TARGET_CHANGED","/x/secret",Duration::ZERO).to_string().contains(" action="));
    }

    #[test]
    fn refuses_popup_nonclient_occlusion_or_foreign_anchor_before_action() {
        for (last,reason) in [("popup",Reason::OtherWindow),("root",Reason::PointRefused),
            ("client",Reason::PointRefused),("pid",Reason::PointRefused)] {
            let b=Fake::new(); let i=b.inspected(Operation::Click);
            match last { "popup"=>b.other.set(true),"root"=>b.covered.set(true),
                "client"=>b.nonclient.set(true),_=>b.anchor_pid.set(83) }
            assert_eq!(b.go(i,true),Delivery::NotStarted(reason));
            assert_eq!(b.trace.borrow().last(),Some(&last)); assert_eq!(b.sent.get(),None);
        }
    }

    #[test]
    fn stable_element_is_used_and_scroll_foreign_winner_is_not_replaced() {
        let b=Fake::new(); let i=b.inspected(Operation::Scroll(Direction::Down));
        b.candidate_pid.set(99);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::PointRefused));
        assert_eq!(b.trace.borrow().last(),Some(&"pid"));
        assert_eq!(b.trace.borrow().iter().filter(|&&s|s=="pid").count(),2);
        assert!(!b.trace.borrow().contains(&"ready"));
        let b=Fake::new(); let i=b.inspected(Operation::Scroll(Direction::Down));
        assert_eq!(b.go(i,true),Delivery::Sent); assert_eq!(b.sent.get(),Some(102));
        let b=Fake::new(); b.facts.set(facts(EDIT)); b.pane.set(2);
        let i=b.inspected(Operation::SetText("動作確認".into()));
        assert_eq!(b.go(i,true),Delivery::Sent); assert_eq!(b.sent.get(),Some(101));
        assert_eq!(b.text.borrow().as_deref(),Some("動作確認"));
        assert_eq!(b.trace.borrow().iter().filter(|&&s|s=="element").count(),4);
        assert_eq!(b.trace.borrow().iter().filter(|&&s|s=="ready").count(),1);
    }

    #[test]
    fn pane_wait_times_out_and_bad_text_never_prepares() {
        let b=Fake::new(); b.pane.set(u32::MAX); let i=b.inspected(Operation::Click);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::NotSupported));
        assert!(!b.trace.borrow().contains(&"facts"));
        let b=Fake::new();
        assert_eq!(inspect_with(&b,"fixture",&target(),Operation::SetText("a\n".into()),b.end()).err(),Some(Reason::TextRefused));
        assert!(b.trace.borrow().is_empty());
    }
}
