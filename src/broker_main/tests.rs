use super::*;
use std::io::Cursor;

const SERVE: &[&str] = &["--owner-settings", "synthetic"];
const LIST: &[&str] = &["--list-unknown"];
const REQUEST: &str = "11111111111111111111111111111111";
const RESOLVE: &[&str] = &["--resolve-unknown", REQUEST];

#[test]
fn edit_pilot_root_requires_the_broker_executable_in_a_target_profile() {
    let root = Path::new(r"D:\Synthetic\tests\real_mcp");
    for executable in [r"D:\Synthetic\target\debug\sora-commander-broker.exe",
        r"D:\Synthetic\target\release\sora-commander-broker.exe"]
    {
        assert_eq!(edit_pilot_root(Path::new(executable)).as_deref(), Some(root));
    }
    for executable in [r"target\debug\sora-commander-broker.exe", r"D:\Synthetic\target\sora-commander-broker.exe",
        r"D:\Synthetic\target\debug\deps\sora-commander-broker.exe", r"D:\Synthetic\target\debug\other.exe"]
    {
        assert_eq!(edit_pilot_root(Path::new(executable)), None);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Owner,
    ConsoleHandle,
    Lease,
    Pipe,
    ReadLanguage,
    ReadRoots,
    Storage,
    Journal,
    Ledger,
    Unknown,
    ConsoleCommand,
    Server,
    Shutdown,
    Release,
}

use Step::*;

#[derive(Clone, Copy, Default)]
enum Resolution {
    #[default]
    Complete,
    NotFound,
    Refused,
    EndOfInput,
}

#[derive(Default)]
struct Fake {
    calls: Vec<Step>,
    failure: Option<Step>,
    owner_ineligible: bool,
    pipe_present: bool,
    resolution: Resolution,
    unknown: usize,
    review_language: Option<Language>,
    pilot_enabled: bool,
    window_app: Option<Vec<u8>>,
    window_app_reads: u32,
    passed_window_app: Option<String>,
}

impl Fake {
    fn fails(&mut self, step: Step) -> bool {
        self.calls.push(step);
        self.failure == Some(step)
    }
}

impl Startup for Fake {
    type Lease = std::thread::ThreadId;
    type Ledger = ();
    type Journal = ();
    type Server = ();

    fn owner(&mut self) -> Result<OwnerEvidence, PipeError> {
        if self.fails(Owner) {
            return Err(PipeError::Unavailable);
        }
        Ok(OwnerEvidence {
            sid: "S-1-5-21-99".into(),
            session: 3,
            authentication_id: (10, 0),
            active: true,
            unlocked: !self.owner_ineligible,
        })
    }

    fn is_console(&mut self, _: &Input) -> bool {
        !self.fails(ConsoleHandle)
    }

    fn acquire(&mut self, _: &OwnerEvidence, _: &Environment) -> Result<Self::Lease, LeaseError> {
        if self.fails(Lease) {
            return Err(LeaseError::Held);
        }
        Ok(std::thread::current().id())
    }

    fn pipe_running(&mut self, _: &str) -> io::Result<bool> {
        if self.fails(Pipe) {
            return Err(io::Error::from_raw_os_error(5));
        }
        Ok(self.pipe_present)
    }

    fn language(&mut self, _: &str) -> Result<WindowLanguage, &'static str> {
        if self.fails(ReadLanguage) {
            return Err("language.txt could not be read");
        }
        Ok(WindowLanguage(crate::doctor::Language::Ja, "file"))
    }

    fn window_action_app(&mut self, _: &str) -> Option<Vec<u8>> {
        self.window_app_reads+=1;
        self.window_app.take()
    }

    fn roots(&mut self, _: &str, _: &str) -> Result<Roots, &'static str> {
        if self.fails(ReadRoots) {
            return Err("configuration unavailable or invalid");
        }
        Ok(Roots { commands: CommandRoots::from_paths(&[], &[]).unwrap(), full: 2, read_only: 1 })
    }

    fn storage(&mut self, _: &Path) -> Result<PathBuf, StorageError> {
        if self.fails(Storage) {
            return Err(StorageError::InvalidAcl);
        }
        Ok(PathBuf::from("synthetic"))
    }

    fn ledger(&mut self, _: &Path) -> Result<(), LedgerError> {
        if self.fails(Ledger) { Err(LedgerError::OpenFailed) } else { Ok(()) }
    }

    fn journal(&mut self, _: &Path, archive: bool) -> Result<(), JournalError> {
        match (self.fails(Journal), archive) {
            (false, _) => Ok(()),
            (true, false) => Err(JournalError::InvalidSnapshot),
            (true, true) => Err(JournalError::Archive(crate::output_archive::ArchiveError::Invalid)),
        }
    }

    fn unknown_count(&mut self, _: &()) -> Result<usize, LedgerError> {
        if self.fails(Unknown) { Err(LedgerError::ReadFailed) } else { Ok(self.unknown) }
    }

    fn console(&mut self, _: (), resolve: Option<&str>, _: Input, _: &mut dyn Write) -> Result<bool, ConsoleError> {
        if self.fails(ConsoleCommand) {
            return Err(ConsoleError::Ledger(LedgerError::ReadFailed));
        }
        let Some(id) = resolve else { return Ok(true) };
        assert_eq!(id, REQUEST);
        Ok(matches!(self.resolution, Resolution::Complete))
    }

    fn server(
        &mut self, _: OwnerEvidence, _: &str, language: Language, _: Roots, _: (), _: (), _: &Environment,
        _: Option<std::sync::Arc<crate::broker_runner::InteractivePython>>, window_app: Option<String>,
    ) -> Result<((), bool), ServerError> {
        self.review_language = Some(language);
        self.passed_window_app=window_app;
        if self.fails(Server) { Err(ServerError::CreatePipe(231)) } else { Ok(((), self.pilot_enabled)) }
    }

    fn shutdown(&mut self, _: ()) -> Result<(), ServerError> {
        if self.fails(Shutdown) { Err(ServerError::ServiceShutdownUnconfirmed) } else { Ok(()) }
    }

    fn release(&mut self, thread: Self::Lease) -> Result<(), LeaseError> {
        assert_eq!(thread, std::thread::current().id());
        if self.fails(Release) { Err(LeaseError::WrongThread) } else { Ok(()) }
    }
}

fn run_fake(fake: &mut Fake, args: &[&str], input: &'static [u8], env: &Environment) -> (u8, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with(fake, args.iter().copied(), Input::Synthetic(Box::new(Cursor::new(input))), &mut out, &mut err, env);
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

fn fixture_env() -> Environment {
    Environment {
        local_app_data: Some("synthetic-storage".into()), user_profile: Some("synthetic-profile".into()),
        ..Environment::default()
    }
}

#[test]
fn refuses_malformed_arguments_before_owner_verification() {
    let mut fake = Fake::default();
    let env = fixture_env();
    for args in [
        &[][..],
        &["--unexpected"],
        &["--help"],
        &["--owner-settings"],
        &["--owner-settings", ""],
        &["--owner-settings", "--list-unknown"],
        &["--owner-settings", "one", "--owner-settings", "two"],
        &["--owner-settings", "synthetic", "--list-unknown"],
        &["--list-unknown", "--owner-settings", "synthetic"],
        &["--list-unknown", "--list-unknown"],
        &["--list-unknown", "--resolve-unknown", REQUEST],
        &["--resolve-unknown", REQUEST, "--list-unknown"],
        &["--resolve-unknown", REQUEST, "--owner-settings", "synthetic"],
        &["--resolve-unknown", REQUEST, "--resolve-unknown", REQUEST],
        &["--resolve-unknown"],
        &["--resolve-unknown", "123"],
        &["--resolve-unknown", "Abbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"],
        &["--resolve-unknown", "gbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"],
        &["--resolve-unknown", "111111111111111111111111111111111"],
        &["--list-unknown", "--pipe-name"],
        &["--list-unknown", "--pipe-name", r"\\server\pipe\SoraCommanderNext-Broker-test"],
        &["--list-unknown", "--pipe-name", r"\\.\pipe\OtherProduct"],
        &["--list-unknown", "--pipe-name", ""],
        &["--owner-settings=synthetic"],
        &["--owner-settings", "synthetic", "positional"],
    ] {
        let (code, out, err) = run_fake(&mut fake, args, b"", &env);
        assert_eq!(code, 2, "{args:?}");
        assert!(out.is_empty() && err.starts_with("[HOLD]"), "{args:?}");
        assert!(fake.calls.is_empty(), "{args:?}");
    }
    let name = r"\\.\pipe\SoraCommanderNext-Broker-99999-000000000000000000000001";
    let args = ["--list-unknown", "--pipe-name", name, "--pipe-name", name];
    let (code, out, err) = run_fake(&mut fake, &args, b"", &env);
    assert_eq!(code, 2);
    assert!(out.is_empty());
    assert_eq!(err, "[HOLD] Invalid Broker arguments.\n");
    assert!(fake.calls.is_empty());
}

#[test]
fn session_journal_serving_failures_stop_at_the_failed_step_and_release() {
    let steps = [Owner, Lease, ReadLanguage, ReadRoots, Storage, Journal, Ledger, Unknown, Server, Shutdown];
    for (index, (failure, expected)) in steps.into_iter().zip([2, 6, 2, 2, 2, 2, 5, 5, 3, 4]).enumerate() {
        let mut fake = Fake { failure: Some(failure), ..Fake::default() };
        let (code, out, err) = run_fake(&mut fake, SERVE, b"", &fixture_env());
        assert_eq!(code, expected, "{failure:?}");
        assert!(err.starts_with("[HOLD]"), "{failure:?}");
        if failure == Journal {
            assert_eq!(err, "[HOLD] Owner session journal unavailable or invalid. Broker not started.\n");
            assert!(out.is_empty());
        }
        assert_eq!(out.starts_with("[READY]"), failure == Shutdown);
        assert!(!out.contains("[STOPPED]"));
        let mut calls = steps[..=index].to_vec();
        if index > 1 {
            calls.push(Release);
        }
        assert_eq!(fake.calls, calls);
    }

    let mut fake = Fake { owner_ineligible: true, ..Fake::default() };
    assert_eq!(run_fake(&mut fake, SERVE, b"", &fixture_env()).0, 2);
    assert_eq!(fake.calls, [Owner]);
}

#[test]
fn an_invalid_output_archive_holds_startup_only_when_the_owner_opted_in() {
    let env = Environment { result_archive: true, ..fixture_env() };
    let mut fake = Fake { failure: Some(Journal), ..Fake::default() };
    let (code, out, err) = run_fake(&mut fake, SERVE, b"", &env);
    assert_eq!(code, 2);
    assert!(out.is_empty());
    assert_eq!(err, "[HOLD] Owner output archive unavailable or invalid. Broker not started.
");
    assert_eq!(fake.calls, [Owner, Lease, ReadLanguage, ReadRoots, Storage, Journal, Release]);
}

#[test]
fn session_journal_is_skipped_by_both_maintenance_routes() {
    for (args, mut expected) in [(LIST, vec![Owner]), (RESOLVE, vec![Owner, ConsoleHandle])] {
        let mut fake = Fake { failure: Some(Journal), ..Fake::default() };
        assert_eq!(run_fake(&mut fake, args, b"", &fixture_env()).0, 0);
        expected.extend([Lease, Pipe, Storage, Ledger, ConsoleCommand, Release]);
        assert_eq!(fake.calls, expected);
    }
}

#[test]
fn missing_environment_is_refused_without_accessing_storage() {
    let mut fake = Fake::default();
    assert_eq!(run_fake(&mut fake, SERVE, b"", &Environment::default()).0, 2);
    assert_eq!(fake.calls, [Owner, Lease, Release]);

    let env = Environment { local_app_data: None, ..fixture_env() };
    let mut fake = Fake::default();
    let (code, _, err) = run_fake(&mut fake, SERVE, b"", &env);
    assert_eq!(code, 2);
    assert_eq!(err, "[HOLD] Owner storage unavailable. Nothing was started.\n");
    assert_eq!(fake.calls, [Owner, Lease, ReadLanguage, ReadRoots, Release]);
}

#[test]
fn console_path_skips_server_configuration_and_checks_console_then_lease_then_pipe() {
    let env = fixture_env();
    let mut fake = Fake { failure: Some(ConsoleHandle), ..Fake::default() };
    assert_eq!(run_fake(&mut fake, RESOLVE, b"", &env).0, 3);
    assert_eq!(fake.calls, [Owner, ConsoleHandle]);

    let mut fake = Fake { pipe_present: true, ..Fake::default() };
    assert_eq!(run_fake(&mut fake, LIST, b"", &env).0, 3);
    assert_eq!(fake.calls, [Owner, Lease, Pipe, Release]);

    for (failure, code, expected) in [
        (Lease, 6, &[Owner, Lease][..]),
        (Pipe, 3, &[Owner, Lease, Pipe, Release]),
        (Storage, 2, &[Owner, Lease, Pipe, Storage, Release]),
        (Ledger, 5, &[Owner, Lease, Pipe, Storage, Ledger, Release]),
        (ConsoleCommand, 2, &[Owner, Lease, Pipe, Storage, Ledger, ConsoleCommand, Release]),
    ] {
        let mut fake = Fake { failure: Some(failure), ..Fake::default() };
        assert_eq!(run_fake(&mut fake, LIST, b"", &env).0, code, "{failure:?}");
        assert_eq!(fake.calls, expected);
    }
    let mut fake = Fake::default();
    assert_eq!(run_fake(&mut fake, LIST, b"", &env).0, 0);
    assert_eq!(fake.calls, [Owner, Lease, Pipe, Storage, Ledger, ConsoleCommand, Release]);
}

#[test]
fn console_resolution_propagates_refusal_eof_or_completion() {
    for (resolution, code) in [
        (Resolution::Complete, 0), (Resolution::NotFound, 2), (Resolution::Refused, 2), (Resolution::EndOfInput, 2),
    ] {
        let mut fake = Fake { resolution, ..Fake::default() };
        assert_eq!(run_fake(&mut fake, RESOLVE, b"", &fixture_env()).0, code);
        assert_eq!(fake.calls, [Owner, ConsoleHandle, Lease, Pipe, Storage, Ledger, ConsoleCommand, Release]);
    }
}

#[test]
fn confirmed_resolution_stays_successful_if_confirmation_cannot_be_written() {
    struct BrokenConfirmation { fail_write: bool }
    impl Write for BrokenConfirmation {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_write { Err(io::ErrorKind::BrokenPipe.into()) } else { Ok(bytes.len()) }
        }
        fn flush(&mut self) -> io::Result<()> { Err(io::ErrorKind::BrokenPipe.into()) }
    }

    for fail_write in [true, false] {
        let mut fake = Fake::default();
        let mut err = Vec::new();
        let mut stdout = BrokenConfirmation { fail_write };
        let code = run_with(&mut fake, RESOLVE.iter().copied(), Input::Synthetic(Box::new(io::empty())),
            &mut stdout, &mut err, &fixture_env());
        assert_eq!(code, 0);
        assert_eq!(err, b"[WARN] The launch was cleared. The confirmation could not be written.\n");
        assert!(fake.calls.ends_with(&[ConsoleCommand, Release]));
    }
}

#[test]
fn session_journal_serving_ready_is_first_and_review_and_info_share_one_selected_language() {
    let mut fake = Fake { unknown: 3, ..Fake::default() };
    let (code, out, err) = run_fake(&mut fake, SERVE, b"stdin data before EOF\n", &fixture_env());
    assert_eq!(code, 0);
    assert_eq!(out.lines().collect::<Vec<_>>(), [
        "[READY] Owner Broker is running. DEV only. Press Ctrl+C here to stop it.",
        "[INFO] Allowed folders: 2 full, 1 read-only for file tools",
        "[INFO] Window language: ja (language.txt)",
        "[INFO] DEV write tools: off",
        "[INFO] Source review pilot: off",
        "[INFO] Interactive pilot: off",
        "[STOPPED] Owner Broker stopped.",
    ]);
    assert_eq!(err.lines().count(), 1);
    assert!(err.starts_with("[WARN] 3 earlier launch(es)"));
    assert_eq!(fake.review_language, Some(crate::doctor::Language::Ja));
    assert_eq!(fake.calls, [Owner, Lease, ReadLanguage, ReadRoots, Storage, Journal, Ledger, Unknown, Server, Shutdown, Release]);
}

#[test]
fn requested_text_edit_pilot_banner_reflects_startup_result_and_create_setting() {
    let mut env = fixture_env();
    env.edit_pilot_executable = Some(r"D:\Synthetic\target\debug\sora-commander-broker.exe".into());
    for (pilot_enabled, create_pilot, expected) in [
        (true, true, "[INFO] Text edit pilot: on (create on)"),
        (true, false, "[INFO] Text edit pilot: on (create off)"),
        (false, true, "[INFO] Text edit pilot: off (pilot folder unavailable)"),
    ] {
        env.create_pilot = create_pilot;
        let mut fake = Fake { pilot_enabled, ..Fake::default() };
        let (code, out, err) = run_fake(&mut fake, SERVE, b"", &env);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        assert_eq!(out.lines().collect::<Vec<_>>(), [
            "[READY] Owner Broker is running. DEV only. Press Ctrl+C here to stop it.",
            "[INFO] Allowed folders: 2 full, 1 read-only for file tools",
            "[INFO] Window language: ja (language.txt)",
            "[INFO] DEV write tools: off",
            expected,
            "[INFO] Source review pilot: off",
            "[INFO] Interactive pilot: off",
            "[STOPPED] Owner Broker stopped.",
        ]);
    }
}

#[test]
fn window_action_opt_in_is_exact_and_setting_is_read_only_when_enabled() {
    let mut baseline=Fake::default();
    let (code,base,err)=run_fake(&mut baseline,SERVE,b"",&fixture_env());
    assert_eq!(code,0); assert!(err.is_empty());
    for value in [None,Some(""),Some("true"),Some("1 "),Some("01"),Some("1")] {
        let opt=Environment::window_action_opt_in(value.map(OsStr::new));
        assert_eq!(opt,value==Some("1"));
        for raw in [None,Some("app: Invalid\n"),Some("app: Synthetic.App_0123456789abc\n")] {
            let mut fake=Fake{window_app:raw.map(|s|s.as_bytes().to_vec()),..Fake::default()};
            let env=Environment{window_action_pilot:opt,..fixture_env()};
            let (code,out,err)=run_fake(&mut fake,SERVE,b"",&env);
            assert_eq!(code,0);assert!(err.is_empty());
            assert_eq!(fake.window_app_reads,u32::from(opt));
            if opt {
                let expected=if raw==Some("app: Synthetic.App_0123456789abc\n") {
                    assert_eq!(fake.passed_window_app.as_deref(),Some("Synthetic.App_0123456789abc"));
                    "[INFO] Window action pilot: on (Synthetic.App_0123456789abc)"
                } else {
                    assert!(fake.passed_window_app.is_none());
                    "[INFO] Window action pilot: off (app setting unavailable)"
                };
                assert_eq!(out,base.replace("[INFO] Interactive pilot: off\n",&format!("[INFO] Interactive pilot: off\n{expected}\n")));
            } else {
                assert_eq!(out,base);
                assert!(fake.passed_window_app.is_none());
            }
        }
    }
}

#[test]
fn source_review_environment_requires_exact_opt_in_and_reports_both_states() {
    assert!(!Environment::default().source_review_pilot);
    for (value, enabled, banner) in [
        (None, false, "[INFO] Source review pilot: off"),
        (Some(""), false, "[INFO] Source review pilot: off"),
        (Some("true"), false, "[INFO] Source review pilot: off"),
        (Some("01"), false, "[INFO] Source review pilot: off"),
        (Some("1 "), false, "[INFO] Source review pilot: off"),
        (Some("1"), true, "[INFO] Source review pilot: on"),
    ] {
        let source_review_pilot = Environment::source_review_opt_in(value.map(OsStr::new));
        assert_eq!(source_review_pilot, enabled);
        let env = Environment { source_review_pilot, ..fixture_env() };
        let (code, out, err) = run_fake(&mut Fake::default(), SERVE, b"", &env);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        let lines = out.lines().filter(|line| line.starts_with("[INFO] Source review pilot:")).collect::<Vec<_>>();
        assert_eq!(lines, [banner]);
    }
}

#[test]
fn interactive_startup_requires_exact_opt_in_and_a_valid_pin_and_reports_only_state() {
    let folder = crate::broker_runner::tests::fixture();
    let image = folder.join("python.exe");
    std::fs::File::create(&image).expect("create inert synthetic executable marker");
    for (value, path, expected) in [
        (None, Some(image.clone()), "off"),
        (Some("true"), Some(image.clone()), "off"),
        (Some("1 "), Some(image.clone()), "off"),
        (Some("1"), None, "off"),
        (Some("1"), Some(folder.join("missing").join("python.exe")), "off"),
        (Some("1"), Some(folder.join("other.exe")), "off"),
        (Some("1"), Some(image), "on"),
    ] {
        let environment = Environment {
            interactive_pilot: Environment::interactive_opt_in(value.map(OsStr::new)),
            interactive_python: path,
            ..fixture_env()
        };
        let (code, out, err) = run_fake(&mut Fake::default(), SERVE, b"", &environment);
        assert_eq!(code, 0);
        assert!(err.is_empty());
        let pilot = out.lines().filter(|line| line.starts_with("[INFO] Interactive pilot:")).collect::<Vec<_>>();
        assert_eq!(pilot, [format!("[INFO] Interactive pilot: {expected}")]);
        assert!(!out.contains("python.exe"));
    }
}

#[test]
fn output_failure_and_unconfirmed_release_never_skip_cleanup_or_report_stopped() {
    struct FailOutput;
    impl Write for FailOutput {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> { Err(io::ErrorKind::BrokenPipe.into()) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    let mut fake = Fake::default();
    let mut err = Vec::new();
    assert_eq!(run_with(&mut fake, SERVE.iter().copied(), Input::Synthetic(Box::new(io::empty())),
        &mut FailOutput, &mut err, &fixture_env()), 4);
    assert!(String::from_utf8(err).unwrap().starts_with("[HOLD]"));
    assert!(fake.calls.ends_with(&[Server, Shutdown, Release]));

    let mut fake = Fake { failure: Some(Release), ..Fake::default() };
    let (code, out, err) = run_fake(&mut fake, SERVE, b"", &fixture_env());
    assert_eq!(code, 4);
    assert!(!out.contains("[STOPPED]"));
    assert!(err.starts_with("[HOLD] Owner journal lease release was not confirmed"));
    assert!(fake.calls.ends_with(&[Server, Shutdown, Release]));
}
