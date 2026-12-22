use super::{Environment, Input, Roots, Startup, WindowLanguage, edit_pilot_root};
use std::{
    collections::HashSet,
    io::{self, BufReader, ErrorKind, Read, Write},
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, mpsc},
    thread,
};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, GetConsoleMode, SetConsoleCtrlHandler};

use crate::{
    broker_link::{OwnerEvidence, PipeError},
    broker_policy::BrokerPolicy,
    broker_runner::{ConsoleError, JobManager, JournalDrain, list_unknown, resolve_unknown},
    broker_server::{BrokerServer, ServerError},
    broker_service::BrokerService,
    command_receipts::live::Worker as ReceiptWorker,
    doctor::{Language, configured_language},
    launch_ledger::{LEDGER_NAME, LaunchLedger, LedgerError},
    owner_review::{OwnerReview, PendingReviews},
    owner_storage::{LeaseError, OwnerLease, StorageError, ensure_owner_storage},
    read_files::{CommandRoots, allowed_roots_config::AllowedRootsConfig},
    session_journal::{JournalError, SessionJournal},
    windows_broker_identity::local_owner_evidence,
    windows_broker_pipe::broker_pipe_present,
    window_action_receipts::WindowWorker,
};

pub(super) struct Native {
    receipts_enabled: bool,
    receipt_storage: Option<PathBuf>,
}

impl Native {
    pub(super) fn new(receipts_enabled: bool) -> Self {
        Self { receipts_enabled, receipt_storage: None }
    }

    fn take_receipt_storage(&mut self, window_app: Option<&str>) -> (Option<PathBuf>, Option<PathBuf>) {
        let command = self.receipt_storage.take();
        let window = command.as_ref().filter(|_| window_app.is_some()).cloned();
        (command, window)
    }
}

pub(super) struct NativeServer {
    broker: BrokerServer,
    // Drop after the Broker stops serving, before startup releases the Owner lease.
    _journal: JournalDrain,
    _window_log: Option<crate::window_action_log::Worker>,
    receipts: Option<ReceiptWorker>,
    window_receipts: Option<WindowWorker>,
}

impl Startup for Native {
    type Lease = OwnerLease;
    type Ledger = LaunchLedger;
    type Journal = SessionJournal;
    type Server = NativeServer;

    fn owner(&mut self) -> Result<OwnerEvidence, PipeError> {
        local_owner_evidence()
    }

    fn is_console(&mut self, input: &Input) -> bool {
        match input {
            Input::Stdin(stdin) => {
                let mut mode = 0;
                // SAFETY: the borrowed standard handle and writable mode output are valid for the query.
                unsafe { GetConsoleMode(stdin.as_raw_handle(), &mut mode) != 0 }
            }
            #[cfg(test)]
            Input::Synthetic(_) => false,
        }
    }

    fn acquire(&mut self, owner: &OwnerEvidence, _environment: &Environment) -> Result<OwnerLease, LeaseError> {
        #[cfg(test)]
        if let Some(name) = &_environment.synthetic_lease {
            return OwnerLease::acquire_synthetic(name);
        }
        OwnerLease::acquire(owner)
    }

    fn pipe_running(&mut self, name: &str) -> io::Result<bool> {
        broker_pipe_present(name)
    }

    fn language(&mut self, profile: &str) -> Result<WindowLanguage, &'static str> {
        configured_language(Some(profile)).map(|(language, source)| WindowLanguage(language, source))
    }

    fn window_action_app(&mut self, profile: &str) -> Option<Vec<u8>> {
        use crate::read_files::allowed_roots_config::{OwnerSetting,read_owner_setting};
        read_owner_setting(profile,OwnerSetting::TunnelScreenApp).ok().flatten()
    }

    fn unified_screen_apps(&mut self, profile: &str) -> Option<String> {
        crate::tunnel_launch::read_unified_screen_apps(profile).ok()
    }

    fn roots(&mut self, checkout: &str, profile: &str) -> Result<Roots, &'static str> {
        let config = AllowedRootsConfig::read_startup(checkout, profile).map_err(|error| error.reason)?;
        let distinct = |paths: &[String]| {
            let mut seen = HashSet::new();
            paths.iter().filter(|path| seen.insert(*path)).cloned().collect::<Vec<_>>()
        };
        let full = distinct(config.full());
        let read_only = distinct(config.read_only());
        Ok(Roots {
            commands: CommandRoots::from_paths(&full, &read_only)?,
            full: full.len(),
            read_only: read_only.len(),
        })
    }

    fn storage(&mut self, parent: &Path) -> Result<PathBuf, StorageError> {
        let storage = ensure_owner_storage(parent)?;
        if self.receipts_enabled { self.receipt_storage = Some(storage.clone()); }
        Ok(storage)
    }

    fn ledger(&mut self, storage: &Path) -> Result<LaunchLedger, LedgerError> {
        LaunchLedger::open(storage.join(LEDGER_NAME))
    }

    fn journal(&mut self, storage: &Path, archive: bool) -> Result<SessionJournal, JournalError> {
        SessionJournal::open(storage, archive)
    }

    fn unknown_count(&mut self, ledger: &LaunchLedger) -> Result<usize, LedgerError> {
        ledger.unresolved().map(|rows| rows.len())
    }

    fn console(
        &mut self, mut ledger: LaunchLedger, resolve_id: Option<&str>, input: Input, out: &mut dyn Write,
    ) -> Result<bool, ConsoleError> {
        match resolve_id {
            Some(id) => return resolve_unknown(&mut ledger, id, BufReader::new(input), out),
            None => {
                let count = list_unknown(&ledger, &mut *out)?;
                writeln!(out, "[INFO] {count} launch(es) with an unknown outcome.")?;
            }
        }
        Ok(true)
    }

    fn server(
        &mut self, owner: OwnerEvidence, name: &str, language: Language, roots: Roots,
        ledger: LaunchLedger, journal: SessionJournal, environment: &Environment,
        interactive: Option<Arc<crate::broker_runner::InteractivePython>>, window_app: Option<String>,
    ) -> Result<(NativeServer, bool), ServerError> {
        let (jobs, drain) = JobManager::new(ledger).with_journal(journal)
            .map_err(|_| ServerError::ServiceUnavailable)?;
        let mut pilot_enabled = false;
        let enabled = &mut pilot_enabled;
        let window_owner=owner.clone();
        let (window_log_sink,window_log) = if window_app.is_some() {
            let result = environment.local_app_data.as_deref().map(crate::owner_storage::owner_storage_path)
                .and_then(|path| crate::window_action_log::Worker::start(path,environment.log_level).ok());
            match result {
                Some((sink,worker)) => (Some(sink),Some(worker)),
                None => {
                    crate::owner_review::write_diagnostic("[WARN] Window action file logging unavailable. Console diagnostics are still available.");
                    (None,None)
                }
            }
        } else { (None,None) };
        let (receipt_storage, window_storage) = self.take_receipt_storage(window_app.as_deref());
        let (receipts, ingress) = match receipt_storage {
            Some(storage) => {
                let (worker, ingress) = ReceiptWorker::start(storage, owner.clone());
                (Some(worker), Some(ingress))
            }
            None => (None, None),
        };
        let (window_receipts, window_ingress) = match window_storage {
            Some(storage) => {
                let (worker, ingress) = WindowWorker::start_window(storage, owner.clone());
                (Some(worker), Some(ingress))
            }
            None => (None, None),
        };
        let broker = BrokerServer::start_named(owner, name, move |watch| {
            let pending = Arc::new(PendingReviews::default());
            #[cfg(test)]
            let review = if environment.fake_dialog {
                Ok(OwnerReview::for_test(pending, jobs, watch, NoDialog))
            } else {
                OwnerReview::with_language(pending, jobs, watch, language)
            };
            #[cfg(not(test))]
            let review = OwnerReview::with_language(pending, jobs, watch, language);
            let review = review.map_err(|_| ServerError::ServiceUnavailable)?;
            let mut service = BrokerService::new(BrokerPolicy::new(roots.commands), review);
            if let Some(ingress) = ingress {
                if !service.set_command_receipts(ingress) {
                    return Err(ServerError::ServiceUnavailable);
                }
            }
            if let Some(root) = environment.edit_pilot_executable.as_deref().and_then(edit_pilot_root) {
                if let Some(root) = root.to_str() {
                    *enabled = service.enable_text_pilot(root, environment.create_pilot);
                }
            }
            if environment.source_review_pilot {
                service.enable_source_review();
            }
            if let Some(app)=window_app { service.enable_window_action(app,window_owner,window_log_sink,window_ingress); }
            if let Some(python) = interactive {
                service.enable_interactive(python);
            }
            Ok(service)
        })?;
        Ok((NativeServer { broker, _journal: drain, _window_log: window_log, receipts, window_receipts }, pilot_enabled))
    }

    fn shutdown(&mut self, mut server: NativeServer) -> Result<(), ServerError> {
        let result = server.broker.shutdown();
        // Start the window deadline only after the window pilot has stopped.
        // The existing command-receipt stop keeps its own deadline and order.
        if let Some(receipts) = &server.window_receipts { receipts.close_window(); }
        if let Some(receipts) = server.receipts.take() {
            let unsaved = receipts.stop();
            // Keep the launcher’s fixed private stdout transcript unchanged.
            crate::owner_review::write_diagnostic(format_args!("[INFO] Command receipts not saved: {unsaved}."));
        }
        if let Some(window_worker) = server.window_receipts.take() {
            let unsaved = window_worker.stop();
            crate::owner_review::write_diagnostic(format_args!("[INFO] Window action receipts not saved: {unsaved}."));
        }
        result
    }

    fn release(&mut self, lease: OwnerLease) -> Result<(), LeaseError> {
        lease.release()
    }
}

#[cfg(test)]
#[test]
fn command_receipt_storage_requires_exact_opt_in_and_seal() {
    use std::ffi::OsStr;
    let mut env = Environment::default();
    assert!(!Native::new(env.unified_receipts).receipts_enabled);
    for (value, sealed, on) in [(None, true, false), (Some("1"), false, false),
        (Some("1 "), true, false), (Some("0"), true, false), (Some("1"), true, true)]
    {
        env.configure_unified_receipts(value.map(OsStr::new), sealed);
        let native = Native::new(env.unified_receipts);
        assert_eq!(native.receipts_enabled, on);
        assert!(native.receipt_storage.is_none());
    }
}

#[cfg(test)]
#[test]
fn window_action_receipt_storage_needs_unified_opt_in_seal_and_enabled_window() {
    use std::ffi::OsStr;
    let synthetic = PathBuf::from("synthetic-owner-storage");
    for (value, sealed, expected_command) in [(None,true,false),(Some("1"),false,false),
        (Some("1 "),true,false),(Some("1"),true,true)] {
        for app in [None, Some("Synthetic.App_0123456789abc")] {
            let mut env = Environment::default();
            env.configure_unified_receipts(value.map(OsStr::new), sealed);
            let mut native = Native::new(env.unified_receipts);
            // Stub out the result of successful directory validation. No filesystem I/O.
            native.receipt_storage = native.receipts_enabled.then(|| synthetic.clone());
            let (command, window) = native.take_receipt_storage(app);
            assert_eq!(command.as_ref(), expected_command.then_some(&synthetic));
            assert_eq!(window.as_ref(), (expected_command && app.is_some()).then_some(&synthetic));
            assert!(native.receipt_storage.is_none());
        }
    }
}

#[cfg(test)]
struct NoDialog;

#[cfg(test)]
impl crate::owner_review::OwnerDialog for NoDialog {
    fn show(
        &self, _: crate::owner_review::DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send),
    ) -> Result<crate::owner_review::DialogDecision, crate::owner_review::DialogError> {
        panic!("B7b status fixture unexpectedly reached the Owner dialog")
    }
}

type StopSignal = mpsc::Sender<io::Result<()>>;
type CloseCompletion = Arc<(Mutex<bool>, Condvar)>;

pub(super) struct StopControl {
    tx: StopSignal,
    rx: mpsc::Receiver<io::Result<()>>,
    _handler: Option<ControlHandler>,
}

impl StopControl {
    pub(super) fn new(input: &Input) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let handler = if matches!(input, Input::Stdin(_)) {
            Some(ControlHandler::install(tx.clone())?)
        } else {
            None
        };
        Ok(Self { tx, rx, _handler: handler })
    }

    pub(super) fn start_reader(&self, mut input: Input) -> io::Result<()> {
        let tx = self.tx.clone();
        // Console control can stop the main thread while this read is blocked.
        // The Broker executable exits immediately after the main thread's cleanup.
        thread::Builder::new().name("sora-broker-stdin".into()).spawn(move || {
            let mut buffer = [0; 4096];
            let result = loop {
                match input.read(&mut buffer) {
                    Ok(0) => break Ok(()),
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => break Err(error),
                }
            };
            let _ = tx.send(result);
        })?;
        Ok(())
    }

    pub(super) fn wait(&self) -> io::Result<()> {
        self.rx.recv().map_err(|_| io::Error::other("Broker stop signal unavailable"))?
    }
}

static REGISTRATION: Mutex<()> = Mutex::new(());
static ACTIVE: Mutex<Option<(StopSignal, CloseCompletion)>> = Mutex::new(None);

struct ControlHandler {
    completion: CloseCompletion,
    _registration: MutexGuard<'static, ()>,
}

impl ControlHandler {
    fn install(tx: StopSignal) -> io::Result<Self> {
        let registration = REGISTRATION.try_lock().map_err(|_| io::Error::other("Broker stop handler already in use"))?;
        let completion = Arc::new((Mutex::new(false), Condvar::new()));
        *ACTIVE.lock().unwrap_or_else(|error| error.into_inner()) = Some((tx, Arc::clone(&completion)));
        // SAFETY: the callback has a static address and uses synchronized process-local state only.
        if unsafe { SetConsoleCtrlHandler(Some(console_control), 1) } == 0 {
            let error = io::Error::last_os_error();
            *ACTIVE.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
            return Err(error);
        }
        Ok(Self { completion, _registration: registration })
    }
}

impl Drop for ControlHandler {
    fn drop(&mut self) {
        let (finished, changed) = &*self.completion;
        *finished.lock().unwrap_or_else(|error| error.into_inner()) = true;
        changed.notify_all();
        // SAFETY: the same static callback is being removed while its registration is held exclusively.
        unsafe { SetConsoleCtrlHandler(Some(console_control), 0) };
        *ACTIVE.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

extern "system" fn console_control(event: u32) -> i32 {
    if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
        return 0;
    }
    let signals = ACTIVE.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let Some((tx, completion)) = signals else { return 0 };
    let _ = tx.send(Ok(()));
    if event == CTRL_CLOSE_EVENT {
        // Windows terminates the process when this handler returns or its
        // deadline expires. Keep it alive through main-thread lease release.
        let (finished, changed) = &*completion;
        let finished = finished.lock().unwrap_or_else(|error| error.into_inner());
        drop(changed.wait_while(finished, |finished| !*finished).unwrap_or_else(|error| error.into_inner()));
    }
    1
}
