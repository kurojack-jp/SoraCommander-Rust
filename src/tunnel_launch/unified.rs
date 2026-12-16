//! Opt-in combined tunnel. Only the newly spawned Broker is ever admitted.
//! Neither a process name nor a successful presence check grants authority.
use super::*;
use crate::windows_broker_pipe::{ExpectedBroker, WindowsPipeBackend};
use std::{
    collections::BTreeMap,
    io::BufRead,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod broker_spawn;
mod client;
#[cfg(test)]
mod tests;

pub(super) const MAX_IDENTITY_CHARS: usize =
    " --broker-pid 4294967295 --broker-created 18446744073709551615".len();
const CANCELLED: Hold = Hold(18, "[HOLD] Start interrupted. No retry.");
const NOT_READY: Hold = Hold(20, "[HOLD] Could not confirm the new Broker, its window app and its local pipe. Tunnel not started.");
const APP_REFUSED: Hold = Hold(20, "[HOLD] The Broker did not enable window actions for the confirmed app. Tunnel not started.");
const BROKER_EXIT: Hold = Hold(21, "[HOLD] The owned Broker exited unexpectedly. No restart or resend.");
const CLEANUP: Hold = Hold(22, "[HOLD] Clean shutdown was not confirmed. Check the Broker and tunnel locally. Do not retry commands or actions.");
const READY: &[u8] = b"[READY] Owner Broker is running. DEV only. Press Ctrl+C here to stop it.";
const STOPPED: &[u8] = b"[STOPPED] Owner Broker stopped.";
const RECEIPTS_MSG: &str = "[INFO] Command receipts are saved for this run (request_id and final status only).";
pub(super) const CONNECTED_MSG: &str = "[INFO] Owner Broker verified. Tunnel client started once. Press Ctrl+C here to stop both.";
const POLL: Duration = Duration::from_millis(20);
const START_BUDGET: Duration = Duration::from_secs(15);
const STOP_BUDGET: Duration = Duration::from_secs(30);
const MAX_REPORT: usize = 8192;

type Environment = BTreeMap<&'static str, OsString>;

fn child_environment(profile: &str, get: impl Fn(&str) -> Option<OsString>) -> Environment {
    CHILD_ENV.iter().copied().filter_map(|name| {
        let value = if name == "USERPROFILE" { Some(OsString::from(profile)) } else { get(name) };
        value.map(|value| (name, value))
    }).collect()
}

fn broker_command(checkout: &str, environment: &Environment, log_level: crate::commander_log_level::Level) -> broker_spawn::Spec {
    let mut environment = environment.clone();
    environment.insert("SORA_NEXT_WINDOW_ACTION_PILOT", "1".into());
    environment.insert("SORA_NEXT_UNIFIED_SCREEN_APPS", "1".into());
    environment.insert(crate::broker_main::Environment::UNIFIED_RECEIPTS_ENV, "1".into());
    environment.insert(crate::commander_log_level::ENV, log_level.label().into());
    environment.insert(broker_spawn::SEAL_ENV, "1".into());
    broker_spawn::Spec {
        executable: format!("{checkout}{BROKER_EXE}").replace('/', "\\").into(),
        cwd: checkout.into(),
        argv: vec!["--owner-settings".into(), checkout.into()],
        environment,
    }
}

pub(super) fn bind_child(command: &mut String, child: ExpectedBroker) -> Result<(), Hold> {
    if child.pid == 0 || child.created == 0 { return Err(NOT_READY); }
    let suffix = format!(" --broker-pid {} --broker-created {}", child.pid, child.created);
    if command.len() + suffix.len() > MAX_COMMAND_CHARS { return Err(ROOTS_LENGTH); }
    command.push_str(&suffix);
    Ok(())
}

/// Parse only the fixed startup transcript from the child's private stdout.
/// No line is relayed. Bound the entire transcript, even without a newline.
/// The reader stays alive through the Broker's final flush on graceful shutdown.
fn transcript(input: impl Read, app: &str, ready: mpsc::SyncSender<Result<(), Hold>>) -> bool {
    let expected = format!("[INFO] Window action pilot: on ({app})");
    let mut input = io::BufReader::new(input.take((MAX_REPORT + 1) as u64));
    let mut consumed = 0;
    let mut sealed = false;
    let mut saw_ready = false;
    let mut announced = false;
    let mut stopped = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.read_until(b'\n', &mut line) {
            Ok(0) => return stopped,
            Ok(n) => consumed += n,
            Err(_) => return false,
        }
        if stopped || consumed > MAX_REPORT || !line.ends_with(b"\n") { return false; }
        let Some(line) = one_line(&line, MAX_REPORT) else { return false };
        if !sealed {
            if line != broker_spawn::SEALED { return false; }
            sealed = true;
        } else if line == READY && !saw_ready {
            saw_ready = true;
        } else if saw_ready && !announced && line.starts_with(b"[INFO] Window action pilot:") {
            // Keep draining the private stream after a refused app too. Dropping
            // the reader here would itself break the child's final STOPPED flush.
            let result = if line == expected.as_bytes() { Ok(()) } else { Err(APP_REFUSED) };
            if ready.try_send(result).is_err() { return false; }
            announced = true;
        } else if announced && line == STOPPED {
            stopped = true;
        } else if !saw_ready || announced || !line.starts_with(b"[INFO] ") {
            return false;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End { Interrupted, ClientExit }

/// A single forward-only sequence. No readiness failure can fall back to a
/// pre-existing Broker; every path after spawn reaches the same cleanup.
trait Session {
    fn cancelled(&self) -> bool;
    fn spawn_broker(&mut self) -> Result<ExpectedBroker, Hold>;
    fn await_app(&mut self, deadline: Instant) -> Result<(), Hold>;
    fn verify(&mut self, expected: ExpectedBroker, deadline: Instant) -> Result<(), Hold>;
    fn spawn_client(&mut self, child: ExpectedBroker) -> Result<(), Hold>;
    fn monitor(&mut self) -> Result<End, Hold>;
    fn close_broker_input(&mut self);
    fn stop_client(&mut self, interrupted: bool) -> Result<(), Hold>;
    fn stopped(&mut self, deadline: Instant) -> Result<(), Hold>;
}

fn supervise(session: &mut impl Session, emit: &mut impl FnMut(&str)) -> Result<u8, Hold> {
    if session.cancelled() { return Err(CANCELLED); }
    let outcome = (|| {
        let deadline = Instant::now() + START_BUDGET;
        let child = session.spawn_broker()?;
        if session.cancelled() { return Err(CANCELLED); }
        session.await_app(deadline)?;
        if session.cancelled() { return Err(CANCELLED); }
        session.verify(child, deadline)?;
        if session.cancelled() { return Err(CANCELLED); }
        if Instant::now() >= deadline { return Err(NOT_READY); }
        session.spawn_client(child)?;
        emit(RECEIPTS_MSG);
        emit(CONNECTED_MSG);
        session.monitor()
    })();
    let deadline = Instant::now() + STOP_BUDGET;
    session.close_broker_input();
    let client = session.stop_client(matches!(outcome, Ok(End::Interrupted)));
    let broker = session.stopped(deadline);
    if client.is_err() || broker.is_err() {
        // Keep both facts: the initial refusal and the unverified stop. The
        // caller prints the final HOLD and cannot mistake this for success.
        if let Err(reason) = outcome {
            if reason.0 != CLEANUP.0 { emit(reason.1); }
        }
        return Err(CLEANUP);
    }
    outcome.map(|_| 0)
}

struct Native<'a> {
    ready: Checked<'a>,
    environment: Environment,
    log_level: crate::commander_log_level::Level,
    broker: Option<broker_spawn::Broker>,
    report: Option<(Receiver<Result<(), Hold>>, JoinHandle<bool>)>,
    client: Option<client::ClientJob>,
}

fn interrupted() -> bool { STOP.load(std::sync::atomic::Ordering::SeqCst) }

fn broker_live(broker: &broker_spawn::Broker) -> Result<(), Hold> {
    match broker_spawn::wait(broker.process.raw(), 0) {
        Ok(None) => Ok(()),
        _ => Err(BROKER_EXIT),
    }
}

fn await_broker_app(
    messages: &Receiver<Result<(), Hold>>, deadline: Instant,
    cancelled: impl Fn() -> bool, live: impl Fn() -> Result<(), Hold>,
) -> Result<(), Hold> {
    while Instant::now() < deadline {
        if cancelled() { return Err(CANCELLED); }
        match messages.try_recv() {
            Ok(result) => return result,
            Err(TryRecvError::Disconnected) => return Err(NOT_READY),
            Err(TryRecvError::Empty) => {
                live()?;
                thread::sleep(POLL);
            }
        }
    }
    Err(NOT_READY)
}

impl Session for Native<'_> {
    fn cancelled(&self) -> bool { interrupted() }

    fn spawn_broker(&mut self) -> Result<ExpectedBroker, Hold> {
        let app = self.ready.screen_app.clone().ok_or(NOT_READY)?;
        let command = broker_command(self.ready.input.checkout, &self.environment, self.log_level);
        if interrupted() { return Err(CANCELLED); }
        let broker = self.broker.insert(broker_spawn::spawn(&command).map_err(|_| NOT_READY)?);
        let output = broker.output.take().ok_or(NOT_READY)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let reader = thread::Builder::new().name("broker-report".into())
            .spawn(move || transcript(output, &app, tx)).map_err(|_| NOT_READY)?;
        self.report = Some((rx, reader));
        ExpectedBroker::inspect(broker.process.pid, &broker.process).map_err(|_| NOT_READY)
    }

    fn await_app(&mut self, deadline: Instant) -> Result<(), Hold> {
        let (messages, _) = self.report.as_ref().ok_or(NOT_READY)?;
        await_broker_app(messages, deadline, interrupted, || {
            broker_live(self.broker.as_ref().ok_or(NOT_READY)?)
        })
    }

    fn verify(&mut self, child: ExpectedBroker, deadline: Instant) -> Result<(), Hold> {
        // The startup report alone is not evidence of the peer on the real pipe.
        readiness(self.ready.input, native_probe)?;
        WindowsPipeBackend::probe_child(child, deadline.min(Instant::now() + Duration::from_secs(1)))
            .map_err(|_| NOT_READY)?;
        broker_live(self.broker.as_mut().ok_or(NOT_READY)?)
    }

    fn spawn_client(&mut self, child: ExpectedBroker) -> Result<(), Hold> {
        bind_child(&mut self.ready.command, child)?;
        let broker = self.broker.as_mut().ok_or(NOT_READY)?;
        let report = &self.report.as_ref().ok_or(NOT_READY)?.1;
        let check = || {
            if interrupted() { return Err(CANCELLED); }
            if report.is_finished() { return Err(NOT_READY); }
            broker_live(broker)
        };
        self.client = Some(client::ClientJob::start(&self.ready, &self.environment, check)?);
        Ok(())
    }

    fn monitor(&mut self) -> Result<End, Hold> {
        let broker = self.broker.as_mut().ok_or(BROKER_EXIT)?;
        let client = self.client.as_ref().ok_or(WAIT_FAILED)?;
        let report = &self.report.as_ref().ok_or(BROKER_EXIT)?.1;
        loop {
            if interrupted() { return Ok(End::Interrupted); }
            if broker_live(broker).is_err() || report.is_finished() {
                return if interrupted() { Ok(End::Interrupted) } else { Err(BROKER_EXIT) };
            }
            if let Some(code) = client.exit_code()? {
                if interrupted() { return Ok(End::Interrupted); }
                return if code == 0 { Ok(End::ClientExit) } else { Err(WAIT_FAILED) };
            }
            thread::sleep(POLL);
        }
    }

    fn close_broker_input(&mut self) {
        // This is the only writer. No child in the client Job inherited it.
        if let Some(child) = &mut self.broker { drop(child.stop.take()); }
    }

    fn stop_client(&mut self, ctrl: bool) -> Result<(), Hold> {
        if let Some(client) = self.client.take() { client.stop(ctrl)?; }
        Ok(())
    }

    fn stopped(&mut self, deadline: Instant) -> Result<(), Hold> {
        let Some(child) = self.broker.as_mut() else { return Ok(()) };
        while Instant::now() < deadline {
            let Some(code) = broker_spawn::wait(child.process.raw(), 0).map_err(|_| CLEANUP)? else {
                thread::sleep(POLL);
                continue;
            };
            if code != 0 { return Err(CLEANUP); }
            if self.report.as_ref().is_some_and(|(_, worker)| worker.is_finished()) {
                let (_, reader) = self.report.take().ok_or(CLEANUP)?;
                return if reader.join().unwrap_or(false) { Ok(()) } else { Err(CLEANUP) };
            }
            thread::sleep(POLL);
        }
        // Never tear down a Broker in an unknown ledger/shutdown state.
        Err(CLEANUP)
    }
}

pub(super) fn launch(
    ready: Checked<'_>, get: impl Fn(&str) -> Option<OsString>, emit: &mut impl FnMut(&str),
) -> Result<u8, Hold> {
    let log_level = crate::commander_log_level::Level::parse(get(crate::commander_log_level::ENV).as_deref());
    let environment = child_environment(ready.profile, get);
    let mut session = Native { ready, environment, log_level, broker: None, report: None, client: None };
    emit("[INFO] Starting the Owner Broker first. Only its verified pipe can open this tunnel.");
    let result = supervise(&mut session, emit);
    if result.is_ok() { emit("[STOPPED] Broker and tunnel stopped."); }
    result
}
