use super::*;

#[test]
fn every_owner_event_revokes_the_previous_binding() {
    let watch = SessionWatch::new(7);
    assert_eq!(watch.health(), SessionHealth::Starting);
    assert!(watch.snapshot().is_none());
    assert!(watch.lock().session.ready());
    let snapshot = watch.snapshot().unwrap();
    assert_eq!(snapshot.generation(), 0);
    let first = ReviewBinding::new(snapshot).unwrap();

    watch.lock().session.event(8, 7);
    assert!(first.still_valid());
    assert_eq!(watch.snapshot().unwrap().generation(), 0);
    assert!(watch.recent_events().is_empty());

    // Lock, unlock, disconnect, reconnect, unfamiliar code and a duplicate.
    let codes = [7, 8, 4, 3, 99, 99];
    for (index, code) in codes.into_iter().enumerate() {
        let stale = watch.snapshot().unwrap();
        let previous = ReviewBinding::new(watch.snapshot().unwrap()).unwrap();
        watch.lock().session.event(7, code);
        assert!(!first.still_valid());
        assert!(!previous.still_valid());
        assert!(ReviewBinding::new(stale).is_none());
        let fresh = watch.snapshot().unwrap();
        assert_eq!(fresh.generation(), (index + 1) as u64);
        assert!(ReviewBinding::new(fresh).unwrap().still_valid());
    }
    assert_eq!(watch.recent_events(), codes);
}

#[test]
fn failed_and_closed_listeners_never_revive_a_binding() {
    for terminal in [SessionHealth::Failed(SessionError::UnexpectedExit), SessionHealth::Closed] {
        let watch = SessionWatch::new(7);
        assert!(watch.lock().session.ready());
        assert!(!watch.lock().session.ready());
        let stale = watch.snapshot().unwrap();
        let binding = ReviewBinding::new(watch.snapshot().unwrap()).unwrap();
        {
            let mut shared = watch.lock();
            match terminal {
                SessionHealth::Failed(error) => shared.session.fail(error),
                SessionHealth::Closed => shared.session.close(),
                _ => unreachable!(),
            }
            shared.session.close();
            assert!(!shared.session.ready());
            shared.session.event(7, 8);
        }
        assert_eq!(watch.health(), terminal);
        assert!(watch.snapshot().is_none());
        assert!(ReviewBinding::new(stale).is_none());
        assert!(!binding.still_valid());
    }
}

#[test]
fn a_startup_failure_or_stop_prevents_ready_and_preserves_the_first_error() {
    let mut state = SessionState::new(7);
    state.close();
    assert!(!state.ready());
    assert_eq!(state.snapshot(), None);

    let mut state = SessionState::new(7);
    state.fail(SessionError::StartupTimeout);
    state.fail(SessionError::UnexpectedExit);
    assert!(!state.ready());
    assert_eq!(state.health, SessionHealth::Failed(SessionError::StartupTimeout));
    assert_eq!(state.snapshot(), None);
}

#[test]
fn generation_exhaustion_fails_closed_and_event_history_is_bounded() {
    let watch = SessionWatch::new(7);
    {
        let mut shared = watch.lock();
        assert!(shared.session.ready());
        for code in 0..EVENT_HISTORY + 1 {
            shared.session.event(7, code);
        }
        shared.session.generation = u64::MAX;
    }
    let binding = ReviewBinding::new(watch.snapshot().unwrap()).unwrap();
    watch.lock().session.event(7, EVENT_HISTORY + 1);
    assert_eq!(watch.recent_events(), (2..EVENT_HISTORY + 2).collect::<Vec<_>>());
    assert_eq!(watch.health(), SessionHealth::Failed(SessionError::GenerationExhausted));
    assert!(watch.snapshot().is_none());
    assert!(!binding.still_valid());
}

#[cfg(windows)]
#[test]
#[ignore = "requires an isolated Windows WTS listener and local window message queue"]
fn kernel_listener_tracks_its_session_and_shuts_down() {
    use crate::{windows_broker_identity::local_owner_evidence, windows_broker_pipe::last_error};
    use std::{thread, time::{Duration, Instant}};
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_WTSSESSION_CHANGE};

    let session = local_owner_evidence().expect("WTS_FIXTURE_OWNER_EVIDENCE").session;
    let started = Instant::now();
    let mut listener = SessionListener::start(session).expect("WTS_FIXTURE_START");
    assert!(started.elapsed() <= native::STARTUP, "WTS_FIXTURE_START_DEADLINE");
    let watch = listener.watch().clone();
    let initial = watch.snapshot().expect("WTS_FIXTURE_READY");
    let generation = initial.generation();
    let binding = ReviewBinding::new(initial).expect("WTS_FIXTURE_INITIAL_BINDING");

    let post = |session: u32, code| {
        let state = watch.lock();
        let window = state.window.expect("WTS_FIXTURE_WINDOW");
        // SAFETY: the listener withdraws this HWND under the same lock before destruction.
        if unsafe { PostMessageW(window as _, WM_WTSSESSION_CHANGE, code, session as isize) } == 0 {
            panic!("WTS_FIXTURE_POST: {}", last_error());
        }
    };
    let wait_for = |expected| {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let current = watch.snapshot().expect("WTS_FIXTURE_READY").generation();
            if current >= expected {
                assert_eq!(current, expected, "WTS_FIXTURE_GENERATION");
                break;
            }
            assert!(Instant::now() < deadline, "WTS_FIXTURE_EVENT_DEADLINE");
            thread::sleep(Duration::from_millis(5));
        }
    };

    post(session, 7);
    wait_for(generation + 1);
    assert!(!binding.still_valid());
    let fresh = ReviewBinding::new(watch.snapshot().unwrap()).unwrap();
    assert!(fresh.still_valid());

    // The second Owner event follows the foreign event through the same window queue.
    post(session.wrapping_add(1), 4);
    post(session, 8);
    wait_for(generation + 2);
    assert_eq!(watch.recent_events(), [7, 8]);
    assert!(!fresh.still_valid());

    let stopping = Instant::now();
    assert_eq!(listener.shutdown(), Ok(()), "WTS_FIXTURE_SHUTDOWN");
    assert!(stopping.elapsed() <= Duration::from_millis(u64::from(native::SHUTDOWN_MS)),
            "WTS_FIXTURE_SHUTDOWN_DEADLINE");
    assert_eq!(watch.health(), SessionHealth::Closed);
    assert!(watch.snapshot().is_none());
}
