use std::{
    collections::{HashSet, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Instant,
};

use serde_json::{Value, json};

use crate::{
    activity::{ActivityStore, ObservationError, Record, ReviewRow},
    broker_runner::{InteractiveLaunch, JobView, LaunchCommand},
    interactive_input::InputEnvelope,
    owner_review::{InputReview, OwnerReview, PendingError, PendingReview, ReviewOutcome, random_review_id},
};

use super::{MAX_SEEN_CALLS, denied};

const RESULT_LIMIT: usize = 128;

#[derive(Default)]
struct Reviews {
    active: Option<ReviewId>,
    results: VecDeque<(ReviewId, Value)>,
    offered_requests: HashSet<String>,
    input_active: Option<String>,
    input_results: VecDeque<(String, Value)>,
    used_input_ids: HashSet<String>,
    closed: bool,
}

#[derive(Clone)]
struct ReviewId {
    pending: String,
    request: String,
    expires_at: Option<Instant>,
}

impl Reviews {
    fn is_active(&self, id: &str) -> bool {
        self.active.as_ref().is_some_and(|active| active.pending == id)
    }

    fn result(&self, id: &str) -> Option<&Value> {
        self.results.iter().find_map(|(known, result)| (known.pending == id).then_some(result))
    }

    fn remember(&mut self, id: ReviewId, result: Value) {
        if self.results.len() == RESULT_LIMIT {
            self.results.pop_front();
        }
        self.results.push_back((id, result));
    }

    fn command_id(&self, id: &str) -> Option<&ReviewId> {
        self.active.iter().chain(self.results.iter().map(|(known, _)| known)).find(|known| known.pending == id)
    }

    fn input_result(&self, id: &str) -> Option<&Value> {
        self.input_results.iter().find_map(|(known, result)| (known == id).then_some(result))
    }
}

#[derive(Default)]
struct Shared {
    reviews: Mutex<Reviews>,
    updated: Condvar,
}

pub(super) struct Dispatcher {
    pub(super) review: Arc<OwnerReview>,
    pub(super) activity: Arc<ActivityStore>,
    shared: Arc<Shared>,
    epoch: Instant,
    #[cfg(test)]
    pub(super) receipt_origin: crate::command_receipts::synthetic::Origin,
}

impl Dispatcher {
    pub(super) fn new(review: OwnerReview) -> Self {
        let activity = review.jobs().lock().map_or_else(|_| {
            let store = Arc::new(ActivityStore::default());
            store.invalidate();
            store
        }, |jobs| jobs.activity());
        Self { review: Arc::new(review), activity, shared: Arc::default(), epoch: Instant::now(),
            #[cfg(test)]
            receipt_origin:Default::default() }
    }

    pub(super) fn retire_reviews(&self) {
        self.review.shutdown_handle().request();
        if let Ok(mut state) = self.shared.reviews.lock() {
            state.closed = true;
            self.shared.updated.notify_all();
        }
    }

    pub(super) fn shutdown(&self) -> Result<(), ()> {
        self.retire_reviews();
        self.review.jobs().lock().map_err(|_| ())?.close().map_err(|_| ())
    }

    pub(super) fn offer(&self, command: LaunchCommand) -> Result<Value, ()> {
        self.offer_with_launch(command, None)
    }

    pub(super) fn offer_with_launch(
        &self, command: LaunchCommand, launch: Option<InteractiveLaunch>,
    ) -> Result<Value, ()> {
        let binding = self.review.offer_binding();
        let mut state = self.shared.reviews.lock().map_err(|_| ())?;
        let store = self.review.pending_store();
        let request_id = command.request_id();
        if state.offered_requests.contains(request_id) {
            // The replay guard retains every created review for the lifetime
            // of this service, even after observation metadata is evicted.
            let Some(pending) = store.recent(|pending| pending.command().request_id() == request_id).map_err(|_| ())? else {
                return Ok(error("PermissionError"));
            };
            if pending.command() != &command {
                return Ok(error("ValueError"));
            }
            return Ok(if let Some(original) = state.command_id(pending.pending_id()) {
                self.offered(&pending, original.expires_at)
            } else {
                error("PermissionError")
            });
        }
        if state.offered_requests.len() >= MAX_SEEN_CALLS {
            return Ok(denied("BrokerCallGuardFull"));
        }
        let pending = match store.create(command) {
            Ok(pending) => pending,
            Err(PendingError::Conflict) => return Ok(error("ValueError")),
            Err(PendingError::Capacity) if launch.is_some() => return Ok(denied("InteractiveReviewCapacity")),
            Err(_) => return Err(()),
        };
        state.offered_requests.insert(pending.command().request_id().to_owned());
        let id = pending.pending_id();
        if state.input_active.as_deref() == Some(id) || state.input_result(id).is_some() {
            store.reject(id).map_err(|_| ())?;
            return Err(());
        }
        // The store has no path back to dispatcher, approval or runner locks.
        self.activity.publish(Record::review(Some(pending.command().request_id()), id, None, "PENDING", Some("PENDING")));
        if !store.is_live(id).map_err(|_| ())? {
            return Ok(error("PermissionError"));
        }
        let Some(binding) = binding.filter(|binding| !state.closed && binding.still_valid()) else {
            store.reject(id).map_err(|_| ())?;
            return Ok(unavailable("OWNER_SESSION_UNAVAILABLE"));
        };
        if state.active.is_some() || state.input_active.is_some() || self.review.dialog_open() {
            store.reject(id).map_err(|_| ())?;
            return Ok(unavailable("REVIEW_BUSY"));
        }

        let review = Arc::clone(&self.review);
        let shared = Arc::clone(&self.shared);
        let activity = Arc::clone(&self.activity);
        let expires_at = launch.as_ref().map(|launch| launch.expires_at);
        let active_id = ReviewId { pending: id.to_owned(), request: pending.command().request_id().to_owned(), expires_at };
        let worker_id = active_id.clone();
        // Injected by the synthetic fixture, never derived from wire fields.
        #[cfg(test)]
        let receipt_origin=self.receipt_origin.clone();
        let worker = thread::Builder::new().name("sora-review-dispatch".into()).spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| project(match launch {
                Some(launch) => review.review_bound_interactive(&worker_id.pending, binding, launch),
                None => review.review_bound(&worker_id.pending,binding,#[cfg(test)] receipt_origin),
            })))
                .unwrap_or_else(|_| json!({"status": "OUTCOME_UNKNOWN", "error": "OwnerConfirmationUnavailable",
                    "stage": "LAUNCH", "reason": "LAUNCH_UNKNOWN", "approval_state": "UNKNOWN",
                    "launch_outcome": "UNKNOWN", "auto_retry": false}));
            let status = result["status"].as_str().map(str::to_owned);
            let session = result["session_id"].as_str().map(str::to_owned);
            if let Ok(mut state) = shared.reviews.lock() {
                state.remember(worker_id.clone(), result);
                state.active = None;
                shared.updated.notify_all();
            }
            let Ok(approvals) = review.pending_store().activity_snapshot() else {
                activity.invalidate();
                return;
            };
            let mut matches = approvals.iter().filter(|(_, pending, _)| pending == &worker_id.pending);
            match (matches.next(), matches.next(), status.as_deref()) {
                (Some((request, _, _)), None, Some(status)) => activity.publish(Record::review(
                    Some(request), &worker_id.pending, session.as_deref(), status, Some(status))),
                _ => activity.invalidate(),
            }
        });
        if worker.is_err() {
            store.reject(id).map_err(|_| ())?;
            return Ok(unavailable("OWNER_REVIEW_FAILED"));
        }
        state.active = Some(active_id);
        Ok(self.offered(&pending, expires_at))
    }

    fn offered(&self, pending: &PendingReview, expiry: Option<Instant>) -> Value {
        json!({"status": "REVIEW", "pending_id": pending.pending_id(),
            "expires_at": expiry.unwrap_or_else(|| pending.expires_at())
                .saturating_duration_since(self.epoch).as_secs_f64()})
    }

    pub(super) fn send_input(&self, input: &InputEnvelope<'_>, view: JobView) -> Result<Value, ()> {
        let Some(binding) = self.review.offer_binding() else { return Ok(denied("DevInputDenied")) };
        // Reconcile with the live process using the supervisor before a window.
        let running = view.probe_input();
        let mut state = self.shared.reviews.lock().map_err(|_| ())?;
        if state.used_input_ids.contains(input.input_id()) {
            return Ok(denied("InputIdConsumed"));
        }
        if state.closed || !binding.still_valid() || !running || !view.input_active() {
            return Ok(denied("DevInputDenied"));
        }
        if state.active.is_some() || state.input_active.is_some() || self.review.dialog_open() {
            return Ok(denied("InputReviewBusy"));
        }
        if state.used_input_ids.len() >= MAX_SEEN_CALLS {
            return Ok(denied("InputAttemptLimit"));
        }
        let pending = random_review_id::<16>().map_err(|_| ())?;
        self.reserve_input_id(&mut state, &pending, input.input_id())?;
        let review = self.review.clone();
        let shared = self.shared.clone();
        let worker_id = pending.clone();
        let session_id = input.session_id().to_owned();
        let input_id = input.input_id().to_owned();
        let line = String::from_utf8(input.bytes().to_vec()).map_err(|_| ())?;
        let worker = thread::Builder::new().name("sora-input-review".into()).spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                review.review_input(worker_id.clone(), session_id, input_id, line, binding, view.clone())
            })).unwrap_or_else(|_| {
                view.stop();
                InputReview::Unknown
            });
            if let Ok(mut state) = shared.reviews.lock() {
                if state.input_results.len() == RESULT_LIMIT {
                    state.input_results.pop_front();
                }
                state.input_results.push_back((worker_id.clone(), input_receipt(&worker_id, Some(result))));
                state.input_active = None;
                shared.updated.notify_all();
            }
        });
        if worker.is_err() {
            return Ok(error("OwnerReviewUnavailable"));
        }
        state.input_active = Some(pending.clone());
        Ok(input_receipt(&pending, None))
    }

    fn reserve_input_id(&self, state: &mut Reviews, pending: &str, input_id: &str) -> Result<(), ()> {
        if state.command_id(pending).is_some() || state.input_result(pending).is_some()
            || self.review.pending_store().recent(|offer| offer.pending_id() == pending).map_err(|_| ())?.is_some()
        {
            return Err(());
        }
        state.used_input_ids.insert(input_id.to_owned());
        Ok(())
    }

    pub(super) fn activity_snapshot(&self) -> Result<Vec<ReviewRow>, ObservationError> {
        let state = self.shared.reviews.lock().map_err(|_| ObservationError::Unavailable)?;
        let mut rows = state.results.iter().map(|(key, result)| {
            let status = result["status"].as_str().ok_or(ObservationError::InvalidMetadata)?;
            Ok((key.pending.clone(), status.to_owned(), result["session_id"].as_str().map(str::to_owned)))
        }).collect::<Result<Vec<_>, ObservationError>>()?;
        if let Some(active) = &state.active {
            if state.result(&active.pending).is_none() {
                rows.push((active.pending.clone(), "PENDING".into(), None));
            }
        }
        Ok(rows)
    }

    pub(super) fn request_id_for(&self, id: &str) -> Option<String> {
        let state = self.shared.reviews.lock().ok()?;
        state.active.iter().chain(state.results.iter().map(|(key, _)| key))
            .find(|key| key.pending == id).map(|key| key.request.clone())
            .or_else(|| self.review.pending_store().recent(|pending| pending.pending_id() == id)
                .ok().flatten().map(|pending| pending.command().request_id().to_owned()))
    }

    pub(super) fn status(&self, id: &str, deadline: Instant) -> Result<Value, ()> {
        if id.len() != 32 {
            return Ok(error("InvalidPendingId"));
        }
        let state = self.shared.reviews.lock().map_err(|_| ())?;
        let (state, _) = self.shared.updated.wait_timeout_while(state,
            deadline.saturating_duration_since(Instant::now()),
            |state| !state.closed && (state.is_active(id) && state.result(id).is_none()
                || state.input_active.as_deref() == Some(id)),
        ).map_err(|_| ())?;
        if let Some(result) = state.result(id).or_else(|| state.input_result(id)) {
            Ok(result.clone())
        } else if state.input_active.as_deref() == Some(id) {
            Ok(input_receipt(id, None))
        } else if state.is_active(id) {
            Ok(json!({"status": "PENDING"}))
        } else {
            Ok(json!({"status": "UNKNOWN"}))
        }
    }
}

fn input_receipt(id: &str, outcome: Option<InputReview>) -> Value {
    let status = match outcome {
        None => "PENDING",
        Some(InputReview::Sent) => "SENT",
        Some(InputReview::Denied) => "DENIED",
        Some(InputReview::Expired | InputReview::Closed) => "TIMED_OUT",
        Some(InputReview::Unknown) => "OUTCOME_UNKNOWN",
    };
    let mut reply = json!({"status":status,"pending_id":id,"stage":"INPUT_GUI","auto_retry":false});
    if let Some(outcome @ (InputReview::Expired | InputReview::Closed)) = outcome {
        reply["reason"] = json!(if matches!(outcome, InputReview::Expired) { "EXPIRED" } else { "CLOSED" });
        reply["approval_state"] = json!("EXPIRED");
        reply["write_outcome"] = json!("NOT_STARTED");
        reply["required_action"] = json!("REPORT_AND_WAIT");
    }
    reply
}

fn project(review: ReviewOutcome) -> Value {
    let diagnostics = review.diagnostics;
    let mut result = json!({"status": review.status, "session_id": review.session.map(|id| id.wire()),
        "stage": diagnostics.stage.as_str(), "reason": diagnostics.reason.as_str(),
        "approval_state": diagnostics.approval_state.as_str(), "launch_outcome": diagnostics.launch_outcome.as_str()});
    if let Some(error @ ("OwnerAuthorizationRequired" | "OwnerConfirmationUnavailable" | "LaunchNotStarted" | "LaunchOutcomeUnknown")) = review.error {
        result["error"] = json!(error);
    }
    if let Some(phase) = review.launch_phase {
        result["launch_phase"] = json!(phase.as_str());
    }
    if review.status == "TIMED_OUT" {
        result["auto_retry"] = json!(review.auto_retry);
        result["required_action"] = json!(review.required_action);
    }
    result
}

fn unavailable(reason: &'static str) -> Value {
    json!({"status": "ERROR", "error": "OwnerReviewUnavailable", "reason": reason,
        "launch_outcome": "NOT_STARTED", "auto_retry": false})
}

pub(super) fn error(error: &'static str) -> Value {
    json!({"status": "ERROR", "error": error})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        broker_runner::tests::review_test_manager,
        broker_server::SessionWatch,
        owner_review::{DialogDecision, DialogError, DialogInput, OwnerDialog, PendingReviews},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn review_results_evict_oldest_at_128() {
        let mut state = Reviews::default();
        for n in 0..129 {
            state.remember(ReviewId { pending: n.to_string(), request: format!("{n:032x}"), expires_at: None }, json!(n));
        }
        assert_eq!(state.results.len(), 128);
        assert_eq!(state.result("0"), None);
        assert_eq!(state.result("1"), Some(&json!(1)));
        assert_eq!(state.result("128"), Some(&json!(128)));
    }

    #[test]
    fn input_pending_id_cannot_shadow_retained_command_result_after_pending_eviction() {
        struct NeverShow;
        impl OwnerDialog for NeverShow {
            fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
                panic!("the collision must not start a dialog");
            }
        }
        let command = |sequence: usize| LaunchCommand::new(
            r"C:\Synthetic\Tool.exe".into(), vec!["synthetic".into()], r"C:\Synthetic".into(),
            5.0, 2048, format!("{sequence:032x}"),
        ).unwrap();
        let (jobs, _) = review_test_manager(None, None);
        let store = Arc::new(PendingReviews::default());
        let dispatcher = Dispatcher::new(OwnerReview::for_test(store.clone(), jobs,
            SessionWatch::ready_for_test(7), NeverShow));
        let original = store.create(command(0)).unwrap();
        let pending = original.pending_id();
        let request = original.command().request_id();
        store.reject(pending).unwrap();
        let result = json!({"status": "DENIED", "request_id": request});
        dispatcher.shared.reviews.lock().unwrap().remember(ReviewId {
            pending: pending.to_owned(), request: request.to_owned(), expires_at: None,
        }, result.clone());
        assert!(store.recent(|offer| offer.pending_id() == pending).unwrap().is_some());

        for sequence in 1..=1024 {
            let other = store.create(command(sequence)).unwrap();
            store.reject(other.pending_id()).unwrap();
        }
        assert!(store.recent(|offer| offer.pending_id() == pending).unwrap().is_none());
        let input_id = "f".repeat(32);
        {
            let mut state = dispatcher.shared.reviews.lock().unwrap();
            assert_eq!(dispatcher.reserve_input_id(&mut state, pending, &input_id), Err(()));
            assert!(!state.used_input_ids.contains(&input_id));
            assert!(state.input_active.is_none() && state.input_result(pending).is_none());
        }
        assert_eq!(dispatcher.request_id_for(pending).as_deref(), Some(request));
        assert_eq!(dispatcher.status(pending, Instant::now()).unwrap(), result);
    }

    #[test]
    fn an_evicted_request_never_creates_another_review() {
        struct Deny(Arc<AtomicUsize>);
        impl OwnerDialog for Deny {
            fn show(&self, _: DialogInput<'_>, _: &mut (dyn FnMut() -> bool + Send)) -> Result<DialogDecision, DialogError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(DialogDecision::Deny)
            }
        }
        let command = |id: usize, arg: &str| LaunchCommand::new(
            r"C:\Synthetic\Tool.exe".into(), vec![arg.to_owned()], r"C:\Synthetic".into(),
            5.0, 2048, format!("{id:032x}"),
        ).unwrap();
        let (jobs, probe) = review_test_manager(None, None);
        let shown = Arc::new(AtomicUsize::new(0));
        let store = Arc::new(PendingReviews::default());
        let watch = SessionWatch::ready_for_test(7);
        let dispatcher = Dispatcher::new(OwnerReview::for_test(store.clone(), jobs, watch, Deny(shown.clone())));
        let first = dispatcher.offer(command(0, "original")).unwrap();
        let id = first["pending_id"].as_str().unwrap();
        assert_eq!(dispatcher.status(id, Instant::now() + Duration::from_secs(5)).unwrap()["status"], "DENIED");
        assert_eq!(dispatcher.offer(command(0, "original")).unwrap(), first);
        assert_eq!(dispatcher.offer(command(0, "different")).unwrap(), error("ValueError"));

        {
            let mut state = dispatcher.shared.reviews.lock().unwrap();
            for n in 1..=RESULT_LIMIT {
                state.remember(ReviewId { pending: n.to_string(), request: format!("{n:032x}"), expires_at: None }, json!(n));
            }
        }
        assert_eq!(dispatcher.status(id, Instant::now()).unwrap()["status"], "UNKNOWN");
        assert_eq!(dispatcher.offer(command(0, "original")).unwrap(), error("PermissionError"));
        for n in 1..=1024 {
            let pending = store.create(command(n, "synthetic B5 retention")).unwrap();
            store.reject(pending.pending_id()).unwrap();
        }
        let original = "0".repeat(32);
        let find = || store.recent(|pending| pending.command().request_id() == original).unwrap();
        assert!(find().is_none());
        assert_eq!(dispatcher.offer(command(0, "original")).unwrap(), error("PermissionError"));
        assert!(find().is_none());
        assert_eq!(shown.load(Ordering::Relaxed), 1);
        assert_eq!(probe.spawn_count(), 0);
    }
}
