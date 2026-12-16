//! Owner-started Windows Broker and local launch-ledger maintenance.

mod native;
#[cfg(test)]
mod native_lifecycle;
#[cfg(test)]
mod tests;

use std::{
    ffi::{OsStr, OsString},
    io::{self, Read, Stdin, Write},
    path::{Path, PathBuf},
};

use crate::{
    broker_link::{OwnerEvidence, PipeError},
    broker_runner::ConsoleError,
    broker_server::{ServerError, valid_pipe_name},
    doctor::Language,
    launch_ledger::LedgerError,
    owner_storage::{LeaseError, StorageError},
    read_files::CommandRoots,
    session_journal::JournalError,
};

use native::{Native, StopControl};

#[derive(Default)]
pub struct Environment {
    pub local_app_data: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    /// The Owner's opt-in to saving command output (`SORA_NEXT_RESULT_ARCHIVE_PILOT=1`).
    pub result_archive: bool,
    /// The running executable path, captured only on the Owner's edit opt-in.
    pub edit_pilot_executable: Option<PathBuf>,
    pub create_pilot: bool,
    /// The Owner's separate opt-in to asynchronous source reviews.
    pub source_review_pilot: bool,
    pub interactive_pilot: bool,
    pub window_action_pilot: bool,
    pub unified_screen_apps: bool,
    unified_receipts: bool,
    pub(crate) log_level: crate::commander_log_level::Level,
    pub interactive_python: Option<PathBuf>,
    #[cfg(test)]
    synthetic_lease: Option<String>,
    #[cfg(test)]
    fake_dialog: bool,
}

impl Environment {
    pub const LOG_LEVEL_ENV: &'static str = crate::commander_log_level::ENV;
    pub const UNIFIED_RECEIPTS_ENV: &'static str = "SORA_NEXT_UNIFIED_RECEIPTS";

    pub fn configure_unified_receipts(&mut self, value: Option<&OsStr>, sealed: bool) {
        self.unified_receipts = sealed && value.is_some_and(|value| value == "1");
    }

    pub fn configure_log_level(&mut self, value: Option<&OsStr>) {
        self.log_level = crate::commander_log_level::Level::parse(value);
    }

    pub fn source_review_opt_in(value: Option<&OsStr>) -> bool {
        value.is_some_and(|value| value == "1")
    }

    pub fn window_action_opt_in(value: Option<&OsStr>) -> bool {
        value.is_some_and(|value| value == "1")
    }

    pub fn interactive_opt_in(value: Option<&OsStr>) -> bool {
        value.is_some_and(|value| value == "1")
    }
}

pub fn edit_pilot_root(executable: &Path) -> Option<PathBuf> {
    if !executable.is_absolute() || executable.file_name()? != "sora-commander-broker.exe" {
        return None;
    }
    let profile = executable.parent()?;
    profile.file_name()?;
    let target = profile.parent()?;
    if target.file_name()? != "target" {
        return None;
    }
    Some(target.parent()?.join("tests").join("real_mcp"))
}

pub enum Input {
    Stdin(Stdin),
    #[cfg(test)]
    Synthetic(Box<dyn Read + Send>),
}

impl From<Stdin> for Input {
    fn from(stdin: Stdin) -> Self {
        Self::Stdin(stdin)
    }
}

impl Read for Input {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Stdin(stdin) => stdin.read(bytes),
            #[cfg(test)]
            Self::Synthetic(reader) => reader.read(bytes),
        }
    }
}

/// Run once on the Broker process's main thread. Arguments exclude argv[0].
pub fn run(
    args: impl IntoIterator<Item = impl Into<OsString>>,
    stdin: impl Into<Input>,
    mut stdout: impl Write,
    mut stderr: impl Write,
    environment: Environment,
) -> u8 {
    run_with(&mut Native::new(environment.unified_receipts), args, stdin.into(), &mut stdout, &mut stderr, &environment)
}

enum Mode {
    Serve(String),
    ListUnknown,
    ResolveUnknown(String),
}

struct Arguments {
    mode: Mode,
    pipe_name: Option<String>,
}

impl Arguments {
    fn parse(args: impl IntoIterator<Item = impl Into<OsString>>) -> Result<Self, Hold> {
        let invalid = || Hold::new(2, "Invalid Broker arguments.");
        let mut args = args.into_iter();
        let mut mode = None;
        let mut pipe_name = None;
        while let Some(arg) = args.next() {
            let arg = arg.into().into_string().map_err(|_| invalid())?;
            let mut value = || {
                let s = args.next().ok_or_else(invalid)?.into().into_string().map_err(|_| invalid())?;
                if s.is_empty() || s.starts_with("--") || s.contains('\0') {
                    return Err(invalid());
                }
                Ok(s)
            };
            match arg.as_str() {
                "--owner-settings" if mode.is_none() => mode = Some(Mode::Serve(value()?)),
                "--list-unknown" if mode.is_none() => mode = Some(Mode::ListUnknown),
                "--resolve-unknown" if mode.is_none() => {
                    let id = value()?;
                    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                        return Err(invalid());
                    }
                    mode = Some(Mode::ResolveUnknown(id));
                }
                "--pipe-name" if pipe_name.is_none() => pipe_name = Some(value()?),
                _ => return Err(invalid()),
            }
        }
        let mode = mode.ok_or_else(invalid)?;
        if pipe_name.as_deref().is_some_and(|name| !valid_pipe_name(name)) {
            return Err(Hold::new(2, "--pipe-name must be a Sora Commander pipe name. Broker not started."));
        }
        Ok(Self { mode, pipe_name })
    }
}

enum Hold {
    Other { code: u8, text: String },
    SessionJournal,
    OutputArchive,
}

impl Hold {
    fn new(code: u8, text: impl Into<String>) -> Self {
        Self::Other { code, text: text.into() }
    }

    fn code(&self) -> u8 {
        match self {
            Self::Other { code, .. } => *code,
            Self::SessionJournal | Self::OutputArchive => 2,
        }
    }

    fn write(&self, out: &mut dyn Write) {
        let text = match self {
            Self::Other { text, .. } => text,
            Self::SessionJournal => "Owner session journal unavailable or invalid. Broker not started.",
            Self::OutputArchive => "Owner output archive unavailable or invalid. Broker not started.",
        };
        let _ = writeln!(out, "[HOLD] {text}").and_then(|()| out.flush());
    }
}

#[derive(Clone, Copy)]
struct WindowLanguage(Language, &'static str);

struct Roots {
    commands: CommandRoots,
    full: usize,
    read_only: usize,
}

trait Startup {
    type Lease;
    type Ledger;
    type Journal;
    type Server;

    fn owner(&mut self) -> Result<OwnerEvidence, PipeError>;
    fn is_console(&mut self, input: &Input) -> bool;
    fn acquire(&mut self, owner: &OwnerEvidence, environment: &Environment) -> Result<Self::Lease, LeaseError>;
    fn pipe_running(&mut self, name: &str) -> io::Result<bool>;
    fn language(&mut self, profile: &str) -> Result<WindowLanguage, &'static str>;
    fn roots(&mut self, checkout: &str, profile: &str) -> Result<Roots, &'static str>;
    fn window_action_app(&mut self, profile: &str) -> Option<Vec<u8>>;
    fn unified_screen_apps(&mut self, _: &str) -> Option<String> { None }
    fn storage(&mut self, parent: &Path) -> Result<PathBuf, StorageError>;
    fn journal(&mut self, storage: &Path, archive: bool) -> Result<Self::Journal, JournalError>;
    fn ledger(&mut self, storage: &Path) -> Result<Self::Ledger, LedgerError>;
    fn unknown_count(&mut self, ledger: &Self::Ledger) -> Result<usize, LedgerError>;
    fn console(
        &mut self, ledger: Self::Ledger, resolve_id: Option<&str>, input: Input, out: &mut dyn Write,
    ) -> Result<bool, ConsoleError>;
    fn server(
        &mut self, owner: OwnerEvidence, name: &str, language: Language, roots: Roots,
        ledger: Self::Ledger, journal: Self::Journal, environment: &Environment,
        interactive: Option<std::sync::Arc<crate::broker_runner::InteractivePython>>, window_app: Option<String>,
    ) -> Result<(Self::Server, bool), ServerError>;
    fn shutdown(&mut self, server: Self::Server) -> Result<(), ServerError>;
    fn release(&mut self, lease: Self::Lease) -> Result<(), LeaseError>;
}

enum Done {
    Console,
    Stopped,
}

fn run_with(
    startup: &mut impl Startup,
    args: impl IntoIterator<Item = impl Into<OsString>>,
    input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
    env: &Environment,
) -> u8 {
    let mut stop = None;
    let result = run_startup(startup, args, input, out, err, env, &mut stop);
    match result {
        Ok(Done::Console) => 0,
        Ok(Done::Stopped) => match writeln!(out, "[STOPPED] Owner Broker stopped.").and_then(|()| out.flush()) {
            Ok(()) => 0,
            Err(_) => {
                Hold::new(4, "The Broker stop message could not be written.").write(err);
                4
            }
        },
        Err(hold) => {
            hold.write(err);
            hold.code()
        }
    }
}

fn run_startup(
    startup: &mut impl Startup,
    args: impl IntoIterator<Item = impl Into<OsString>>,
    input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
    env: &Environment,
    stop: &mut Option<StopControl>,
) -> Result<Done, Hold> {
    let Arguments { mode, pipe_name } = Arguments::parse(args)?;
    let owner = startup.owner().ok().filter(OwnerEvidence::eligible)
        .ok_or_else(|| Hold::new(2, "Owner logon verification failed. Broker not started."))?;
    if matches!(mode, Mode::ResolveUnknown(_)) && !startup.is_console(&input) {
        return Err(Hold::new(3, "Type the answer at a console. Piped input cannot clear a launch."));
    }
    let lease = startup.acquire(&owner, env).map_err(|error| match error {
        LeaseError::Held => Hold::new(6, "another Owner Broker, stdio pilot or exec bridge holds the Owner journal; Broker not started."),
        LeaseError::Identity => Hold::new(2, "Owner logon verification failed. Broker not started."),
        _ => Hold::new(6, format!("The Owner journal lease could not be acquired ({error:?}). Broker not started.")),
    })?;
    let name = pipe_name.unwrap_or_else(|| owner.pipe_name());
    let result = match mode {
        Mode::Serve(checkout) => serve(startup, owner, &name, &checkout, input, out, err, env, stop),
        Mode::ListUnknown => console_mode(startup, &name, None, input, out, err, env),
        Mode::ResolveUnknown(id) => console_mode(startup, &name, Some(&id), input, out, err, env),
    };
    if let Err(error) = startup.release(lease) {
        if let Err(hold) = result {
            hold.write(err);
        }
        return Err(Hold::new(4, format!("Owner journal lease release was not confirmed ({error:?}).")));
    }
    result
}

fn open_storage(startup: &mut impl Startup, env: &Environment) -> Result<PathBuf, Hold> {
    let unavailable = || Hold::new(2, "Owner storage unavailable. Nothing was started.");
    let parent = env.local_app_data.as_deref().ok_or_else(unavailable)?;
    startup.storage(parent).map_err(|_| unavailable())
}

fn open_ledger<S: Startup>(startup: &mut S, storage: &Path) -> Result<S::Ledger, Hold> {
    startup.ledger(storage)
        .map_err(|error| Hold::new(5, format!("The launch ledger could not be opened ({error:?}). Nothing was started.")))
}

fn console_mode(
    startup: &mut impl Startup,
    name: &str,
    resolve_id: Option<&str>,
    input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
    env: &Environment,
) -> Result<Done, Hold> {
    if startup.pipe_running(name).map_err(|error| {
        Hold::new(3, format!("Could not check for a running Broker (Win32 {:?}).", error.raw_os_error()))
    })? {
        return Err(Hold::new(3, "Stop the Broker first. Its running jobs would look unresolved."));
    }
    let storage = open_storage(startup, env)?;
    let ledger = open_ledger(startup, &storage)?;
    match startup.console(ledger, resolve_id, input, out) {
        Ok(true) if resolve_id.is_some() => {
            if writeln!(out, "[OK] Cleared.").and_then(|()| out.flush()).is_err() {
                let _ = writeln!(err, "[WARN] The launch was cleared. The confirmation could not be written.")
                    .and_then(|()| err.flush());
            }
            Ok(Done::Console)
        }
        Ok(true) => out.flush().map(|()| Done::Console)
            .map_err(|_| Hold::new(2, "The launch ledger listing could not be written.")),
        Ok(false) => Err(Hold::new(2, "No unresolved launch was cleared.")),
        Err(error) => Err(Hold::new(2, format!("Launch ledger maintenance failed ({error:?})."))),
    }
}

fn serve(
    startup: &mut impl Startup,
    owner: OwnerEvidence,
    name: &str,
    checkout: &str,
    input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
    env: &Environment,
    stop: &mut Option<StopControl>,
) -> Result<Done, Hold> {
    let profile = env.user_profile.as_deref().and_then(Path::to_str)
        .ok_or_else(|| Hold::new(2, "Owner configuration unavailable."))?;
    let WindowLanguage(language, source) = startup.language(profile).map_err(|text| Hold::new(2, text))?;
    let roots = startup.roots(checkout, profile)
        .map_err(|text| Hold::new(2, format!("Allowed folders unavailable ({text}).")))?;
    let (full, read_only) = (roots.full, roots.read_only);
    let storage = open_storage(startup, env)?;
    let journal = startup.journal(&storage, env.result_archive).map_err(|error| match error {
        JournalError::Archive(_) => Hold::OutputArchive,
        _ => Hold::SessionJournal,
    })?;
    let ledger = open_ledger(startup, &storage)?;
    let unknown = startup.unknown_count(&ledger)
        .map_err(|error| Hold::new(5, format!("The launch ledger could not be read ({error:?}). Nothing was started.")))?;
    if unknown != 0 {
        writeln!(err, "[WARN] {unknown} earlier launch(es) have an unknown outcome. \
            The same commands stay refused until cleared with --resolve-unknown.")
            .and_then(|()| err.flush())
            .map_err(|_| Hold::new(3, "The launch ledger warning could not be written. Nothing was started."))?;
    }
    let stop = stop.insert(StopControl::new(&input).map_err(|error|
        Hold::new(3, format!("The Broker stop handler could not be installed (Win32 {:?}).", error.raw_os_error())))?);
    let interactive = env.interactive_pilot.then_some(env.interactive_python.as_deref()).flatten()
        .and_then(crate::broker_runner::InteractivePython::pin);
    let interactive_status = if interactive.is_some() { "on" } else { "off" };
    let window_app=if env.window_action_pilot && env.unified_screen_apps {
        startup.unified_screen_apps(profile)
    } else if env.window_action_pilot {
        startup.window_action_app(profile).and_then(|bytes|crate::tunnel_launch::parse_screen_app(&bytes).ok())
    } else {None};
    let (server, pilot_enabled) = startup.server(owner, name, language, roots, ledger, journal, env, interactive, window_app.clone())
        .map_err(|error| Hold::new(3, format!("The Broker pipe could not be started ({error:?}).")))?;

    let wait = stop.start_reader(input).and_then(|()| {
        let language = match language { Language::En => "en", Language::Ja => "ja" };
        let source = if source == "file" { "language.txt" } else { "Windows setting" };
        writeln!(out, "[READY] Owner Broker is running. DEV only. Press Ctrl+C here to stop it.")?;
        writeln!(out, "[INFO] Allowed folders: {full} full, {read_only} read-only for file tools")?;
        writeln!(out, "[INFO] Window language: {language} ({source})")?;
        writeln!(out, "[INFO] DEV write tools: off")?;
        if env.edit_pilot_executable.is_some() {
            let pilot_status = match (pilot_enabled, env.create_pilot) {
                (true, true) => "on (create on)",
                (true, false) => "on (create off)",
                (false, _) => "off (pilot folder unavailable)",
            };
            writeln!(out, "[INFO] Text edit pilot: {pilot_status}")?;
        }
        let source_review = if env.source_review_pilot { "on" } else { "off" };
        writeln!(out, "[INFO] Source review pilot: {source_review}")?;
        writeln!(out, "[INFO] Interactive pilot: {interactive_status}")?;
        if env.window_action_pilot {
            match window_app.as_deref() {
                Some(app)=>writeln!(out,"[INFO] Window action pilot: on ({app})")?,
                None=>writeln!(out,"[INFO] Window action pilot: off (app setting unavailable)")?,
            }
        }
        out.flush()?;
        stop.wait()
    });
    startup.shutdown(server)
        .map_err(|error| Hold::new(4, format!("Broker shutdown was not confirmed ({error:?}).")))?;
    wait.map_err(|_| Hold::new(4, "Broker input or output failed during serving."))?;
    Ok(Done::Stopped)
}
