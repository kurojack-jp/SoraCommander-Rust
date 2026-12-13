use super::*;

const APP: &str = "Synthetic.App_0123456789abc";
const CHILD: ExpectedBroker = ExpectedBroker { pid: 99, created: 771 };

#[test]
fn unified_requires_both_ready_and_the_exact_effective_app_before_the_pipe() {
    let parse = |lines: Vec<String>| {
        let data = lines.join("\r\n") + "\r\n";
        let (tx, rx) = mpsc::sync_channel(1);
        let clean = transcript(data.as_bytes(), APP, tx);
        (matches!(rx.try_recv(), Ok(Ok(()))), clean)
    };
    let ready = String::from_utf8(READY.to_vec()).unwrap();
    let stopped = String::from_utf8(STOPPED.to_vec()).unwrap();
    let app = format!("[INFO] Window action pilot: on ({APP})");
    let details = "[INFO] Window language: ja (Windows setting)".to_owned();
    assert_eq!(parse(vec![ready.clone(), details, app.clone(), stopped.clone()]), (true, true));
    assert_eq!(parse(vec![ready.clone(), app.clone()]), (true, false));
    assert_eq!(parse(vec![app.clone(), ready.clone()]), (false, false));
    for invalid in [
        "not a report".to_owned(), ready.clone(), "[INFO] Window action pilot: off (app setting unavailable)".to_owned(),
        format!("[INFO] Window action pilot: on (Other.{APP})"),
        format!("[INFO] Window action pilot: on ({APP}) extra"), "X".repeat(MAX_REPORT),
    ] {
        assert_eq!(parse(vec![ready.clone(), invalid, app.clone(), stopped.clone()]), (false, false));
    }
    assert_eq!(parse(vec![ready]), (false, false));
    let (tx, rx) = mpsc::sync_channel(1);
    assert!(!transcript(std::iter::repeat(b'x').take(MAX_REPORT * 2).collect::<Vec<_>>().as_slice(), APP, tx));
    assert!(rx.try_recv().is_err());
}

#[test]
fn unified_environment_and_argv_are_fixed_and_only_broker_gets_the_window_pilot() {
    let checkout = r"D:\synthetic";
    let env = child_environment("test-profile", |name| {
        assert!(CHILD_ENV.contains(&name));
        assert_ne!(name, "USERPROFILE");
        Some(OsString::from("synthetic"))
    });
    assert_eq!(env.len(), CHILD_ENV.len());
    assert_eq!(env["USERPROFILE"], "test-profile");
    assert!(!env.contains_key("SORA_NEXT_WINDOW_ACTION_PILOT"));
    let command = broker_command(checkout, &env);
    assert_eq!(command.get_program(), r"D:\synthetic\target\debug\sora-commander-broker.exe");
    assert_eq!(command.get_current_dir(), Some(Path::new(checkout)));
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["--owner-settings", checkout]);
    let vars = command.get_envs().map(|(k, v)| (k.to_str().unwrap(), v.unwrap())).collect::<BTreeMap<_, _>>();
    assert_eq!(vars.len(), CHILD_ENV.len() + 1);
    assert_eq!(vars["SORA_NEXT_WINDOW_ACTION_PILOT"], "1");
    assert!(vars.keys().all(|key| CHILD_ENV.contains(key) || *key == "SORA_NEXT_WINDOW_ACTION_PILOT"));
    let mut line = "x".repeat(MAX_COMMAND_CHARS - MAX_IDENTITY_CHARS);
    let max = ExpectedBroker { pid: u32::MAX, created: u64::MAX };
    assert!(bind_child(&mut line, max).is_ok());
    assert_eq!(line.len(), MAX_COMMAND_CHARS);
    assert!(bind_child(&mut line, max).is_err());
    assert!(bind_child(&mut String::new(), ExpectedBroker { pid: 0, ..CHILD }).is_err());
    assert!(bind_child(&mut String::new(), ExpectedBroker { created: 0, ..CHILD }).is_err());
}

#[derive(Default)]
struct Fake {
    events: Vec<&'static str>,
    failure: &'static str,
    stop_after: Option<usize>,
    client_exit: bool,
    stop_unconfirmed: bool,
}

impl Fake {
    fn step(&mut self, event: &'static str) -> Result<(), Hold> {
        self.events.push(event);
        if self.failure == event { Err(NOT_READY) } else { Ok(()) }
    }
}

impl Session for Fake {
    fn cancelled(&self) -> bool { self.stop_after == Some(self.events.len()) }
    fn spawn_broker(&mut self) -> Result<ExpectedBroker, Hold> {
        self.step("broker")?;
        Ok(CHILD)
    }
    fn await_app(&mut self, _: Instant) -> Result<(), Hold> { self.step("app").map_err(|_| APP_REFUSED) }
    fn verify(&mut self, child: ExpectedBroker, _: Instant) -> Result<(), Hold> {
        assert_eq!(child, CHILD);
        self.step("pipe")
    }
    fn spawn_client(&mut self, child: ExpectedBroker) -> Result<(), Hold> {
        assert_eq!(child, CHILD);
        self.step("client")
    }
    fn monitor(&mut self) -> Result<End, Hold> {
        self.step("observe")?;
        Ok(if self.client_exit { End::ClientExit } else { End::Interrupted })
    }
    fn close_broker_input(&mut self) { self.events.push("eof"); }
    fn stop_client(&mut self, ctrl: bool) -> Result<(), Hold> {
        self.step(if ctrl { "grace" } else { "contain" })
    }
    fn stopped(&mut self, _: Instant) -> Result<(), Hold> {
        self.step("stopped")?;
        if self.stop_unconfirmed { Err(CLEANUP) } else { Ok(()) }
    }
}

#[test]
fn unified_start_is_ordered_one_shot_and_cleanup_includes_all_early_failures() {
    let steps = ["broker", "app", "pipe", "client", "observe"];
    for (i, fault) in steps.iter().enumerate() {
        let mut fake = Fake { failure: fault, ..Fake::default() };
        assert!(supervise(&mut fake, &mut |_| {}).is_err());
        assert_eq!(fake.events[..=i], steps[..=i]);
        assert_eq!(fake.events[i + 1..], ["eof", "contain", "stopped"]);
    }
    for i in 0..=3 {
        let mut fake = Fake { stop_after: Some(i), ..Fake::default() };
        assert!(matches!(supervise(&mut fake, &mut |_| {}), Err(Hold(18, _))));
        assert!(!fake.events.contains(&"client"));
        if i == 0 { assert!(fake.events.is_empty()); }
        else { assert_eq!(fake.events[i..], ["eof", "contain", "stopped"]); }
    }
}

#[test]
fn unified_ctrl_c_during_broker_initialization_uses_eof_without_opening_the_tunnel() {
    let mut fake = Fake { stop_after: Some(1), ..Fake::default() };
    let mut log = Vec::new();
    let result = supervise(&mut fake, &mut |message| log.push(message.to_owned()));
    assert!(matches!(result, Err(Hold(18, _))));
    assert_eq!(fake.events, ["broker", "eof", "contain", "stopped"]);
    assert!(log.is_empty());
}

#[test]
fn unified_app_refusal_and_unconfirmed_shutdown_are_not_conflated() {
    for confirmed in [false, true] {
        let mut report = READY.to_vec();
        report.extend_from_slice(b"\n[INFO] Window action pilot: on (Other.App_0123456789abc)\n");
        if confirmed { report.extend_from_slice(STOPPED); report.push(b'\n'); }
        let (tx, rx) = mpsc::sync_channel(1);
        assert_eq!(transcript(report.as_slice(), APP, tx), confirmed);
        assert!(matches!(rx.try_recv(), Ok(Err(Hold(20, line))) if line == APP_REFUSED.1));
        let mut fake = Fake { failure: "app", stop_unconfirmed: !confirmed, ..Fake::default() };
        let mut log = Vec::new();
        let result = supervise(&mut fake, &mut |line| log.push(line.to_owned()));
        let Err(reason) = result else { panic!("reported success without the confirmed app") };
        log.push(reason.1.to_owned()); // final HOLD from the outer launch handler
        assert_eq!(fake.events, ["broker", "app", "eof", "contain", "stopped"]);
        if confirmed { assert_eq!(log, [APP_REFUSED.1]); }
        else { assert_eq!(log, [APP_REFUSED.1, CLEANUP.1]); }
    }
}

#[test]
fn unified_one_ctrl_c_and_client_exit_both_require_verified_shutdown() {
    for (client_exit, tail) in [(false, "grace"), (true, "contain")] {
        for failure in ["", tail, "stopped"] {
            let mut fake = Fake { client_exit, failure, ..Fake::default() };
            let outcome = supervise(&mut fake, &mut |_| {});
            assert_eq!(fake.events, ["broker", "app", "pipe", "client", "observe", "eof", tail, "stopped"]);
            if failure.is_empty() { assert!(matches!(outcome, Ok(0))); }
            else { assert!(matches!(outcome, Err(Hold(22, _)))); }
        }
    }
}
