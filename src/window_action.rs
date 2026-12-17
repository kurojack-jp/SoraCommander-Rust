//! Window-action core. The caller owns approval, deadlines and worker admission.
mod uia;
mod probe;
pub use probe::run as run_text_field_probe;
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
const TEXT_FOCUS_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction { Up, Down }

pub(crate) enum Operation {
    Click,
    Scroll(Direction),
    SetText(String),
    FocusOnly,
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
    Patch { changed: u64, skipped: u32 },
}

impl StopNote {
    pub(crate) fn at(site: &'static str) -> Self {
        Self { site, raised: false, attempts: 0, detail: StopDetail::None, progress: None }
    }

    pub(crate) fn tracking(site: &'static str, progress: Arc<StopProgress>) -> Self {
        Self { progress: Some(progress), ..Self::at(site) }
    }

    pub(crate) fn log_metrics(&self, elapsed:Duration) -> crate::window_action_log::DebugTiming {
        crate::window_action_log::DebugTiming { raised:self.raised, attempts:self.attempts,
            elapsed_ms:u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX) }
    }

    #[cfg(test)]
    pub(crate) fn synthetic_patch_change(&mut self) {
        self.detail=StopDetail::Patch{changed:0xff,skipped:0};
    }

    pub(crate) fn is_delivery_patch_change(&self) -> bool {
        matches!(self.site,"deliver_patch_after_raise"|"deliver_patch_no_raise")
            && matches!(self.detail,StopDetail::Patch { .. })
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

    fn compare_patch(&mut self, before: &Patch, after: &Patch, skip: u64) -> Result<(), Reason> {
        let changed = before.changed_tiles(after) & !skip;
        self.attempts = 1; // Each path performs at most one comparison.
        if let Some(progress)=&self.progress { progress.0.fetch_or(StopProgress::COMPARED,Ordering::Relaxed); }
        if before.origin == after.origin && changed.count_ones() <= 6 { return Ok(()); }
        self.detail = StopDetail::Patch { changed, skipped: skip.count_ones() };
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
                StopDetail::Patch { changed, skipped } => {
                    write!(f, " tiles={} mask={changed:016x}", changed.count_ones())?;
                    if *skipped != 0 { write!(f, " skipped={skipped}")?; }
                }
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
    fn changed_tiles(&self, other: &Self) -> u64 {
        self.tiles.iter().zip(&other.tiles).enumerate()
            .fold(0, |mask, (i, (a,b))| mask | (u64::from(a != b) << i))
    }

    #[cfg(test)]
    fn matches(&self, other: &Self) -> bool {
        self.origin == other.origin && self.changed_tiles(other).count_ones() <= 6
    }
}

#[derive(Clone)]
pub(crate) struct Preview {
    pub(crate) rgb: Vec<u8>,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) point: [usize; 2],
}

impl Preview {
    fn well_formed(&self) -> bool {
        (1..=640).contains(&self.width) && (1..=240).contains(&self.height)
            && self.point[0]<self.width && self.point[1]<self.height && self.rgb.len()==3*self.width*self.height
    }

    pub(crate) fn pair(before:&Self,after:&Self) -> Option<Self> {
        if !before.well_formed() || !after.well_formed()
            || (before.width,before.height,before.point)!=(after.width,after.height,after.point) {return None;}
        const GAP:usize=8;
        let part=after.width.min((640-GAP)/2);
        let left=after.point[0].saturating_sub(part/2).min(after.width-part);
        let width=part*2+GAP;
        let height=after.height;
        let mut rgb=Vec::with_capacity(3*width*height);
        for y in 0..height {
            let i=3*(y*after.width+left);
            rgb.extend_from_slice(&before.rgb[i..i+3*part]);
            rgb.extend_from_slice(&[56;GAP*3]);
            rgb.extend_from_slice(&after.rgb[i..i+3*part]);
        }
        Some(Self{rgb,width,height,point:[part+GAP+after.point[0]-left,after.point[1]]})
    }
}

/// Narrow proof for a second, independently reviewed SetText. No content goes
/// on disk or over MCP. The old requested text is bound only by its digest.
pub(crate) struct ReviewEvidence {
    app:String,
    text_digest:[u8;32],
    state:WindowState,
    owner:OwnerEvidence,
    point:Point,
    origin:[u32;2],
    field:(Vec<i32>,i32,Rect),
    pub(crate) preview:Preview,
}

impl ReviewEvidence {
    #[cfg(test)]
    pub(crate) fn synthetic(op:&Operation, id:i32) -> Option<Self> {
        let Operation::SetText(text)=op else {return None;};
        let rect=Rect([0,0,100,100]);
        Some(Self{
            app:"Synthetic.App_0123456789abc".into(),text_digest:Sha256::digest(text.as_bytes()).into(),
            state:WindowState{hwnd:1,pid:2,created:3,window:rect,client:rect,dpi:96},
            owner:OwnerEvidence{sid:"synthetic".into(),session:7,authentication_id:(1,1),active:true,unlocked:true},
            point:[50,50],origin:[2,2],field:(vec![id],EDIT,rect),
            preview:Preview{rgb:vec![23;3],width:1,height:1,point:[0,0]},
        })
    }

    pub(crate) fn for_request(&self,app:&str,op:&Operation) -> bool {
        self.app==app && matches!(op,Operation::SetText(text) if <[u8;32]>::from(Sha256::digest(text.as_bytes()))==self.text_digest)
    }

    pub(crate) fn same_target(&self,after:&Self) -> bool {
        self.app==after.app && self.text_digest==after.text_digest && self.state==after.state
            && self.owner==after.owner && self.point==after.point && self.origin==after.origin
            && self.field==after.field
    }
}

pub(crate) struct Target {
    pub(crate) owner: OwnerEvidence,
    pub(crate) state: WindowState,
    pub(crate) picture: [u32; 2],
    pub(crate) point: [u32; 2],
    pub(crate) patch: Patch,
}

struct TextBox {
    runtime_id: Vec<i32>,
    kind: i32,
    rect: Rect,
    skip: u64,
}

fn text_box_mask(patch: &Patch, window: Rect, rect: Rect) -> u64 {
    let [wl,wt,_,_] = window.0.map(i64::from);
    let [l,t,r,b] = rect.0.map(i64::from);
    let (l,t,r,b) = (l-wl,t-wt,r-wl,b-wt);
    let [x,y] = patch.origin.map(i64::from);
    let edge = TILE_EDGE as i64;
    for pad in [edge,0] {
        let skip = (0..64).fold(0u64, |mask,i| {
            let tx = x + (i%8)*edge;
            let ty = y + (i/8)*edge;
            let inside = l-pad <= tx && t-pad <= ty && tx+edge <= r+pad && ty+edge <= b+pad;
            mask | (u64::from(inside) << i)
        });
        if skip.count_zeros() >= 16 { return skip; }
    }
    0
}

pub(crate) struct Inspection<P> {
    app: String,
    operation: Operation,
    point: Point,
    observed: Observed<P>,
    patch: Patch,
    text_box: Option<TextBox>,
    preview: Preview,
}

impl<P> Inspection<P> {
    #[cfg(test)]
    pub(crate) fn state(&self) -> &WindowState { &self.observed.state }
    pub(crate) fn preview(&self) -> &Preview { &self.preview }
    pub(crate) fn operation(&self) -> &Operation { &self.operation }

    pub(crate) fn review_evidence(&self) -> Option<ReviewEvidence> {
        let Operation::SetText(text)=&self.operation else {return None;};
        let field=self.text_box.as_ref()?;
        Some(ReviewEvidence {
            app:self.app.clone(),text_digest:Sha256::digest(text.as_bytes()).into(),
            state:self.observed.state.clone(),owner:self.observed.owner.clone(),
            point:self.point,origin:self.patch.origin,field:(field.runtime_id.clone(),field.kind,field.rect),
            preview:self.preview.clone(),
        })
    }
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
const DOCUMENT: i32 = windows_sys::Win32::UI::Accessibility::UIA_DocumentControlTypeId;
const NOTEPAD: &str = "Microsoft.WindowsNotepad_8wekyb3d8bbwe";

fn notepad_document(app:&str, op:&Operation, kind:i32) -> bool {
    app==NOTEPAD && kind==DOCUMENT && matches!(op,Operation::SetText(_))
}
const HYPERLINK: i32 = 50005;
const LIST_ITEM: i32 = 50007;
const LIST: i32 = 50008;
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

fn focus_field_refusal(f: Facts) -> Option<&'static str> {
    if f.kind != EDIT { return Some("inspect_focus_kind"); }
    if !f.enabled { return Some("inspect_focus_disabled"); }
    if !f.value { return Some("inspect_focus_value"); }
    if f.read_only != Some(false) { return Some("inspect_focus_writable"); }
    if f.password != Some(false) { return Some("inspect_focus_password"); }
    None
}

fn set_text_refusal(f: Facts) -> Option<&'static str> {
    // Keep admission identical to allows(SetText). This only classifies a refusal.
    if !matches!(f.kind,EDIT | COMBO_BOX) {
        return Some(if f.kind == DOCUMENT {
            "deliver_set_text_document"
        } else { "deliver_set_text_kind" });
    }
    if !f.enabled { return Some("deliver_set_text_disabled"); }
    if !f.value { return Some("deliver_set_text_value_unconfirmed"); }
    match f.read_only {
        Some(false)=>{},
        Some(true)=>return Some("deliver_set_text_read_only"),
        None=>return Some("deliver_set_text_writable_unknown"),
    }
    match f.password {
        Some(false)=>None,
        Some(true)=>Some("deliver_set_text_password"),
        None=>Some("deliver_set_text_password_unknown"),
    }
}

fn allows(op: &Operation, f: Facts) -> bool {
    match op {
        Operation::Click => click_kind(f.kind)
            && f.enabled && f.invoke && f.password != Some(true),
        Operation::SetText(_) => set_text_refusal(f).is_none(),
        Operation::FocusOnly => focus_field_refusal(f).is_none(),
        Operation::Scroll(_) => f.password != Some(true),
    }
}

#[derive(Clone, Copy)]
struct FocusWindow {
    hwnd: usize,
    pid: u32,
    root: usize,
}

struct CharTarget {
    root: usize,
    pid: u32,
    candidate: usize,
    document: bool,
    combo: bool,
}

enum Prepared<R,T,E> {
    Direct(R),
    Text(T, CharTarget),
    Focus { element: E, root: usize, pid: u32 },
}

trait Backend {
    type Process;
    type Pixels: AsRef<[u8]>;
    type Context;
    type Element;
    type Ready;
    type TextReady;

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
    fn runtime_id(&self, e: &Self::Element, deadline: Instant) -> Result<Vec<i32>, Reason>;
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
    fn ready_text(&self, e: Self::Element, end: Instant) -> Result<Self::TextReady, Reason>;
    fn verify_document(&self, _ctx:&Self::Context, _e:&Self::Element, _end:Instant) -> Result<(),Reason> {
        Err(Reason::NotSupported)
    }
    fn ready_document(&self, _ctx:&Self::Context, _e:Self::Element, _end:Instant) -> Result<Self::TextReady,Reason> {
        Err(Reason::NotSupported)
    }
    fn focus_window(&self, hwnd: usize, end: Instant) -> Result<FocusWindow, Reason>;
    fn own_pid(&self) -> u32;
    fn set_focus(&self, e: &Self::TextReady, end: Instant) -> Result<(), Reason>;
    // None means the provider gave no readable answer. It is not the same as "no focus".
    fn has_focus(&self, e: &Self::TextReady, end: Instant) -> Result<Option<bool>, Reason>;
    fn focused(&self, ctx: &Self::Context, end: Instant) -> Result<Option<Self::Element>, Reason>;
    fn text_element<'a>(&self, e: &'a Self::TextReady) -> &'a Self::Element;
    fn controlled(&self, e: &Self::Element, end: Instant) -> Result<Vec<Self::Element>, Reason>;
    // Every Edit and ComboBox in this top-level window.
    fn text_fields(&self, ctx: &Self::Context, hwnd: usize, end: Instant) -> Result<Vec<Self::Element>, Reason>;
    fn focusable(&self, e: &Self::Element, end: Instant) -> Result<bool, Reason>;
    fn set_element_focus(&self, e: &Self::Element, end: Instant) -> Result<(), Reason>;
    fn element_has_focus(&self, e: &Self::Element, end: Instant) -> Result<bool, Reason>;
    fn select_text(&self, e: &Self::TextReady, end: Instant) -> Result<(), Reason>;
    fn post_char(&self, hwnd: usize, unit: u16) -> bool;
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

fn settled_element<B: Backend>(
    b: &B, ctx: &B::Context, point: Point, pid: u32, confirm: bool, end: Instant,
    mut site: impl FnMut(&'static str),
) -> Result<(B::Element,i32), Reason> {
    let until = b.now().checked_add(Duration::from_secs(2)).unwrap_or(end).min(end);
    let mut retrying = false;
    let mut previous: Option<(B::Element, i32)> = None;
    let retry_error = |e| if e == Reason::Timeout && until < end { Reason::NotSupported } else { e };
    loop {
        let cap = if retrying { until } else { end };
        let mut get = || -> Result<_,Reason> {
            site("inspect_focus_hit");
            let element = step(b,cap,|| b.element(ctx,point,cap))?;
            site("inspect_focus_pid");
            if step(b,cap,|| b.pid(&element,cap))? != pid { return Err(Reason::PointRefused); }
            site("inspect_focus_kind");
            let kind = step(b,cap,|| b.kind(&element,cap))?;
            Ok((element,kind))
        };
        let (element,kind) = get().map_err(|e| if retrying { retry_error(e) } else { e })?;
        if kind == PANE {
            site("inspect_focus_pane");
            previous = None;
        } else if !confirm {
            return Ok((element,kind));
        } else {
            site("inspect_focus_unstable");
            if let Some((first, first_kind)) = previous.take() {
                if first_kind == kind && step(b,cap,|| b.same_element(ctx,&first,&element,cap))
                    .map_err(retry_error)?
                {
                    return Ok((element,kind));
                }
            }
            previous = Some((element,kind));
        }
        retrying = true;
        step(b,until,|| { b.sleep(POLL.min(until.saturating_duration_since(b.now()))); Ok(()) })
            .map_err(retry_error)?;
    }
}

fn inspect_text_box<B: Backend>(
    b: &B, ctx: &B::Context, point: Point, state: &WindowState, op: &Operation,
    patch: &Patch, end: Instant, stop: &mut StopNote, app:&str,
) -> Option<TextBox> {
    let focus = matches!(op,Operation::FocusOnly);
    // Diagnostics are fixed labels only. Keep the legacy SetText site unchanged.
    let mut site = |name| { if focus { stop.site = name; } };
    let (element,kind) = settled_element(b,ctx,point,state.pid,true,end,&mut site).ok()?;
    if notepad_document(app,op,kind) {
        stop.site="inspect_document_bounds";
        let rect=step(b,end,|| b.rect(&element,end)).ok()?;
        if !state.client.contains_rect(rect) || !contains_point(rect,point) || state.pid==b.own_pid() { return None; }
        stop.site="inspect_document_facts";
        let facts=step(b,end,|| b.facts(&element,kind,op,end)).ok()?;
        if !facts.enabled || facts.password!=Some(false) { return None; }
        stop.site="inspect_document_focusable";
        if !step(b,end,|| b.focusable(&element,end)).ok()? { return None; }
        stop.site="inspect_document_writable";
        step(b,end,|| b.verify_document(ctx,&element,end)).ok()?;
        stop.site="inspect_document_identity";
        let runtime_id=step(b,end,|| b.runtime_id(&element,end)).ok()?;
        if runtime_id.is_empty() { return None; }
        // A whole document could mask meaningful changes. Bind its identity but
        // keep every eligible image tile in the comparison for this route.
        return Some(TextBox {runtime_id,kind,rect,skip:0});
    }
    site("inspect_focus_rect");
    let rect = step(b,end,|| b.rect(&element,end)).ok()?;
    if !contains_point(rect,point) { return None; }
    site("inspect_focus_facts");
    let facts = step(b,end,|| b.facts(&element,kind,op,end)).ok()?;
    if focus {
        if let Some(refusal) = focus_field_refusal(facts) { site(refusal); return None; }
        site("inspect_focus_keyboard");
        if !step(b,end,|| b.focusable(&element,end)).ok()? { return None; }
    } else if !allows(op,facts) {
        return None;
    }
    site("inspect_focus_runtime_id");
    let runtime_id = step(b,end,|| b.runtime_id(&element,end)).ok()?;
    if runtime_id.is_empty() { return None; }
    let skip = text_box_mask(patch,state.window,rect);
    (skip != 0 || focus).then_some(TextBox { runtime_id,kind,rect,skip })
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
    let text_box = if matches!(operation,Operation::SetText(_) | Operation::FocusOnly) {
        stop.site = "inspect_element";
        let text_box = inspect_text_box(b,&ctx,point,&first.state,&operation,&patch,end,stop,app);
        if b.now() >= end { return Err(Reason::Timeout); }
        if text_box.is_none() && stop.site.starts_with("inspect_document_") { return Err(Reason::NotSupported); }
        if matches!(operation,Operation::FocusOnly) {
            if first.state.pid == b.own_pid() {
                stop.site = "inspect_focus_self";
                return Err(Reason::PointRefused);
            }
            if text_box.is_none() { return Err(Reason::NotSupported); }
        }
        text_box
    } else { None };
    stop.site = "inspect_patch_vs_picture";
    stop.compare_patch(&target.patch,&patch,text_box.as_ref().map_or(0,|field| field.skip))?;
    let preview = Frame::new(pixels.as_ref(),first.state.window,first.state.client,point)
        .ok_or(Reason::PointRefused)?.preview();
    stop.site = "inspect_warm";
    let warm = step(b,end,|| b.warm(&ctx,first.state.hwnd,end));
    if warm == Err(Reason::Timeout) { return Err(Reason::Timeout); }
    Ok(Inspection { app: app.to_owned(), operation, point, observed: first, patch, text_box, preview })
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

fn checked_char_target(b: &impl Backend, root: usize, pid: u32, end: Instant) -> Result<usize,Reason> {
    diagnose_char_target(b,root,pid,end).map_err(|(reason,_)| reason)
}

fn diagnose_char_target(b: &impl Backend, root: usize, pid: u32, end: Instant)
    -> Result<usize,(Reason,&'static str)>
{
    // Fixed labels only. Never log the HWND, PID, or text.
    let f = step(b,end,|| b.focus_window(root,end)).map_err(|reason| {
        let site = if reason == Reason::Timeout { "deliver_char_target_timeout" }
            else { "deliver_char_target_query_failed" };
        (reason,site)
    })?;
    let site = if f.hwnd == 0 { "deliver_char_target_missing" }
        else if f.pid != pid { "deliver_char_target_other_process" }
        else if f.root != root { "deliver_char_target_other_window" }
        else if f.pid == b.own_pid() { "deliver_char_target_own_process" }
        else { return Ok(f.hwnd); };
    Err((Reason::TargetChanged,site))
}

// A web combo box keeps the caret while UIA reports focus on its highlighted row.
// Accept only a row inside a list that this same approved field says it controls,
// and only when no other field in the window says it controls that list.
// Accepted limit (Owner, 2026-12-17): this does not prove where the caret is, so an app that
// hides the link, or moves the focus by itself, could take the text elsewhere in the same window.
fn text_focused<B: Backend>(
    b: &B, ctx: &B::Context, ready: &B::TextReady, target: &CharTarget, end: Instant,
) -> Result<bool,Reason> {
    match step(b,end,|| b.has_focus(ready,end))? {
        Some(true) => return Ok(true),
        Some(false) if target.combo => {}
        Some(false) => return Ok(false),
        None => return Err(Reason::Unavailable),
    }
    focus_on_own_row(b,ctx,ready,target,end)
}

fn focus_on_own_row<B: Backend>(
    b: &B, ctx: &B::Context, ready: &B::TextReady, target: &CharTarget, end: Instant,
) -> Result<bool,Reason> {
    let Some(row) = step(b,end,|| b.focused(ctx,end))? else { return Ok(false); };
    if step(b,end,|| b.pid(&row,end))? != target.pid
        || step(b,end,|| b.kind(&row,end))? != LIST_ITEM { return Ok(false); }
    let field = b.text_element(ready);
    let links = |e: &B::Element, list: &B::Element| -> Result<bool,Reason> {
        for linked in step(b,end,|| b.controlled(e,end))? {
            if step(b,end,|| b.same_element(ctx,&linked,list,end))? { return Ok(true); }
        }
        Ok(false)
    };
    let mut at = row;
    for _ in 0..4 {
        let Some(parent) = step(b,end,|| b.parent(ctx,&at,end))? else { return Ok(false); };
        if step(b,end,|| b.pid(&parent,end))? != target.pid { return Ok(false); }
        if step(b,end,|| b.kind(&parent,end))? == LIST {
            // The nearest list decides.
            if !links(field,&parent)? { return Ok(false); }
            let mut own = false;
            for other in step(b,end,|| b.text_fields(ctx,target.root,end))? {
                if !links(&other,&parent)? { continue; }
                if !step(b,end,|| b.same_element(ctx,&other,field,end))? { return Ok(false); }
                own = true;
            }
            return Ok(own);
        }
        at = parent;
    }
    Ok(false)
}

fn send_chars<B: Backend>(
    b: &B, ctx: &B::Context, ready: &B::TextReady, target: CharTarget, text: &str, end: Instant, stop: &mut StopNote,
) -> Result<(),Reason> {
    // Called only after issue. Even focus or selection alone can change the target.
    let until = b.now().checked_add(TEXT_FOCUS_WAIT).unwrap_or(end).min(end);
    stop.site = "deliver_focus_call_timeout";
    step(b,until,|| b.set_focus(ready,until)).inspect_err(|reason| {
        if *reason != Reason::Timeout { stop.site = "deliver_focus_refused"; }
    })?;
    stop.site = "deliver_focus_not_arrived";
    while !text_focused(b,ctx,ready,&target,until).inspect_err(|reason| {
        if *reason != Reason::Timeout { stop.site = "deliver_focus_query_failed"; }
    })? {
        step(b,until,|| { b.sleep(POLL.min(until.saturating_duration_since(b.now()))); Ok(()) })?;
    }

    let dest = if target.document {
        stop.site="deliver_document_before_select";
        if checked_char_target(b,target.root,target.pid,end)?!=target.candidate {return Err(Reason::TargetChanged);}
        if !step(b,end,|| b.front(target.root))? {return Err(Reason::NotInFront);}
        if !step(b,end,|| b.enabled_without_popup(target.root))? {return Err(Reason::OtherWindow);}
        target.candidate
    } else {
        diagnose_char_target(b,target.root,target.pid,end).map_err(|(reason,site)| {
            stop.site=site;
            reason
        })?
    };
    stop.site = "deliver_select";
    step(b,end,|| b.select_text(ready,end))?;
    stop.site = "deliver_char_focus_lost";
    if !text_focused(b,ctx,ready,&target,end).inspect_err(|reason| {
        if *reason != Reason::Timeout { stop.site = "deliver_char_focus_query_failed"; }
    })? {return Err(Reason::TargetChanged);}
    stop.site = "deliver_char_popup";
    if !step(b,end,|| b.enabled_without_popup(target.root))? {return Err(Reason::OtherWindow);}
    let candidate = diagnose_char_target(b,target.root,target.pid,end).map_err(|(reason,site)| {
        stop.site=site;
        reason
    })?;
    if candidate != dest {
        stop.site="deliver_char_target_handle_changed";
        return Err(Reason::TargetChanged);
    }
    stop.site="deliver_char_target_foreground_check";
    if !step(b,end,|| b.front(target.root))? {
        stop.site="deliver_char_target_not_foreground";
        return Err(Reason::NotInFront);
    }
    if b.now() >= end {
        stop.site="deliver_char_target_timeout";
        return Err(Reason::Timeout);
    }

    for unit in text.encode_utf16() {
        stop.site = "deliver_char_target_changed_while_typing";
        let focused = diagnose_char_target(b,target.root,target.pid,end)
            .map_err(|(reason,_)| if reason == Reason::Timeout { reason } else { Reason::TargetChanged })?;
        if focused != dest { return Err(Reason::TargetChanged); }
        stop.site = "deliver_char_front_lost_while_typing";
        if !step(b,end,|| b.front(target.root)).map_err(|reason|
            if reason == Reason::Timeout { reason } else { Reason::NotInFront })? {
            return Err(Reason::NotInFront);
        }
        stop.site = "deliver_char_post";
        if b.now() >= end { return Err(Reason::Timeout); }
        if !b.post_char(dest,unit) { return Err(Reason::Unavailable); }
    }
    Ok(())
}

// Focus alone is an effect; this function is reached only after the one approval is issued.
fn focus_only<B: Backend>(
    b: &B, element: &B::Element, root: usize, pid: u32, end: Instant, stop: &mut StopNote,
) -> Result<(),Reason> {
    stop.site = "deliver_focus_only";
    let until = b.now().checked_add(Duration::from_millis(500)).unwrap_or(end).min(end);
    step(b,until,|| b.set_element_focus(element,until))?;
    while !step(b,until,|| b.element_has_focus(element,until))? {
        step(b,until,|| { b.sleep(POLL.min(until.saturating_duration_since(b.now()))); Ok(()) })?;
    }
    checked_char_target(b,root,pid,until)?;
    if !step(b,until,|| b.enabled_without_popup(root))? { return Err(Reason::OtherWindow); }
    if !step(b,until,|| b.front(root))? { return Err(Reason::NotInFront); }
    Ok(())
}

fn deliver_diagnosed<B: Backend>(
    b: &B, inspected: Inspection<B::Process>, end: Instant, issue: impl FnOnce() -> bool,
    stop: &mut StopNote,
) -> Delivery {
    let mut preflight = || -> Result<(Prepared<B::Ready,B::TextReady,B::Element>,B::Context),Reason> {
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
        let text_box = inspected.text_box.as_ref();
        stop.compare_patch(&inspected.patch,&patch,text_box.map_or(0,|field| field.skip))?;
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
        let confirm = matches!(op, Operation::Click | Operation::SetText(_) | Operation::FocusOnly);
        stop.site = "deliver_element";
        let (element,kind) = settled_element(b,&ctx,inspected.point,o.state.pid,confirm,end,|_| {})?;
        stop.site = "deliver_rect";
        if confirm {
            let rect = step(b,end,|| b.rect(&element,end));
            let rect = if let Some(field) = text_box {
                stop.site = "deliver_same_text_box";
                let rect = rect.map_err(|_| Reason::TargetChanged)?;
                if kind != field.kind || rect != field.rect
                    || !step(b,end,|| b.runtime_id(&element,end))
                        .is_ok_and(|id| id == field.runtime_id)
                { return Err(Reason::TargetChanged); }
                stop.site = "deliver_rect";
                rect
            } else { rect? };
            if !contains_point(rect,inspected.point) { return Err(Reason::NotSupported); }
        }
        stop.site = "deliver_facts";
        let facts = step(b,end,|| b.facts(&element,kind,op,end))?;
        let document=notepad_document(&inspected.app,op,kind);
        let element = if document {
            stop.site="deliver_document_identity";
            if !text_box.is_some_and(|field| field.kind==DOCUMENT) {return Err(Reason::TargetChanged);}
            stop.site="deliver_document_facts";
            if !facts.enabled || facts.password!=Some(false) {return Err(Reason::NotSupported);}
            stop.site="deliver_document_focusable";
            if !step(b,end,|| b.focusable(&element,end))? {return Err(Reason::NotSupported);}
            element
        } else if matches!(op, Operation::Click) && kind == TEXT {
            if facts.password == Some(true) { return Err(Reason::NotSupported); }
            stop.site = "deliver_caption";
            caption_button(b,&ctx,element,o.state.pid,inspected.point,end)?
        } else {
            if !allows(op,facts) {
                if matches!(op,Operation::SetText(_)) {
                    if let Some(site) = set_text_refusal(facts) { stop.site=site; }
                }
                return Err(Reason::NotSupported);
            }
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
        let (ready, selected) = if matches!(op,Operation::SetText(_) | Operation::FocusOnly) {
            (None,Some(selected))
        } else {
            (Some(step(b,end,|| b.ready(&selected,op,end))?),None)
        };
        stop.site = "deliver_capture";
        let after_ready = capture_step(b,end,stop,|| b.observe(&inspected.app))?;
        stop.site = "deliver_state_after_ready";
        stop.compare_state(&o.state,&after_ready.state,o.owner != after_ready.owner)?;
        drop(after_ready);
        stop.site = "deliver_front";
        if !step(b,end,|| b.front(hwnd))? { return Err(Reason::NotInFront); }
        let ready = if let Some(element) = selected {
            if matches!(op,Operation::FocusOnly) {
                stop.site = "deliver_focus_target";
                if text_box.is_none() || o.state.pid == b.own_pid() {
                    return Err(Reason::TargetChanged);
                }
                if !step(b,end,|| b.focusable(&element,end))? { return Err(Reason::NotSupported); }
                if !step(b,end,|| b.enabled_without_popup(hwnd))? { return Err(Reason::OtherWindow); }
                if !step(b,end,|| b.front(hwnd))? { return Err(Reason::NotInFront); }
                return Ok((Prepared::Focus {element,root:hwnd,pid:o.state.pid},ctx));
            }
            let text = if document {
                stop.site="deliver_document_writable";
                step(b,end,|| b.ready_document(&ctx,element,end))?
            } else {
                stop.site="deliver_ready";
                step(b,end,|| b.ready_text(element,end))?
            };
            stop.site = "deliver_char_target";
            let candidate = checked_char_target(b,hwnd,o.state.pid,end)?;
            stop.site = "deliver_front";
            if !step(b,end,|| b.front(hwnd))? { return Err(Reason::NotInFront); }
            Prepared::Text(text,CharTarget {root:hwnd,pid:o.state.pid,candidate,document,combo:kind==COMBO_BOX})
        } else {
            Prepared::Direct(ready.expect("click or scroll has a prepared call"))
        };
        Ok((ready,ctx))
    };
    let (ready,ctx) = match preflight() {
        Ok(pair) => pair,
        Err(reason) => return Delivery::NotStarted(reason),
    };
    // ctx outlives the prepared COM call; on early stop release the call first.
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
    let sent = match (ready,&inspected.operation) {
        (Prepared::Direct(ready),_) => {
            stop.site = "issued_send"; // Existing click/scroll failures do not emit diagnostics.
            b.send(ready)
        }
        (Prepared::Focus {element,root,pid},Operation::FocusOnly) =>
            focus_only(b,&element,root,pid,end,stop).is_ok(),
        (Prepared::Text(ready,target),Operation::SetText(text)) =>
            send_chars(b,&ctx,&ready,target,text,end,stop).is_ok(),
        _ => unreachable!("prepared text without SetText"),
    };
    if sent { Delivery::Sent } else { Delivery::Unknown }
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
    fn window_action_comparison_preview_places_old_left_and_marks_new_right() {
        let sample=|color| Preview{rgb:vec![color;640*240*3],width:640,height:240,point:[410,110]};
        let a=sample(20);
        let b=sample(70);
        let pair=Preview::pair(&a,&b).unwrap();
        assert_eq!((pair.width,pair.height),(640,240));
        let w=(640-8)/2;
        assert!(pair.rgb[..3*w].iter().all(|&byte|byte==20));
        assert!(pair.rgb[3*w..3*(w+8)].iter().all(|&byte|byte==56));
        assert!(pair.rgb[3*(w+8)..3*640].iter().all(|&byte|byte==70));
        assert_eq!(pair.point,[w+8+w/2,110]);
        let mut moved=b;
        moved.point=[411,110];
        assert!(Preview::pair(&a,&moved).is_none());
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
        changed_tiles: Cell<u64>,
        runtime: Cell<Option<i32>>,
        delivery: Cell<bool>,
        focus_result: Cell<bool>,
        focus_late_reads: Cell<usize>,
        focused_row: Cell<Option<usize>>,
        field_links: Vec<(usize,Vec<usize>)>,
        window_fields: Vec<usize>,
        row_lost_on_select: Cell<bool>,
        share_on_select: Cell<bool>,
        shared_now: Cell<bool>,
        focus_unreadable: Cell<bool>,
        focusable: Cell<bool>,
        select_result: Cell<bool>,
        text_pattern: Cell<bool>,
        char_windows: Cell<[FocusWindow;2]>,
        char_script: Vec<(usize,FocusWindow)>,
        char_front_script: Vec<(usize,bool)>,
        expire_focus_call: Cell<Option<usize>>,
        move_focus_on_select: Cell<bool>,
        popup_on_select: Cell<bool>,
        char_front: Cell<[bool;2]>,
        process_id: Cell<u32>,
        expire_at_recheck: Cell<bool>,
        post_failure: Cell<Option<usize>>,
        char_units: RefCell<Vec<(usize,u16)>>,
        text_element: Cell<Option<usize>>,
        provider_calls: RefCell<Vec<(&'static str,usize)>>,
        sent: Cell<Option<usize>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {clock:Cell::new(Instant::now()),trace:RefCell::new(Vec::new()),
                fail:Cell::new(None),stall:Cell::new(None),changed:Cell::new(None),capture_error:Cell::new(None),image:None,
                front:Cell::new(false),raise_works:Cell::new(true),other:Cell::new(false),
                covered:Cell::new(false),nonclient:Cell::new(false),pane:Cell::new(0),
                candidate_pid:Cell::new(7),anchor_pid:Cell::new(7),facts:Cell::new(facts(BUTTON)),parents:Vec::new(),readings:Vec::new(),read_index:Cell::new(0),checked_handles:RefCell::new(Vec::new()),
                draw_changed:Cell::new(false),changed_tiles:Cell::new(0),runtime:Cell::new(Some(123456789)),delivery:Cell::new(true),focus_result:Cell::new(true),focus_late_reads:Cell::new(0),focused_row:Cell::new(None),field_links:Vec::new(),window_fields:Vec::new(),row_lost_on_select:Cell::new(false),share_on_select:Cell::new(false),shared_now:Cell::new(false),focus_unreadable:Cell::new(false),focusable:Cell::new(true),
                select_result:Cell::new(true),text_pattern:Cell::new(true),
                char_windows:Cell::new([FocusWindow{hwnd:11,pid:7,root:1};2]),
                char_script:Vec::new(),char_front_script:Vec::new(),expire_focus_call:Cell::new(None),
                move_focus_on_select:Cell::new(false),popup_on_select:Cell::new(false),
                char_front:Cell::new([true;2]),process_id:Cell::new(55),expire_at_recheck:Cell::new(false),
                post_failure:Cell::new(None),char_units:RefCell::new(Vec::new()),text_element:Cell::new(None),
                provider_calls:RefCell::new(Vec::new()),sent:Cell::new(None)}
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
            self.checked_handles.borrow_mut().clear();
            self.read_index.set(0); // Script starts afresh in the delivery phase.
            result
        }
        fn go(&self, i: Inspection<()>, allow: bool) -> Delivery {
            deliver_with(self,i,self.end(),|| {self.log("issue").unwrap(); allow})
        }
    }


    impl probe::ProbeBackend for Fake {
        fn native_scope(&self, e: &usize, _: &WindowState, _: Instant) -> Result<Option<()>,Reason> {
            self.log("probe_scope")?;
            if self.nonclient.get() { return Err(Reason::PointRefused); }
            Ok((self.kind(e,self.now())? == EDIT || *e == 202).then_some(()))
        }
        fn flags(&self, _: &usize, _: Instant) -> Result<probe::Flags,Reason> {
            self.log("probe_flags")?;
            Ok(probe::Flags{focused:self.focus_result.get(),focusable:true,value:true,text:false})
        }
    }

    fn probe_sample(b: &Fake) -> Result<(),Reason> {
        probe::sample(b,&(),"synthetic",[18,20],None,b.now()+Duration::from_secs(2),&Cell::new("test")).map(|_|())
    }

    #[test]
    fn probe_stays_read_only_and_detects_duplicate_or_stale_fields() {
        let mut b = Fake::new();
        b.front.set(true);
        b.readings = vec![reading(101,EDIT);4];
        assert_eq!(probe_sample(&b),Ok(()));
        let trace = b.trace.borrow();
        assert_eq!(trace.iter().filter(|&&s| s == "element").count(),4);
        for not_called in ["draw","warm","raise","ready","send","issue","set_focus","has_focus","parent"] {
            assert!(!trace.contains(&not_called),"{not_called}");
        }
        drop(trace);
        b.read_index.set(0);
        b.readings[1].identity = 102;
        assert_eq!(probe_sample(&b),Err(Reason::TargetChanged));
        b.read_index.set(0);
        b.readings[1].identity = 101;
        b.readings[1].rect = Rect([-7,-1088,120,-960]);
        assert_eq!(probe_sample(&b),Err(Reason::TargetChanged));
    }

    #[test]
    fn probe_refuses_protected_foreign_and_unverified_elements() {
        let b = Fake::new();
        b.front.set(true);
        b.facts.set(Facts{password:None,..facts(EDIT)});
        assert_eq!(probe_sample(&b),Err(Reason::NotSupported));
        b.facts.set(Facts{password:Some(true),..facts(EDIT)});
        assert_eq!(probe_sample(&b),Err(Reason::NotSupported));
        assert!(!b.trace.borrow().contains(&"probe_flags"));
        b.facts.set(facts(EDIT));
        b.anchor_pid.set(8);
        assert_eq!(probe_sample(&b),Err(Reason::PointRefused));
        b.anchor_pid.set(7);
        b.nonclient.set(true);
        assert_eq!(probe_sample(&b),Err(Reason::PointRefused));
        b.nonclient.set(false);
        b.covered.set(true);
        assert_eq!(probe_sample(&b),Err(Reason::PointRefused));
        b.covered.set(false);
        b.other.set(true);
        assert_eq!(probe_sample(&b),Err(Reason::OtherWindow));
        b.other.set(false);
        b.front.set(false);
        assert_eq!(probe_sample(&b),Err(Reason::NotInFront));
        b.front.set(true);
        b.trace.borrow_mut().clear();
        b.changed.set(Some(0));
        assert_eq!(probe_sample(&b),Err(Reason::TargetChanged));
    }

    #[test]
    fn probe_reports_stop_stage_without_more_reads() {
        let b = Fake::new();
        b.front.set(true);
        b.facts.set(facts(EDIT));
        let stage = Cell::new("test");
        let run = || probe::sample(&b,&(),"synthetic",[18,20],None,b.now()+Duration::from_secs(2),&stage).map(|_|());
        b.nonclient.set(true);
        assert_eq!(run(),Err(Reason::PointRefused));
        assert_eq!(stage.get(),"element_native_scope");
        b.nonclient.set(false);
        b.facts.set(Facts{password:None,..facts(EDIT)});
        assert_eq!(run(),Err(Reason::NotSupported));
        assert_eq!(stage.get(),"edit_attributes");
        assert!(!b.trace.borrow().contains(&"probe_flags"));
        b.facts.set(facts(EDIT));
        b.runtime.set(None);
        assert_eq!(run(),Err(Reason::NotSupported));
        assert_eq!(stage.get(),"edit_identity");
        b.front.set(false);
        assert_eq!(run(),Err(Reason::NotInFront));
        assert_eq!(stage.get(),"window_foreground");
    }

    #[test]
    fn probe_parent_walk_is_bounded_and_stops_on_foreign_parent() {
        let b = Fake::caption(vec![parent_of(GROUP),parent_of(GROUP),parent_of(GROUP),parent_of(EDIT)]);
        b.front.set(true);
        assert_eq!(probe_sample(&b),Err(Reason::NotSupported));
        assert_eq!(b.trace.borrow().iter().filter(|&&s| s == "parent").count(),3);
        let mut foreign = parent_of(EDIT);
        foreign.pid = 8;
        let b = Fake::caption(vec![foreign]);
        b.front.set(true);
        assert_eq!(probe_sample(&b),Err(Reason::PointRefused));
        assert!(!b.trace.borrow().contains(&"facts"));
        let b = Fake::caption(vec![parent_of(GROUP),parent_of(EDIT)]);
        b.front.set(true);
        assert_eq!(probe_sample(&b),Ok(()));
    }

    impl Backend for Fake {
        type Process=(); type Pixels=Vec<u8>; type Context=(); type Element=usize; type Ready=usize; type TextReady=usize;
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
            let mut pixels = self.image.as_ref().map_or_else(||vec![u8::from(self.draw_changed.get());128*128*4],
                |(_,pixels)|pixels.clone());
            // The default fixture's 96px patch is at picture origin [0,0].
            for tile in 0..64 {
                if self.changed_tiles.get() & (1 << tile) != 0 {
                    pixels[((tile/8)*12*128+(tile%8)*12)*4] ^= 1;
                }
            }
            Ok(pixels)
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
        fn runtime_id(&self,_:&usize,_:Instant)->Result<Vec<i32>,Reason> {
            self.log("runtime_id")?;
            Ok(self.runtime.get().into_iter().collect())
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
        fn ready(&self,e:&usize,op:&Operation,_:Instant)->Result<Self::Ready,Reason> {
            assert!(!matches!(op,Operation::SetText(_) | Operation::FocusOnly));
            self.log("ready")?;
            self.checked_handles.borrow_mut().push(("ready",*e));
            Ok(*e)
        }
        fn send(&self,e:Self::Ready)->bool {
            self.log("send").unwrap();
            self.checked_handles.borrow_mut().push(("send",e));
            self.sent.set(Some(e));
            self.provider_calls.borrow_mut().push(("NoArgument",e));
            self.delivery.get()
        }
        fn ready_text(&self,e:usize,_:Instant)->Result<usize,Reason> {
            self.log("ready")?;
            self.checked_handles.borrow_mut().push(("ready",e));
            if self.text_pattern.get() { Ok(e) } else { Err(Reason::NotSupported) }
        }
        fn verify_document(&self,_:&(),_:&usize,_:Instant)->Result<(),Reason> {
            self.log("verify_document")?;
            if self.text_pattern.get() {Ok(())} else {Err(Reason::NotSupported)}
        }
        fn ready_document(&self,ctx:&(),e:usize,end:Instant)->Result<usize,Reason> {
            self.log("ready_document")?;
            self.verify_document(ctx,&e,end)?;
            Ok(e)
        }
        fn focus_window(&self,_:usize,_:Instant)->Result<FocusWindow,Reason> {
            self.log("focus_window")?;
            let call = calls(self,"focus_window");
            let phase = usize::from(call > 1);
            self.front.set(self.char_front_script.iter().find(|(n,_)| *n==call)
                .map_or(self.char_front.get()[phase],|(_,front)| *front));
            if (phase == 1 && self.expire_at_recheck.get()) || self.expire_focus_call.get()==Some(call) {
                self.clock.set(self.now()+Duration::from_secs(30));
            }
            Ok(self.char_script.iter().find(|(n,_)| *n==call)
                .map_or(self.char_windows.get()[phase],|(_,window)| *window))
        }
        fn own_pid(&self)->u32 { self.process_id.get() }
        fn set_focus(&self,e:&usize,_:Instant)->Result<(),Reason> {
            self.log("set_focus")?;
            self.provider_calls.borrow_mut().push(("SetFocus",*e));
            self.text_element.set(Some(*e));
            Ok(())
        }
        fn has_focus(&self,e:&usize,_:Instant)->Result<Option<bool>,Reason> {
            self.log("has_focus")?;
            assert_eq!(Some(*e),self.text_element.get());
            if self.focus_unreadable.get() { return Ok(None); }
            let late=self.focus_late_reads.get();
            if late > 0 { self.focus_late_reads.set(late-1); return Ok(Some(false)); }
            Ok(Some(self.focus_result.get()))
        }
        fn focused(&self,_:&(),_:Instant)->Result<Option<usize>,Reason> {
            self.log("focused")?;
            Ok(self.focused_row.get())
        }
        fn text_element<'a>(&self,e:&'a usize)->&'a usize { e }
        fn controlled(&self,e:&usize,_:Instant)->Result<Vec<usize>,Reason> {
            self.log("controlled")?;
            let identity=self.reading(*e).map_or(*e,|r|r.identity);
            if identity==600 && self.shared_now.get() { return Ok(vec![302]); }
            Ok(self.field_links.iter().find(|(id,_)| *id==identity).map(|(_,l)| l.clone()).unwrap_or_default())
        }
        fn text_fields(&self,_:&(),hwnd:usize,_:Instant)->Result<Vec<usize>,Reason> {
            self.log("text_fields")?;
            assert_eq!(hwnd,1);
            Ok(self.window_fields.clone())
        }
        fn focusable(&self,_:&usize,_:Instant)->Result<bool,Reason> {
            self.log("focusable")?;
            Ok(self.focusable.get())
        }
        fn set_element_focus(&self,e:&usize,end:Instant)->Result<(),Reason> { self.set_focus(e,end) }
        fn element_has_focus(&self,e:&usize,end:Instant)->Result<bool,Reason> { Ok(self.has_focus(e,end)?==Some(true)) }
        fn select_text(&self,e:&usize,_:Instant)->Result<(),Reason> {
            self.log("select_text")?;
            assert_eq!(Some(*e),self.text_element.get());
            self.provider_calls.borrow_mut().push(("Select",*e));
            if self.move_focus_on_select.get() {self.focus_result.set(false);}
            if self.row_lost_on_select.get() {self.focused_row.set(None);}
            if self.share_on_select.get() {self.shared_now.set(true);}
            if self.popup_on_select.get() {self.other.set(true);}
            if self.select_result.get() {Ok(())} else {Err(Reason::Unavailable)}
        }
        fn post_char(&self,hwnd:usize,unit:u16)->bool {
            let mut units = self.char_units.borrow_mut();
            if units.is_empty() {
                self.log("send").unwrap();
                let e = self.text_element.get().expect("text focus was attempted");
                self.checked_handles.borrow_mut().push(("send",e));
                self.sent.set(Some(e));
            }
            self.log("post_char").unwrap();
            units.push((hwnd,unit));
            self.post_failure.get() != Some(units.len())
        }
    }

    const TEXT_DELIVERY_TAIL: &[&str] = &["observe","front","ready","focus_window","front",
        "issue","set_focus","has_focus","focus_window","select_text","has_focus","popup","focus_window","front",
        "focus_window","front","send","post_char",
        "focus_window","front","post_char",
        "focus_window","front","post_char",
        "focus_window","front","post_char"];

    fn text_units(text: &str) -> Vec<(usize,u16)> {
        text.encode_utf16().map(|unit|(11,unit)).collect()
    }

    #[test]
    fn set_text_verifies_issues_then_focuses_selects_and_posts_in_order() {
        let b=Fake::scripted(vec![edit_box()]);
        assert_eq!(b.go(b.inspected(Operation::SetText("動作確認".into())),true),Delivery::Sent);
        let trace=b.trace.borrow();
        let start=trace.iter().rposition(|&s| s=="observe").unwrap();
        assert_eq!(&trace[start..],TEXT_DELIVERY_TAIL);
        let selected=b.sent.get().unwrap();
        assert_eq!(&*b.provider_calls.borrow(),&[("SetFocus",selected),("Select",selected)]);
        assert_eq!(*b.char_units.borrow(),text_units("動作確認"));
        let b=Fake::scripted(vec![edit_box()]);
        assert_eq!(b.go(b.inspected(text_operation()),false),Delivery::NotStarted(Reason::Stopped));
        assert!(b.provider_calls.borrow().is_empty() && b.char_units.borrow().is_empty());
    }

    #[test]
    fn window_action_notepad_document_requires_a_verified_writable_range_and_keeps_pixels() {
        let edit=edit_box();
        let doc=Reading{facts:Facts{kind:DOCUMENT,value:false,read_only:None,..edit.facts},..edit};
        let inspect=|b:&Fake,app:&str| {
            let i=inspect_diagnosed(b,app,&target(),text_operation(),b.end(),&mut StopNote::at("test"));
            b.trace.borrow_mut().clear();
            b.read_index.set(0);
            i
        };

        let b=Fake::scripted(vec![doc]);
        let prepared=inspect(&b,NOTEPAD).unwrap_or_else(|r|panic!("{r:?}"));
        assert_eq!(prepared.text_box.as_ref().map(|field|(field.kind,field.skip)),Some((DOCUMENT,0)));
        assert_eq!(b.go(prepared,true),Delivery::Sent);
        assert_eq!(*b.char_units.borrow(),text_units("private text"));
        let trace=b.trace.borrow();
        assert_eq!(trace.iter().filter(|&&site| site=="issue").count(),1);
        assert!(trace.iter().position(|&s| s=="ready_document").unwrap()
            < trace.iter().position(|&s| s=="issue").unwrap());
        drop(trace);

        let b=Fake::scripted(vec![doc]);
        let prepared=inspect(&b,NOTEPAD).unwrap_or_else(|r|panic!("{r:?}"));
        b.changed_tiles.set(INNER);
        assert_eq!(b.go(prepared,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(calls(&b,"issue"),0);

        let b=Fake::scripted(vec![doc]);
        b.text_pattern.set(false);
        assert_eq!(inspect(&b,NOTEPAD).err(),Some(Reason::NotSupported));
        assert!(b.provider_calls.borrow().is_empty());
        b.text_pattern.set(true);
        let prepared=inspect(&b,NOTEPAD).unwrap_or_else(|r|panic!("{r:?}"));
        b.text_pattern.set(false);
        assert_eq!(b.go(prepared,true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(calls(&b,"issue"),0);

        let b=Fake::scripted(vec![doc]);
        let other=inspect(&b,"Other.App_0123456789abc").unwrap_or_else(|r|panic!("{r:?}"));
        assert!(other.text_box.is_none());
        assert_eq!(b.go(other,true),Delivery::NotStarted(Reason::NotSupported));
        assert_eq!(calls(&b,"ready_document"),0);

        let b=Fake::scripted(vec![Reading{facts:Facts{password:None,..doc.facts},..doc}]);
        assert_eq!(inspect(&b,NOTEPAD).err(),Some(Reason::NotSupported));
        let b=Fake::scripted(vec![doc]);
        let prepared=inspect(&b,NOTEPAD).unwrap_or_else(|r|panic!("{r:?}"));
        let mut target=b.char_windows.get();
        target[1].hwnd=999;
        b.char_windows.set(target);
        assert_eq!(b.go(prepared,true),Delivery::Unknown);
        assert_eq!(calls(&b,"select_text"),0);
        assert!(b.char_units.borrow().is_empty());
    }


    #[test]
    fn set_text_rejections_log_fixed_sites_and_never_issue() {
        let edit=edit_box().facts;
        let document=windows_sys::Win32::UI::Accessibility::UIA_DocumentControlTypeId;
        for (facts,site) in [
            (Facts{kind:document,..edit},"deliver_set_text_document"),
            (Facts{kind:BUTTON,..edit},"deliver_set_text_kind"),
            (Facts{enabled:false,..edit},"deliver_set_text_disabled"),
            (Facts{value:false,..edit},"deliver_set_text_value_unconfirmed"),
            (Facts{read_only:Some(true),..edit},"deliver_set_text_read_only"),
            (Facts{read_only:None,..edit},"deliver_set_text_writable_unknown"),
            (Facts{password:Some(true),..edit},"deliver_set_text_password"),
            (Facts{password:None,..edit},"deliver_set_text_password_unknown"),
        ] {
            let b=Fake::scripted(vec![Reading{facts,..edit_box()}]);
            let i=b.inspected(text_operation());
            let mut stop=StopNote::at("deliver");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| panic!("rejected text must never issue"),&mut stop),
                Delivery::NotStarted(Reason::NotSupported));
            assert_eq!(stop.site,site);
            assert!(!stop.line("NOT_SUPPORTED",DIAG_ID,Duration::ZERO).to_string().contains("private text"));
            assert!(b.provider_calls.borrow().is_empty());
            assert!(b.char_units.borrow().is_empty());
        }
        // A valid Edit or ComboBox still passes the exact prior policy.
        for kind in [EDIT,COMBO_BOX] {
            assert_eq!(set_text_refusal(Facts{kind,..edit}),None);
            assert!(allows(&text_operation(),Facts{kind,..edit}));
        }
    }

    #[test]
    fn set_text_refusals_before_issue_have_no_effects() {
        for (case,reason) in [(0,Reason::NotSupported),(1,Reason::TargetChanged),
            (2,Reason::TargetChanged),(3,Reason::TargetChanged),(4,Reason::TargetChanged),
            (5,Reason::NotInFront)] {
            let b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(text_operation());
            let mut windows=b.char_windows.get();
            match case {
                0 => b.text_pattern.set(false),
                1 => windows[0].hwnd=0,
                2 => windows[0].pid=8,
                3 => windows[0].root=2,
                4 => b.process_id.set(7),
                _ => b.char_front.set([false,true]),
            }
            b.char_windows.set(windows);
            assert_eq!(b.go(i,true),Delivery::NotStarted(reason));
            assert_eq!(calls(&b,"issue"),0);
            assert!(b.provider_calls.borrow().is_empty() && b.char_units.borrow().is_empty());
        }
    }

    #[test]
    fn set_text_post_issue_stops_are_unknown_without_typing() {
        for (case,site) in [(0,"deliver_focus_not_arrived"),(1,"deliver_select"),
            (3,"deliver_char_target_not_foreground"),
            (4,"deliver_char_target_timeout"),(5,"deliver_char_target_missing"),
            (6,"deliver_char_target_other_process"),(7,"deliver_char_target_other_window")] {
            let b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(text_operation());
            let mut windows=b.char_windows.get();
            match case {
                0 => b.focus_result.set(false),
                1 => b.select_result.set(false),
                3 => b.char_front.set([true,false]),
                4 => b.expire_at_recheck.set(true),
                5 => windows[1].hwnd=0,
                6 => windows[1].pid=8,
                _ => windows[1].root=2,
            }
            b.char_windows.set(windows);
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
                Delivery::Unknown);
            assert_eq!(stop.site,site);
            assert_eq!(calls(&b,"issue"),1);
            assert_eq!(calls(&b,"set_focus"),1);
            assert_eq!(calls(&b,"select_text"),usize::from(case==1 || case==3));
            assert_eq!(calls(&b,"focus_window"),match case {0=>1,3=>3,_=>2});
            assert!(b.char_units.borrow().is_empty());
        }
    }

    #[test]
    fn set_text_focus_stops_name_their_cause_and_type_nothing() {
        let plain=Fake::scripted(vec![edit_box()]);
        let i=plain.inspected(text_operation());
        assert_eq!(plain.go(i,true),Delivery::Sent);
        let at=|name| plain.trace.borrow().iter().position(|s| *s==name).unwrap();
        let (set,read)=(at("set_focus"),at("has_focus"));
        for (fail,stall,site,reads) in [
            (Some(set),None,"deliver_focus_refused",0),
            (None,Some(set),"deliver_focus_call_timeout",0),
            (Some(read),None,"deliver_focus_query_failed",1),
            (None,Some(read),"deliver_focus_not_arrived",1)] {
            let b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(text_operation());
            b.fail.set(fail);
            b.stall.set(stall);
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
                Delivery::Unknown);
            assert_eq!(stop.site,site);
            for (name,count) in [("issue",1),("set_focus",1),("has_focus",reads),("select_text",0)] {
                assert_eq!(calls(&b,name),count,"{site} {name}");
            }
            assert!(b.char_units.borrow().is_empty());
        }
    }

    #[test]
    fn set_text_waits_up_to_two_seconds_for_focus_and_asks_once() {
        // Reads happen every 100 ms: 19 late reads arrive at 1.9 s, 20 would need the full 2 s.
        for (late,result) in [(0,Delivery::Sent),(6,Delivery::Sent),(19,Delivery::Sent),(20,Delivery::Unknown)] {
            let b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(text_operation());
            b.focus_late_reads.set(late);
            let sent=result==Delivery::Sent;
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),result);
            if !sent { assert_eq!(stop.site,"deliver_focus_not_arrived"); }
            assert_eq!(calls(&b,"set_focus"),1);
            assert_eq!(calls(&b,"select_text"),usize::from(sent));
            assert_eq!(b.char_units.borrow().is_empty(),!sent);
        }
    }

    // The approved combo box keeps the caret, but UIA reports focus on a row of its list:
    // row 300, group 301, list 302. Handle 1000 is the approved field (identity 5).
    fn combo_with_focused_row() -> Fake {
        let mut b=Fake::scripted(vec![reading(5,COMBO_BOX)]);
        b.parents=[(300,LIST_ITEM),(301,GROUP),(302,LIST)].into_iter()
            .map(|(id,kind)| FakeParent {id,..parent_of(kind)}).collect();
        b.focus_result.set(false);
        b.focused_row.set(Some(300));
        b.field_links=vec![(5,vec![302])];
        b.window_fields=vec![600,1000,601];
        b
    }

    #[test]
    fn set_text_accepts_focus_on_a_row_of_the_approved_combo_boxs_own_list() {
        let b=combo_with_focused_row();
        let i=b.inspected(Operation::SetText(FOCUS_TEST_TEXT.into()));
        b.char_windows.set([focus_fixture(11),focus_fixture(12)]);
        assert_focus_delivery(&b,i,Delivery::Sent,None,FOCUS_TEST_TEXT,12);
        assert_eq!(calls(&b,"text_fields"),2); // Before selection and again before typing.
    }

    #[test]
    fn set_text_refuses_a_row_of_a_list_that_another_field_also_controls() {
        for (links,fields,pass) in [
            (vec![(5,vec![302]),(600,vec![302])],vec![600,1000],false), // Another field shares the list.
            (vec![(5,vec![302]),(600,vec![999,302])],vec![1000,600],false),
            (vec![(5,vec![302])],vec![600,601],false), // The approved field is not in the window.
            (vec![(5,vec![302])],vec![],false),
            (vec![(5,vec![302]),(600,vec![999])],vec![600,1000,601],true)] {
            let mut b=combo_with_focused_row();
            b.field_links=links;
            b.window_fields=fields;
            let i=b.inspected(text_operation());
            let mut stop=StopNote::at("test");
            let result=deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop);
            assert_eq!(result,if pass {Delivery::Sent} else {Delivery::Unknown});
            if !pass { assert_eq!(stop.site,"deliver_focus_not_arrived"); }
            assert_eq!(b.char_units.borrow().is_empty(),!pass);
        }
        // A second field that starts sharing the list after selection stops before any character.
        let mut b=combo_with_focused_row();
        b.window_fields=vec![1000,600];
        b.field_links=vec![(5,vec![302]),(600,vec![])];
        let i=b.inspected(text_operation());
        let mut stop=StopNote::at("test");
        b.share_on_select.set(true);
        assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),Delivery::Unknown);
        assert_eq!(stop.site,"deliver_char_focus_lost");
        assert!(b.char_units.borrow().is_empty());
    }

    #[test]
    fn set_text_stops_when_the_focus_state_is_unreadable() {
        for combo in [true,false] {
            let b=if combo {combo_with_focused_row()} else {Fake::scripted(vec![edit_box()])};
            b.focus_unreadable.set(true);
            let i=b.inspected(text_operation());
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
                Delivery::Unknown);
            assert_eq!(stop.site,"deliver_focus_query_failed");
            assert_eq!((calls(&b,"has_focus"),calls(&b,"focused"),calls(&b,"select_text")),(1,0,0));
            assert!(b.char_units.borrow().is_empty());
        }
    }

    #[test]
    fn set_text_accepts_a_combo_box_that_reports_its_own_focus() {
        // Seen on Hermes when no row is highlighted.
        let b=combo_with_focused_row();
        b.focus_result.set(true);
        b.focused_row.set(None);
        let i=b.inspected(text_operation());
        assert_eq!(b.go(i,true),Delivery::Sent);
        assert_eq!(calls(&b,"text_fields"),0);
    }

    #[test]
    fn set_text_refuses_a_focused_row_that_is_not_proven_to_be_the_fields_own() {
        for case in 0..11 {
            let mut b=combo_with_focused_row();
            match case {
                0=>b.field_links.clear(),
                1=>b.field_links=vec![(5,vec![999])],
                2=>b.field_links=vec![(5,vec![301])], // A link to something that is not the row's list.
                3=>b.focused_row.set(None),
                4=>b.parents[0].pid=8,
                5=>b.parents[2].pid=8,
                6=>b.parents[0].facts.kind=BUTTON,
                7=>b.parents[2].facts.kind=GROUP,
                8=>{b.parents.pop();},
                9=>b.parents.insert(1,FakeParent {id:400,..parent_of(LIST)}), // A nearer, unlinked list.
                _=>b.readings=vec![edit_box()], // A plain edit never uses this rule.
            }
            let i=b.inspected(text_operation());
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
                Delivery::Unknown,"case {case}");
            assert_eq!(stop.site,"deliver_focus_not_arrived","case {case}");
            assert_eq!((calls(&b,"set_focus"),calls(&b,"select_text")),(1,0),"case {case}");
            assert_eq!(calls(&b,"focused")==0,case==10,"case {case}");
            assert!(b.char_units.borrow().is_empty());
        }
    }

    #[test]
    fn set_text_row_focus_is_bounded_in_depth_and_stops_on_read_failure_or_loss() {
        for (groups,result) in [(3,Delivery::Sent),(4,Delivery::Unknown)] {
            let mut b=combo_with_focused_row();
            b.parents.splice(1..2,(0..groups).map(|n| FakeParent {id:400+n,..parent_of(GROUP)}));
            let i=b.inspected(text_operation());
            assert_eq!(b.go(i,true),result,"{groups} groups");
            assert_eq!(b.char_units.borrow().is_empty(),result!=Delivery::Sent);
        }
        let plain=combo_with_focused_row();
        let i=plain.inspected(text_operation());
        assert_eq!(plain.go(i,true),Delivery::Sent);
        for name in ["focused","controlled","parent","same","text_fields"] {
            let trace=plain.trace.borrow();
            let issued=trace.iter().position(|s| *s=="issue").unwrap();
            let at=issued+trace[issued..].iter().position(|s| *s==name).unwrap();
            let b=combo_with_focused_row();
            let i=b.inspected(text_operation());
            b.fail.set(Some(at));
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
                Delivery::Unknown);
            assert_eq!(stop.site,"deliver_focus_query_failed");
            assert!(b.char_units.borrow().is_empty());
        }
        let b=combo_with_focused_row();
        b.row_lost_on_select.set(true);
        let i=b.inspected(text_operation());
        assert_focus_delivery(&b,i,Delivery::Unknown,Some("deliver_char_focus_lost"),"",11);
    }

    const FOCUS_TEST_TEXT: &str = "\u{52d5}\u{4f5c}\u{78ba}\u{8a8d}";

    fn focus_fixture(hwnd: usize) -> FocusWindow { FocusWindow{hwnd,pid:7,root:1} }

    fn assert_focus_delivery(b:&Fake,i:Inspection<()>,result:Delivery,site:Option<&str>,posts:&str,hwnd:usize) {
        let mut stop=StopNote::at("test");
        assert_eq!(deliver_diagnosed(b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),result);
        if let Some(site)=site {assert_eq!(stop.site,site);}
        assert_eq!(calls(b,"issue"),1);
        assert_eq!(calls(b,"set_focus"),1);
        assert_eq!(calls(b,"select_text"),1);
        assert_eq!(*b.char_units.borrow(),posts.encode_utf16().map(|ch|(hwnd,ch)).collect::<Vec<_>>());
    }

    #[test]
    fn set_text_posts_only_to_the_window_focused_after_approval() {
        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::SetText(FOCUS_TEST_TEXT.into()));
        b.char_windows.set([focus_fixture(11),focus_fixture(12)]);
        assert_focus_delivery(&b,i,Delivery::Sent,None,FOCUS_TEST_TEXT,12);
        assert_eq!(calls(&b,"focus_window"),7);
    }

    #[test]
    fn set_text_stops_before_typing_when_anything_moves_after_selection() {
        for (case,site) in ["deliver_char_target_handle_changed","deliver_char_focus_lost","deliver_char_popup",
            "deliver_char_target_other_process","deliver_char_target_other_window","deliver_char_target_missing"].into_iter().enumerate() {
            let mut b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(Operation::SetText(FOCUS_TEST_TEXT.into()));
            b.char_windows.set([focus_fixture(11),focus_fixture(12)]);
            match case {
                0=>b.char_script.push((3,focus_fixture(13))),
                1=>b.move_focus_on_select.set(true),
                2=>b.popup_on_select.set(true),
                3=>b.char_script.push((3,FocusWindow{pid:8,..focus_fixture(12)})),
                4=>b.char_script.push((3,FocusWindow{root:2,..focus_fixture(12)})),
                _=>b.char_script.push((3,focus_fixture(0))),
            }
            assert_focus_delivery(&b,i,Delivery::Unknown,Some(site),"",12);
            assert_eq!(calls(&b,"focus_window"),if case==1 || case==2 {2} else {3});
        }
    }

    #[test]
    fn set_text_stops_midway_when_the_target_or_foreground_moves() {
        for case in 0..6 {
            let mut b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(Operation::SetText(FOCUS_TEST_TEXT.into()));
            b.char_windows.set([focus_fixture(11),focus_fixture(12)]);
            let mut site="deliver_char_target_changed_while_typing";
            match case {
                0=>b.char_script.push((6,focus_fixture(13))),
                1=>b.char_script.push((6,FocusWindow{pid:8,..focus_fixture(12)})),
                2=>b.char_script.push((6,FocusWindow{root:2,..focus_fixture(12)})),
                3=>b.char_script.push((6,focus_fixture(0))),
                4=>{b.char_front_script.push((6,false));site="deliver_char_front_lost_while_typing";}
                _=>b.expire_focus_call.set(Some(6)),
            }
            assert_focus_delivery(&b,i,Delivery::Unknown,Some(site),"\u{52d5}\u{4f5c}",12);
            assert_eq!(calls(&b,"focus_window"),6);
        }
    }

    #[test]
    fn set_text_notepad_document_stops_midway_when_the_target_moves() {
        let edit=edit_box();
        let doc=Reading{facts:Facts{kind:DOCUMENT,value:false,read_only:None,..edit.facts},..edit};
        let mut b=Fake::scripted(vec![doc]);
        let i=inspect_diagnosed(&b,NOTEPAD,&target(),Operation::SetText(FOCUS_TEST_TEXT.into()),
            b.end(),&mut StopNote::at("test")).unwrap();
        b.trace.borrow_mut().clear();
        b.read_index.set(0);
        b.char_script.push((6,focus_fixture(12)));
        assert_focus_delivery(&b,i,Delivery::Unknown,Some("deliver_char_target_changed_while_typing"),"\u{52d5}\u{4f5c}",11);
        assert_eq!(calls(&b,"focus_window"),6);
    }

    #[test]
    fn set_text_post_failure_stops_at_the_failed_unit() {
        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::SetText("動作確認".into()));
        b.post_failure.set(Some(3));
        let mut stop=StopNote::at("test");
        assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
            Delivery::Unknown);
        assert_eq!(stop.site,"deliver_char_post");
        assert_eq!(&*b.char_units.borrow(),&text_units("動作確"));
        assert_eq!(calls(&b,"issue"),1);
    }

    #[test]
    fn set_text_posts_surrogates_high_then_low() {
        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::SetText("A\u{20000}B".into()));
        assert_eq!(b.go(i,true),Delivery::Sent);
        assert_eq!(&*b.char_units.borrow(),&[(11,0x41),(11,0xd840),(11,0xdc00),(11,0x42)]);
    }

    #[test]
    fn click_and_scroll_never_call_set_focus() {
        for (op,selected) in [(Operation::Click,101),(Operation::Scroll(Direction::Down),102)] {
            let b=Fake::new();
            let i=b.inspected(op);
            assert_eq!(b.go(i,true),Delivery::Sent);
            assert_eq!(&*b.provider_calls.borrow(),&[("NoArgument",selected)]);
            assert!(b.char_units.borrow().is_empty());
            assert_eq!(calls(&b,"focus_window"),0);
        }
    }

    #[test]
    fn window_action_focus_only_issues_then_focuses_the_exact_field_without_input() {
        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::FocusOnly);
        assert_eq!(b.go(i,true),Delivery::Sent);
        let trace=b.trace.borrow();
        let issue=trace.iter().position(|&s|s=="issue").unwrap();
        assert_eq!(&trace[issue..],&["issue","set_focus","has_focus","focus_window","popup","front"]);
        assert_eq!(&*b.provider_calls.borrow(),&[("SetFocus",1001)]);
        assert!(b.char_units.borrow().is_empty());
        assert_eq!(calls(&b,"select_text"),0);
        assert_eq!(calls(&b,"send"),0);
    }

    #[test]
    fn window_action_focus_only_refuses_password_unknown_readonly_and_non_focusable_fields() {
        let base=edit_box();
        for (properties,focusable,site) in [
            (Facts{password:Some(true),..base.facts},true,"inspect_focus_password"),
            (Facts{password:None,..base.facts},true,"inspect_focus_password"),
            (Facts{read_only:Some(true),..base.facts},true,"inspect_focus_writable"),
            (Facts{enabled:false,..base.facts},true,"inspect_focus_disabled"),
            (Facts{value:false,..base.facts},true,"inspect_focus_value"),
            (facts(BUTTON),true,"inspect_focus_kind"),
            (base.facts,false,"inspect_focus_keyboard"),
        ] {
            let b=Fake::scripted(vec![Reading{facts:properties,..base}]);
            b.focusable.set(focusable);
            let mut note=StopNote::at("test");
            assert_eq!(inspect_diagnosed(&b,"fixture",&target(),Operation::FocusOnly,b.end(),&mut note).err(),
                Some(Reason::NotSupported));
            assert_eq!(note.site,site);
            assert!(b.provider_calls.borrow().is_empty());
        }
    }

    #[test]
    fn window_action_focus_only_diagnoses_an_unsettled_pane_or_missing_identity() {
        for (case,site) in [(0,"inspect_focus_pane"),(1,"inspect_focus_runtime_id"),
            (2,"inspect_focus_rect"),(3,"inspect_focus_pid")] {
            let base=edit_box();
            let reading=match case {
                0=>Reading{facts:facts(PANE),..base},
                2=>Reading{rect:Rect([0,0,0,0]),..base},
                3=>Reading{pid:8,..base},
                _=>base,
            };
            let b=Fake::scripted(vec![reading]);
            if case==1 {b.runtime.set(None);}
            let mut note=StopNote::at("test");
            assert_eq!(inspect_diagnosed(&b,"fixture",&target(),Operation::FocusOnly,b.end(),&mut note).err(),
                Some(Reason::NotSupported));
            assert_eq!(note.site,site);
            assert!(b.provider_calls.borrow().is_empty());
        }
    }

    #[test]
    fn window_action_focus_only_never_focuses_before_approval_or_after_identity_changes() {
        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::FocusOnly);
        assert_eq!(b.go(i,false),Delivery::NotStarted(Reason::Stopped));
        assert!(b.provider_calls.borrow().is_empty());

        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::FocusOnly);
        b.runtime.set(Some(999));
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(calls(&b,"issue"),0);
        assert!(b.provider_calls.borrow().is_empty());

        let b=Fake::scripted(vec![edit_box()]);
        let i=b.inspected(Operation::FocusOnly);
        let changed=0x7f00_0000_0000_0000; // Seven tiles below the fixture's mask.
        assert_eq!(i.text_box.as_ref().unwrap().skip & changed,0);
        b.changed_tiles.set(changed);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(calls(&b,"issue"),0);
    }

    #[test]
    fn window_action_focus_only_missing_or_foreign_focus_is_unknown_without_retry() {
        for (focused,pid,front) in [(false,7,true),(true,8,true),(true,7,false)] {
            let b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(Operation::FocusOnly);
            b.focus_result.set(focused);
            b.char_windows.set([FocusWindow{hwnd:11,pid,root:1};2]);
            b.char_front.set([front,true]);
            let mut stop=StopNote::at("test");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),|| {b.log("issue").unwrap(); true},&mut stop),
                Delivery::Unknown);
            assert_eq!(stop.site,"deliver_focus_only");
            assert_eq!(calls(&b,"set_focus"),1);
            assert_eq!(calls(&b,"select_text"),0);
            assert!(b.char_units.borrow().is_empty());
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
            if kind==BUTTON {
                assert_eq!(&*steady.trace.borrow(),DELIVER);
            } else {
                let trace=steady.trace.borrow();
                let ready=DELIVER.iter().position(|&s|s=="ready").unwrap();
                assert_eq!(&trace[..ready],&DELIVER[..ready]);
                assert_eq!(&trace[ready..],TEXT_DELIVERY_TAIL);
            }
            let good=reading(2,kind);
            // The two handles for identity 2 differ. The earlier one would fail the rectangle check.
            let b=Fake::scripted(vec![reading(1,GROUP),Reading{rect:Rect([0,0,0,0]),..good},good]);
            assert_eq!(b.go(b.inspected(op()),true),Delivery::Sent);
            assert_eq!(calls(&b,"element"),3);
            assert_eq!(calls(&b,"same"),1);
            assert_eq!(calls(&b,"send"),1);
            assert_eq!(&*b.checked_handles.borrow(),&[("rect",1002),("facts",1002),("ready",1002),("send",1002)]);
            if kind!=BUTTON {
                assert_eq!(*b.char_units.borrow(),text_units("動作確認"));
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

    const FIXTURE_BOX: Rect = Rect([-8,-1088,52,-1040]);
    const INNER: u64 = 0x1f1f1f1f;
    const FIXTURE_RING: u64 = 0x003f_3f3f_3f3f;
    const OUTER_7: u64 = 0x7f00_0000_0000_0000;
    const OUTER_6: u64 = 0x3f00_0000_0000_0000;

    fn text_operation() -> Operation { Operation::SetText("private text".into()) }

    fn edit_box() -> Reading { Reading { rect:FIXTURE_BOX, ..reading(1,EDIT) } }

    fn inspect_box(b: &Fake, stop: &mut StopNote) -> Result<Inspection<()>,Reason> {
        inspect_diagnosed(b,"fixture",&target(),text_operation(),b.end(),stop)
    }

    #[test]
    fn text_box_masks_twenty_interior_tiles_in_both_phases_but_click_does_not() {
        let b=Fake::scripted(vec![edit_box()]);
        b.changed_tiles.set(INNER);
        let i=inspect_box(&b,&mut StopNote::at("inspect")).unwrap_or_else(|r| panic!("{r:?}"));
        assert_eq!(i.text_box.as_ref().map(|f| f.skip),Some(FIXTURE_RING));
        assert_eq!(INNER.count_ones(),20);
        assert_eq!(&*b.trace.borrow(),&["prepare","observe","draw","observe","popup",
            "element","pid","kind","sleep","element","pid","kind","same","rect","facts","runtime_id","warm"]);
        b.changed_tiles.set(0);
        assert_eq!(b.go(i,true),Delivery::Sent);
        assert_eq!(calls(&b,"send"),1);

        let b=Fake::scripted(vec![Reading{facts:facts(BUTTON),..edit_box()}]);
        b.changed_tiles.set(INNER);
        assert_eq!(inspect_with(&b,"fixture",&target(),Operation::Click,b.end()).err(),
            Some(Reason::TargetChanged));
        b.changed_tiles.set(0);
        let i=b.inspected(Operation::Click);
        b.changed_tiles.set(INNER);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(calls(&b,"runtime_id"),0);
    }

    #[test]
    fn text_box_keeps_outer_threshold_and_diagnoses_masked_stops() {
        for count in [6,7] {
            let outer=if count==6 { OUTER_6 } else { OUTER_7 };
            let b=Fake::scripted(vec![edit_box()]);
            b.changed_tiles.set(INNER|outer);
            let mut stop=StopNote::at("inspect");
            assert_eq!(inspect_box(&b,&mut stop).err(),(count==7).then_some(Reason::TargetChanged));
            if count==7 {
                assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,Duration::ZERO).to_string(),
                    "[DIAG] window_action stop=TARGET_CHANGED site=inspect_patch_vs_picture tiles=7 mask=7f00000000000000 skipped=30 raised=0 attempts=1 ms=0 action=0123abcd");
            }

            let b=Fake::scripted(vec![edit_box()]);
            let i=b.inspected(text_operation());
            b.changed_tiles.set(INNER|outer);
            let mut stop=StopNote::at("deliver");
            let result=deliver_diagnosed(&b,i,b.end(),||true,&mut stop);
            if count==7 {
                assert_eq!(result,Delivery::NotStarted(Reason::TargetChanged));
                assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,Duration::ZERO).to_string(),
                    "[DIAG] window_action stop=TARGET_CHANGED site=deliver_patch_after_raise tiles=7 mask=7f00000000000000 skipped=30 raised=1 attempts=1 ms=0 action=0123abcd");
                assert_eq!(calls(&b,"send"),0);
            } else { assert_eq!(result,Delivery::Sent); }
        }
    }

    #[test]
    fn text_box_refuses_replacement_and_unreadable_identity_before_send() {
        let edit=edit_box();
        for (later,id,fail) in [
            (edit,Some(9),None),
            (Reading{rect:Rect([-8,-1088,53,-1040]),..edit},Some(123456789),None),
            (Reading{facts:facts(COMBO_BOX),..edit},Some(123456789),None),
            (edit,None,None),
            (edit,Some(123456789),Some(19)),
        ] {
            let b=Fake::scripted(vec![edit,edit,later,later]);
            let i=inspect_box(&b,&mut StopNote::at("inspect")).unwrap_or_else(|r| panic!("{r:?}"));
            assert_eq!(i.text_box.as_ref().map(|f| f.skip),Some(FIXTURE_RING));
            b.trace.borrow_mut().clear();
            b.runtime.set(id);
            b.fail.set(fail);
            let mut stop=StopNote::at("deliver");
            assert_eq!(deliver_diagnosed(&b,i,b.end(),||panic!("no issue"),&mut stop),
                Delivery::NotStarted(Reason::TargetChanged));
            assert_eq!(stop.site,"deliver_same_text_box");
            assert_eq!(calls(&b,"send"),0);
        }
    }

    #[test]
    fn text_box_falls_back_with_no_eligible_element_or_runtime_id() {
        let edit=edit_box();
        for (field,id) in [
            (Reading{facts:facts(BUTTON),..edit},Some(123456789)),
            (Reading{facts:Facts{read_only:Some(true),..edit.facts},..edit},Some(123456789)),
            (Reading{pid:8,..edit},Some(123456789)),
            (edit,None),
        ] {
            let b=Fake::scripted(vec![field]);
            b.runtime.set(id);
            b.changed_tiles.set(0x0303_0301);
            let mut stop=StopNote::at("inspect");
            assert_eq!(inspect_box(&b,&mut stop).err(),Some(Reason::TargetChanged));
            assert_eq!(stop.line("TARGET_CHANGED",DIAG_ID,Duration::ZERO).to_string(),
                "[DIAG] window_action stop=TARGET_CHANGED site=inspect_patch_vs_picture tiles=7 mask=0000000003030301 raised=0 attempts=1 ms=0 action=0123abcd");
        }
    }

    #[test]
    fn text_box_minimum_sixteen_and_partial_tiles() {
        let target=target();
        let full=Rect([-8,-1088,88,-992]);
        let six_rows=Rect([-8,-1088,88,-1016]);
        let cut=Rect([-7,-1088,52,-1040]);
        assert_eq!(text_box_mask(&target.patch,target.state.window,full),0);
        assert_eq!(text_box_mask(&target.patch,target.state.window,six_rows).count_zeros(),16);
        assert_eq!(text_box_mask(&target.patch,target.state.window,cut),FIXTURE_RING);
        for (rect,pass) in [(full,false),(six_rows,true)] {
            let b=Fake::scripted(vec![Reading{rect,..edit_box()}]);
            b.changed_tiles.set(0x7f);
            assert_eq!(inspect_box(&b,&mut StopNote::at("inspect")).err(),
                (!pass).then_some(Reason::TargetChanged));
        }
        let b=Fake::scripted(vec![Reading{rect:cut,..edit_box()}]);
        b.changed_tiles.set(OUTER_6|(1 << 6)); // The first tile beyond the widened edge still counts.
        assert_eq!(inspect_box(&b,&mut StopNote::at("inspect")).err(),Some(Reason::TargetChanged));
    }

    #[test]
    fn inspect_text_box_waits_for_matching_edit_after_pane() {
        let b=Fake::scripted(vec![reading(3,PANE),edit_box(),edit_box()]);
        b.changed_tiles.set(INNER);
        let i=inspect_box(&b,&mut StopNote::at("inspect")).unwrap_or_else(|r| panic!("{r:?}"));
        assert_eq!(i.text_box.as_ref().map(|f| f.skip),Some(FIXTURE_RING));
        assert_eq!(calls(&b,"element"),3);
        assert_eq!(calls(&b,"same"),1);
        assert_eq!(calls(&b,"runtime_id"),1);
        assert_eq!(&*b.checked_handles.borrow(),&[("rect",1002),("facts",1002)]);
    }

    const CHANGED_BORDER_ROWS: u64 = 0x00ff_0000_0000_ff00;
    const CHAT_BOX_WIDE: Rect = Rect([-8,-1070,88,-1010]);
    const CHAT_BOX_NARROW: Rect = Rect([5,-1070,75,-1010]);

    #[test]
    fn text_box_ring_absorbs_the_two_chat_border_rows_but_not_the_outer_row() {
        for (rect,skip,remaining) in [
            (CHAT_BOX_WIDE,0x00ff_ffff_ffff_ff00,0),
            (CHAT_BOX_NARROW,0x007e_7e7e_7e7e_7e00,0x0081_0000_0000_8100),
        ] {
            for (changed,expected) in [(CHANGED_BORDER_ROWS,Delivery::Sent),
                (0x7f,Delivery::NotStarted(Reason::TargetChanged))] {
                let b=Fake::scripted(vec![Reading{rect,..edit_box()}]);
                let i=b.inspected(text_operation());
                let actual_skip=i.text_box.as_ref().map(|f| f.skip);
                assert_eq!(actual_skip,Some(skip));
                assert_eq!(CHANGED_BORDER_ROWS & !skip,remaining);
                b.changed_tiles.set(changed);
                assert_eq!(b.go(i,true),expected);
                assert_eq!(calls(&b,"send"),usize::from(expected==Delivery::Sent));
            }
        }
    }

    #[test]
    fn text_box_ring_keeps_tiles_only_partially_inside_the_widened_edge() {
        let b=Fake::scripted(vec![Reading{rect:CHAT_BOX_NARROW,..edit_box()}]);
        let i=b.inspected(text_operation());
        let skip=i.text_box.as_ref().unwrap().skip;
        assert_eq!(skip & 0xff00,0x7e00); // Tile 8 crosses the widened left edge by 1px.
        b.changed_tiles.set(OUTER_6|(1 << 8));
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(calls(&b,"send"),0);
    }

    #[test]
    fn text_box_ring_falls_back_if_widening_leaves_fewer_than_sixteen_tiles() {
        let target=target();
        let inner_only=Rect([-8,-1070,88,-992]);
        let full=Rect([-8,-1088,88,-992]);
        let skip=text_box_mask(&target.patch,target.state.window,inner_only);
        assert_eq!(skip,0xffff_ffff_ffff_0000);
        assert_eq!(skip.count_zeros(),16);
        assert_eq!(text_box_mask(&target.patch,target.state.window,full),0);

        let b=Fake::scripted(vec![Reading{rect:inner_only,..edit_box()}]);
        let i=b.inspected(text_operation());
        assert_eq!(i.text_box.as_ref().map(|f| f.skip),Some(skip));
        b.changed_tiles.set(0xff00);
        assert_eq!(b.go(i,true),Delivery::NotStarted(Reason::TargetChanged));
        assert_eq!(calls(&b,"send"),0);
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
        assert_eq!(stop.compare_patch(&patch,&patch,0),Ok(()));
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
        let b=Fake::new(); b.facts.set(facts(EDIT));
        let i=b.inspected(Operation::SetText("動作確認".into()));
        b.pane.set(2);
        assert_eq!(b.go(i,true),Delivery::Sent); assert_eq!(b.sent.get(),Some(101));
        assert_eq!(*b.char_units.borrow(),text_units("動作確認"));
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
