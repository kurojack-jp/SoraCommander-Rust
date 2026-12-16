//! Opt-in local console diagnostic. Never used by the Broker or MCP.
use super::*;
use std::{cell::Cell, ffi::OsString, io::{self, IsTerminal}, process::ExitCode};

const FLAG: &str = "--inspect-text-field";
const SAMPLE_TIME: Duration = Duration::from_secs(4);
const OWNER_TIME: Duration = Duration::from_secs(8);
const X_OFFSETS: [i32; 3] = [0, -8, 8];

pub(super) trait ProbeBackend: Backend {
    // None means the provider has no native window on this element.
    fn native_scope(&self, e: &Self::Element, state: &WindowState, end: Instant)
        -> Result<Option<()>, Reason>;
    fn flags(&self, e: &Self::Element, end: Instant) -> Result<Flags, Reason>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Flags {
    pub(super) focused: bool,
    pub(super) focusable: bool,
    pub(super) value: bool,
    pub(super) text: bool,
}

pub(super) struct Field<E> {
    element: E,
    id: Vec<i32>,
    rect: Rect,
    flags: Flags,
}

fn points(state: &WindowState, relative: Point) -> Result<[Point; 3], Reason> {
    let x = state.window.0[0].checked_add(relative[0]).ok_or(Reason::PointRefused)?;
    let y = state.window.0[1].checked_add(relative[1]).ok_or(Reason::PointRefused)?;
    let mut result = [[x,y]; 3];
    for (p, dx) in result.iter_mut().zip(X_OFFSETS) {
        p[0] = x.checked_add(dx).ok_or(Reason::PointRefused)?;
        if !contains_point(state.client,*p) { return Err(Reason::PointRefused); }
    }
    Ok(result)
}

fn checked_point(b: &impl ProbeBackend, state: &WindowState, p: Point, end: Instant, stage: &Cell<&'static str>)
    -> Result<(),Reason> {
    stage.set("window_popup");
    if !step(b,end,|| b.enabled_without_popup(state.hwnd))? { return Err(Reason::OtherWindow); }
    stage.set("window_foreground");
    if !step(b,end,|| b.front(state.hwnd))? { return Err(Reason::NotInFront); }
    stage.set("point_window_root");
    if step(b,end,|| b.point_root(p,end))? != state.hwnd { return Err(Reason::PointRefused); }
    Ok(())
}

fn field<B: ProbeBackend>(b: &B, ctx: &B::Context, state: &WindowState, p: Point, end: Instant, stage: &Cell<&'static str>)
    -> Result<Field<B::Element>,Reason> {
    checked_point(b,state,p,end,stage)?;
    stage.set("point_element");
    let mut e = step(b,end,|| b.element(ctx,p,end))?;
    let mut candidate = None;
    for depth in 0..=3 {
        stage.set("element_process");
        if step(b,end,|| b.pid(&e,end))? != state.pid { return Err(Reason::PointRefused); }
        stage.set("element_native_scope");
        let scoped = step(b,end,|| b.native_scope(&e,state,end))?.is_some();
        stage.set("element_kind");
        let kind = step(b,end,|| b.kind(&e,end))?;
        if kind == EDIT {
            stage.set("multiple_edits");
            if candidate.is_some() { return Err(Reason::NotSupported); }
            stage.set("edit_bounds");
            let rect = step(b,end,|| b.rect(&e,end))?;
            if !state.client.contains_rect(rect) || !contains_point(rect,p) { return Err(Reason::PointRefused); }
            // Delay all field metadata (including password) until a native anchor is proven.
            stage.set("edit_scope_parent");
            let parent = if !scoped && depth < 3 { step(b,end,|| b.parent(ctx,&e,end))? } else { None };
            candidate = Some((e,rect));
            if scoped { break; }
            stage.set("edit_scope_unproven");
            e = parent.ok_or(Reason::NotSupported)?;
        } else {
            if scoped {
                if candidate.is_some() { break; }
                stage.set("no_edit_at_point");
                return Err(Reason::NotSupported);
            }
            // Do not search beyond unrelated controls or candidate depth.
            stage.set(if candidate.is_some() { "edit_scope_unproven" } else { "no_edit_at_point" });
            if !matches!(kind,TEXT | GROUP | PANE) || depth == 3 { return Err(Reason::NotSupported); }
            stage.set("point_parent");
            e = step(b,end,|| b.parent(ctx,&e,end))?.ok_or(Reason::NotSupported)?;
        }
    }
    stage.set("no_edit_at_point");
    let (e,rect) = candidate.ok_or(Reason::NotSupported)?;
    stage.set("edit_attributes");
    let facts = step(b,end,|| b.facts(&e,EDIT,&Operation::FocusOnly,end))?;
    if !facts.enabled || facts.password != Some(false) || (facts.value && facts.read_only != Some(false)) {
        return Err(Reason::NotSupported);
    }
    stage.set("edit_identity");
    let id = step(b,end,|| b.runtime_id(&e,end))?;
    if id.is_empty() { return Err(Reason::NotSupported); }
    stage.set("edit_focus_or_pattern_flags");
    let flags = step(b,end,|| b.flags(&e,end))?;
    checked_point(b,state,p,end,stage)?;
    Ok(Field { element:e,id,rect,flags })
}

fn same_window<P>(a: &Observed<P>, b: &Observed<P>) -> Result<(),Reason> {
    if a.state == b.state && a.owner == b.owner { Ok(()) } else { Err(Reason::TargetChanged) }
}

fn same_field<B: ProbeBackend>(b: &B, ctx: &B::Context, a: &Field<B::Element>,
    other: &Field<B::Element>, end: Instant) -> Result<(),Reason> {
    if a.rect != other.rect || a.id != other.id
        || !step(b,end,|| b.same_element(ctx,&a.element,&other.element,end))?
    { return Err(Reason::TargetChanged); }
    Ok(())
}

pub(super) fn sample<B: ProbeBackend>(b: &B, ctx: &B::Context, app: &str,
    relative: Point, expected: Option<&Observed<B::Process>>, end: Instant,
    stage: &Cell<&'static str>)
    -> Result<(Observed<B::Process>,Field<B::Element>),Reason> {
    stage.set("window_select");
    let first = step(b,end,|| b.observe(app).map_err(capture_reason))?;
    stage.set("window_identity");
    if let Some(expected) = expected { same_window(expected,&first)?; }
    if first.state.pid == b.own_pid() { return Err(Reason::PointRefused); }
    stage.set("sample_points");
    let [center,left,right] = points(&first.state,relative)?;
    let field_at = |p| field(b,ctx,&first.state,p,end,stage);
    let chosen = field_at(center)?;
    // Four bounded reads; recheck center last to reject a transition mid-sample.
    for p in [left,right,center] {
        let other = field_at(p)?;
        stage.set("sample_edit_match");
        same_field(b,ctx,&chosen,&other,end)?;
        stage.set("sample_flags_match");
        if chosen.flags != other.flags { return Err(Reason::TargetChanged); }
    }
    stage.set("window_recheck");
    let last = step(b,end,|| b.observe(app).map_err(capture_reason))?;
    same_window(&first,&last)?;
    checked_point(b,&last.state,center,end,stage)?;
    Ok((first,chosen))
}

fn result(a: Flags, b: Flags) -> serde_json::Value {
    serde_json::json!({
        "status": if !a.focused && b.focused { "FOCUS_TRANSITION_OBSERVED" } else { "FOCUS_TRANSITION_NOT_OBSERVED" },
        "same_window": true, "same_edit": true, "same_bounds": true, "same_runtime_id": true,
        "before": {"focused":a.focused, "focusable":a.focusable, "value_pattern":a.value, "text_pattern":a.text},
        "after": {"focused":b.focused, "focusable":b.focusable, "value_pattern":b.value, "text_pattern":b.text}
    })
}

fn failure(reason: Reason, phase: &'static str, stage: &'static str) -> serde_json::Value {
    serde_json::json!({"status":"INDETERMINATE","reason":reason.code(),"phase":phase,"stage":stage})
}

fn parse(args: &[OsString]) -> Option<(&str,Point)> {
    let [flag,app,x,y] = args else { return None; };
    if flag != FLAG { return None; }
    let app = app.to_str()?;
    if !crate::screen_capture::valid_package_family(app) { return None; }
    let coordinate = |s: &OsString| -> Option<i32> {
        let s = s.to_str()?;
        if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) { return None; }
        s.parse::<i32>().ok().filter(|x| *x < 4096)
    };
    Some((app,[coordinate(x)?,coordinate(y)?]))
}

/// Local console only. Takes no screenshots and performs no UI actions.
pub fn run(args: &[OsString]) -> ExitCode {
    let Some((app, point)) = parse(args) else {
        eprintln!("Usage: {FLAG} <package-family-name> <physical-window-x> <physical-window-y>");
        return ExitCode::from(2);
    };
    // Do not enable this route over MCP or a captured/redirected command.
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        eprintln!("LOCAL_CONSOLE_REQUIRED");
        return ExitCode::from(2);
    }
    let phase = Cell::new("before");
    let stage = Cell::new("uia_prepare");
    let read = || {
        let b = uia::NativeAction;
        eprintln!("Within 8 seconds, put the one selected app in front, keep the empty field unfocused and leave the window still.");
        b.sleep(OWNER_TIME);
        let end = b.now()+SAMPLE_TIME;
        let ctx = step(&b,end,|| b.prepare(end))?;
        let (first,a) = sample(&b,&ctx,app,point,None,end,&stage)?;
        eprintln!("Within 8 seconds, focus the same empty field manually. Do not type, submit, or move the window.");
        b.sleep(OWNER_TIME);
        let end = b.now()+SAMPLE_TIME;
        phase.set("after");
        let (_,other) = sample(&b,&ctx,app,point,Some(&first),end,&stage)?;
        stage.set("between_samples_edit_match");
        same_field(&b,&ctx,&a,&other,end)?;
        Ok::<_,Reason>(result(a.flags,other.flags))
    };
    match read() {
        Ok(summary) => { println!("{summary}"); ExitCode::SUCCESS }
        Err(reason) => {
            println!("{}",failure(reason,phase.get(),stage.get()));
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_local_arguments_and_redacted_report() {
        fn args(x: &[&str]) -> Vec<OsString> { x.iter().map(OsString::from).collect() }
        let valid = [FLAG,"Probe.App_0123456789abc","10","20"];
        assert_eq!(parse(&args(&valid)),Some((valid[1],[10,20])));
        for invalid in [[FLAG,valid[1],"4096","20"], [FLAG,valid[1],"-1","20"],
            [FLAG,"invalid","10","20"], [FLAG,valid[1],"10","2 "]] {
            assert_eq!(parse(&args(&invalid)),None);
        }
        assert_eq!(parse(&args(&valid[..3])),None);
        let a = Flags{focused:false,focusable:true,value:false,text:true};
        let b = Flags{focused:true,..a};
        assert_eq!(result(a,b),serde_json::json!({
            "status":"FOCUS_TRANSITION_OBSERVED","same_window":true,"same_edit":true,
            "same_bounds":true,"same_runtime_id":true,
            "before":{"focused":false,"focusable":true,"value_pattern":false,"text_pattern":true},
            "after":{"focused":true,"focusable":true,"value_pattern":false,"text_pattern":true}
        }));
        assert_eq!(result(a,a)["status"],"FOCUS_TRANSITION_NOT_OBSERVED");
        assert_eq!(failure(Reason::NotSupported,"before","edit_scope_unproven"),serde_json::json!({
            "status":"INDETERMINATE", "reason":"NOT_SUPPORTED", "phase":"before", "stage":"edit_scope_unproven"
        }));
    }
}

