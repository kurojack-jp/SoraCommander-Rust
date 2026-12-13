//! One session notification listener per Broker. Event codes are diagnostics only.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

const EVENT_HISTORY: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOperation {
    ModuleHandle,
    RegisterClass,
    CreateWindow,
    RegisterSession,
    GetMessage,
    PostClose,
    UnregisterSession,
    DestroyWindow,
    UnregisterClass,
    WaitForThread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    Spawn(Option<i32>),
    Native(SessionOperation, u32),
    StartupTimeout,
    UnexpectedExit,
    Panicked,
    GenerationExhausted,
    JoinTimeout,
    UnexpectedWait(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionHealth {
    Starting,
    Ready,
    Failed(SessionError),
    Closed,
}

struct SessionState {
    owner_session: u32,
    generation: u64,
    recent_events: VecDeque<usize>,
    health: SessionHealth,
}

impl SessionState {
    fn new(owner_session: u32) -> Self {
        Self {
            owner_session,
            generation: 0,
            recent_events: VecDeque::with_capacity(EVENT_HISTORY),
            health: SessionHealth::Starting,
        }
    }

    fn ready(&mut self) -> bool {
        if self.health == SessionHealth::Starting {
            self.health = SessionHealth::Ready;
            return true;
        }
        false
    }

    fn close(&mut self) {
        if matches!(self.health, SessionHealth::Starting | SessionHealth::Ready) {
            self.health = SessionHealth::Closed;
        }
    }

    fn fail(&mut self, error: SessionError) {
        if !matches!(self.health, SessionHealth::Failed(_)) {
            self.health = SessionHealth::Failed(error);
        }
    }

    fn event(&mut self, session: u32, code: usize) {
        if session != self.owner_session {
            return;
        }
        if self.recent_events.len() == EVENT_HISTORY {
            self.recent_events.pop_front();
        }
        self.recent_events.push_back(code);
        match self.generation.checked_add(1) {
            Some(next) => self.generation = next,
            None => self.fail(SessionError::GenerationExhausted),
        }
    }

    fn snapshot(&self) -> Option<u64> {
        (self.health == SessionHealth::Ready).then_some(self.generation)
    }
}

struct Shared {
    session: SessionState,
    // Serialized with posting so the window owner can withdraw it before destruction.
    #[cfg(windows)]
    window: Option<usize>,
    #[cfg(windows)]
    stopping: bool,
}

/// Read access to the Broker listener's session generation and diagnostic codes.
#[derive(Clone)]
pub struct SessionWatch(Arc<Mutex<Shared>>);

impl SessionWatch {
    fn new(owner_session: u32) -> Self {
        Self(Arc::new(Mutex::new(Shared {
            session: SessionState::new(owner_session),
            #[cfg(windows)]
            window: None,
            #[cfg(windows)]
            stopping: false,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(|poisoned| {
            let mut state = poisoned.into_inner();
            state.session.fail(SessionError::Panicked);
            state
        })
    }

    #[cfg(test)]
    pub(crate) fn ready_for_test(owner_session: u32) -> Self {
        let watch = Self::new(owner_session);
        assert!(watch.lock().session.ready());
        watch
    }

    #[cfg(test)]
    pub(crate) fn close_for_test(&self) {
        self.lock().session.close();
    }

    #[cfg(test)]
    pub(crate) fn event_for_test(&self, session: u32, code: usize) {
        self.lock().session.event(session, code);
    }

    pub(super) fn health(&self) -> SessionHealth {
        self.lock().session.health
    }

    /// Refuses a snapshot unless the window is registered and the listener is healthy.
    pub fn snapshot(&self) -> Option<SessionSnapshot> {
        let generation = self.lock().session.snapshot()?;
        Some(SessionSnapshot { watch: self.clone(), generation })
    }

    /// Recent event codes in arrival order. These do not attest to identity or presence.
    pub fn recent_events(&self) -> Vec<usize> {
        self.lock().session.recent_events.iter().copied().collect()
    }
}

/// The generation and listener observed at the start of a review.
#[derive(Clone)]
pub struct SessionSnapshot {
    watch: SessionWatch,
    generation: u64,
}

impl SessionSnapshot {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// A one-way validity check for a review. A later review takes its own snapshot.
#[derive(Clone)]
pub struct ReviewBinding(SessionSnapshot);

impl ReviewBinding {
    pub fn new(snapshot: SessionSnapshot) -> Option<Self> {
        let binding = Self(snapshot);
        binding.still_valid().then_some(binding)
    }

    pub fn still_valid(&self) -> bool {
        self.0.watch.lock().session.snapshot() == Some(self.0.generation)
    }
}

#[cfg(windows)]
pub(super) use native::SessionListener;

#[cfg(windows)]
mod native {
    use super::*;
    use crate::windows_broker_pipe::last_error;
    use std::{
        cell::OnceCell,
        mem,
        os::windows::io::AsRawHandle,
        panic::{AssertUnwindSafe, catch_unwind},
        ptr::{null, null_mut},
        sync::{atomic::{AtomicU64, Ordering}, mpsc::{self, Sender}},
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification},
            Threading::WaitForSingleObject,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
            PostMessageW, PostQuitMessage, RegisterClassW, UnregisterClassW, WM_APP, WM_CLOSE,
            WM_WTSSESSION_CHANGE, WNDCLASSW,
        },
    };

    pub(super) const STARTUP: Duration = Duration::from_secs(3);
    pub(super) const SHUTDOWN_MS: u32 = 2000;
    const STOP_MESSAGE: u32 = WM_APP + 1;
    static NEXT_CLASS: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        // The callback and window lifetime stay on this dedicated thread, including creation.
        static WATCH: OnceCell<SessionWatch> = const { OnceCell::new() };
    }

    pub(in crate::broker_server) struct SessionListener {
        watch: SessionWatch,
        thread: Option<JoinHandle<()>>,
    }

    impl SessionListener {
        pub(in crate::broker_server) fn start(owner_session: u32) -> Result<Self, SessionError> {
            let watch = SessionWatch::new(owner_session);
            let (ready, startup) = mpsc::channel();
            let worker_watch = watch.clone();
            let deadline = Instant::now() + STARTUP;
            let thread = thread::Builder::new()
                .name("sora-broker-session-events".into())
                .spawn(move || listener_thread(&worker_watch, &ready, deadline))
                .map_err(|error| SessionError::Spawn(error.raw_os_error()))?;
            let mut listener = Self { watch, thread: Some(thread) };
            let received = startup.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let error = match (received, listener.watch.health()) {
                (Ok(()), SessionHealth::Ready) => return Ok(listener),
                (_, SessionHealth::Failed(error)) => error,
                (Err(mpsc::RecvTimeoutError::Timeout), _) => SessionError::StartupTimeout,
                _ => SessionError::UnexpectedExit,
            };
            listener.watch.lock().session.fail(error);
            listener.request_stop();
            // A native startup call may still be blocked. The listener owns its cleanup
            // and cannot publish Ready after the caller has returned a startup failure.
            listener.thread.take();
            Err(error)
        }

        pub(in crate::broker_server) fn watch(&self) -> &SessionWatch {
            &self.watch
        }

        fn request_stop(&self) {
            let mut state = self.watch.lock();
            state.stopping = true;
            state.session.close();
            if let Some(window) = state.window {
                // SAFETY: the owner withdraws the handle under this lock before destroying it.
                if unsafe { PostMessageW(window as HWND, STOP_MESSAGE, 0, 0) } == 0 {
                    state.session.fail(SessionError::Native(SessionOperation::PostClose, last_error()));
                }
            }
        }

        pub(in crate::broker_server) fn shutdown(&mut self) -> Result<(), SessionError> {
            if let Some(thread) = self.thread.take() {
                self.request_stop();
                // SAFETY: the JoinHandle owns the thread handle throughout the bounded wait.
                let wait = unsafe { WaitForSingleObject(thread.as_raw_handle(), SHUTDOWN_MS) };
                let error = match wait {
                    WAIT_OBJECT_0 => thread.join().err().map(|_| SessionError::Panicked),
                    WAIT_TIMEOUT => Some(SessionError::JoinTimeout),
                    WAIT_FAILED => Some(SessionError::Native(SessionOperation::WaitForThread, last_error())),
                    other => Some(SessionError::UnexpectedWait(other)),
                };
                if let Some(error) = error {
                    self.watch.lock().session.fail(error);
                }
            }
            match self.watch.health() {
                SessionHealth::Failed(error) => Err(error),
                _ => Ok(()),
            }
        }
    }

    impl Drop for SessionListener {
        fn drop(&mut self) {
            let _ = self.shutdown();
        }
    }

    #[derive(Default)]
    struct Window {
        instance: HINSTANCE,
        class: u16,
        hwnd: HWND,
        registered: bool,
    }

    impl Window {
        fn register(&mut self) -> Result<(), SessionError> {
            // SAFETY: a null name obtains the running executable's module handle.
            self.instance = unsafe { GetModuleHandleW(null()) };
            if self.instance.is_null() {
                return Err(SessionError::Native(SessionOperation::ModuleHandle, last_error()));
            }
            let id = NEXT_CLASS.fetch_add(1, Ordering::Relaxed);
            let name: Vec<u16> = format!("SoraBrokerSessionEvents_{id}").encode_utf16().chain([0]).collect();
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: self.instance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: name.as_ptr(),
            };
            // SAFETY: the windows-sys class layout, NUL-terminated name and static callback are valid.
            self.class = unsafe { RegisterClassW(&class) };
            if self.class == 0 {
                return Err(SessionError::Native(SessionOperation::RegisterClass, last_error()));
            }
            // SAFETY: the class atom and instance are live; no create data or parent is supplied.
            self.hwnd = unsafe {
                CreateWindowExW(0, self.class as usize as *const u16, null(), 0, 0, 0, 0, 0,
                                null_mut(), null_mut(), self.instance, null())
            };
            if self.hwnd.is_null() {
                return Err(SessionError::Native(SessionOperation::CreateWindow, last_error()));
            }
            // SAFETY: this thread owns the live hidden window.
            if unsafe { WTSRegisterSessionNotification(self.hwnd, NOTIFY_FOR_THIS_SESSION) } == 0 {
                return Err(SessionError::Native(SessionOperation::RegisterSession, last_error()));
            }
            self.registered = true;
            Ok(())
        }

        fn cleanup(self, watch: &SessionWatch) {
            // SAFETY: a successful registration is removed on the owning thread before destruction.
            if self.registered && unsafe { WTSUnRegisterSessionNotification(self.hwnd) } == 0 {
                let error = last_error();
                watch.lock().session.fail(SessionError::Native(SessionOperation::UnregisterSession, error));
            }
            // SAFETY: this is the owning thread and the window has been withdrawn from shared state.
            if !self.hwnd.is_null() && unsafe { DestroyWindow(self.hwnd) } == 0 {
                let error = last_error();
                watch.lock().session.fail(SessionError::Native(SessionOperation::DestroyWindow, error));
            }
            // SAFETY: the atom came from this module's registration and window destruction has been attempted.
            if self.class != 0 && unsafe { UnregisterClassW(self.class as usize as *const u16, self.instance) } == 0 {
                let error = last_error();
                watch.lock().session.fail(SessionError::Native(SessionOperation::UnregisterClass, error));
            }
        }
    }

    fn listener_thread(watch: &SessionWatch, ready: &Sender<()>, deadline: Instant) {
        let mut window = Window::default();
        let result = catch_unwind(AssertUnwindSafe(|| {
            WATCH.with(|slot| slot.set(watch.clone())).map_err(|_| SessionError::UnexpectedExit)?;
            window.register()?;
            {
                let mut state = watch.lock();
                if Instant::now() >= deadline || !state.session.ready() {
                    return Err(SessionError::StartupTimeout);
                }
                state.window = Some(window.hwnd as usize);
                ready.send(()).map_err(|_| SessionError::StartupTimeout)?;
            }
            message_loop(window.hwnd, watch)
        })).unwrap_or(Err(SessionError::Panicked));
        {
            let mut state = watch.lock();
            if let Err(error) = result {
                state.session.fail(error);
            }
            state.window = None;
        }
        window.cleanup(watch);
    }

    fn message_loop(hwnd: HWND, watch: &SessionWatch) -> Result<(), SessionError> {
        let mut message = MSG::default();
        loop {
            // SAFETY: message is a writable MSG and this thread reads its own queue.
            let status = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if status < 0 {
                return Err(SessionError::Native(SessionOperation::GetMessage, last_error()));
            }
            if status == 0 {
                return Err(SessionError::UnexpectedExit);
            }
            if message.hwnd == hwnd && message.message == STOP_MESSAGE && watch.lock().stopping {
                return Ok(());
            }
            // SAFETY: GetMessageW successfully initialized this message with Win32 data.
            unsafe { DispatchMessageW(&message); }
        }
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, code: WPARAM, session: LPARAM) -> LRESULT {
        let result = catch_unwind(|| {
            match message {
                WM_WTSSESSION_CHANGE => {
                    WATCH.with(|slot| {
                        if let Some(watch) = slot.get() {
                            // WTS session IDs are DWORDs even on a 32-bit target.
                            if let Ok(session) = u32::try_from(session as usize) {
                                watch.lock().session.event(session, code);
                            }
                        }
                    });
                    0
                }
                WM_CLOSE => {
                    // Prevent default destruction before WTS unregistration.
                    fail_window(SessionError::UnexpectedExit);
                    0
                }
                _ => {
                    // SAFETY: the original Win32 window and message parameters are forwarded unchanged.
                    unsafe { DefWindowProcW(hwnd, message, code, session) }
                }
            }
        });
        match result {
            Ok(value) => value,
            Err(payload) => {
                // A panic payload can have a destructor that panics.
                mem::forget(payload);
                fail_window(SessionError::Panicked);
                0
            }
        }
    }

    fn fail_window(error: SessionError) {
        let _ = WATCH.try_with(|slot| {
            if let Some(watch) = slot.get() {
                watch.lock().session.fail(error);
            }
        });
        // SAFETY: this posts WM_QUIT to the window owner's own thread queue.
        unsafe { PostQuitMessage(0); }
    }
}

#[cfg(test)]
#[path = "session_events_tests.rs"]
mod tests;
