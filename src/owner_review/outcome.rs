use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::broker_runner::{LaunchPhase, SessionId, StartOutcome};

macro_rules! vocabulary {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
    };
}

vocabulary!(ReviewStage {
    OwnerCheck => "OWNER_CHECK", Consume => "CONSUME", Monitor => "MONITOR",
    SecondGui => "SECOND_GUI", Revalidate => "REVALIDATE", Launch => "LAUNCH", FirstGui => "FIRST_GUI",
});
vocabulary!(ReviewReason {
    AuthorizationFailed => "AUTHORIZATION_FAILED", ConfirmationUnavailable => "CONFIRMATION_UNAVAILABLE",
    Denied => "DENIED", Approved => "APPROVED", Expired => "EXPIRED", Closed => "CLOSED",
    LaunchNotStarted => "LAUNCH_NOT_STARTED", LaunchUnknown => "LAUNCH_UNKNOWN", LaunchAccepted => "LAUNCH_ACCEPTED",
});
vocabulary!(ApprovalState {
    NotConsumed => "NOT_CONSUMED", Consumed => "CONSUMED", SecondApproved => "SECOND_APPROVED",
    Rejected => "REJECTED", Expired => "EXPIRED", Unknown => "UNKNOWN",
});
vocabulary!(LaunchState { NotStarted => "NOT_STARTED", Unknown => "UNKNOWN", Started => "STARTED" });

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewDiagnostics {
    pub stage: ReviewStage,
    pub reason: ReviewReason,
    pub approval_state: ApprovalState,
    pub launch_outcome: LaunchState,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ReviewOutcome {
    pub status: &'static str,
    pub error: Option<&'static str>,
    pub diagnostics: ReviewDiagnostics,
    pub auto_retry: bool,
    pub required_action: Option<&'static str>,
    pub decision: Option<&'static str>,
    pub request_id: Option<String>,
    pub session: Option<SessionId>,
    pub reused_session: bool,
    pub launch_phase: Option<LaunchPhase>,
}

impl ReviewOutcome {
    fn new(
        status: &'static str, error: Option<&'static str>, stage: ReviewStage, reason: ReviewReason,
        approval_state: ApprovalState, launch_outcome: LaunchState,
    ) -> Self {
        Self {
            status, error,
            diagnostics: ReviewDiagnostics { stage, reason, approval_state, launch_outcome },
            auto_retry: false, required_action: None, decision: None, request_id: None,
            session: None, reused_session: false, launch_phase: None,
        }
    }

    pub(super) fn unavailable() -> Self {
        Self::new("ERROR", Some("OwnerConfirmationUnavailable"), ReviewStage::FirstGui,
            ReviewReason::ConfirmationUnavailable, ApprovalState::NotConsumed, LaunchState::NotStarted)
    }

    pub(super) fn unconfirmed() -> Self {
        Self::new("OUTCOME_UNKNOWN", Some("OwnerConfirmationUnavailable"), ReviewStage::Launch,
            ReviewReason::LaunchUnknown, ApprovalState::Unknown, LaunchState::Unknown)
    }

    pub(super) fn authorization_failed() -> Self {
        Self::new("ERROR", Some("OwnerAuthorizationRequired"), ReviewStage::Revalidate,
            ReviewReason::AuthorizationFailed, ApprovalState::Consumed, LaunchState::NotStarted)
    }

    pub(super) fn timed_out(reason: ReviewReason) -> Self {
        let mut outcome = Self::new("TIMED_OUT", None, ReviewStage::FirstGui, reason,
            ApprovalState::Expired, LaunchState::NotStarted);
        outcome.required_action = Some("REPORT_AND_WAIT");
        outcome
    }

    pub(super) fn denied() -> Self {
        Self::new("DENIED", None, ReviewStage::FirstGui, ReviewReason::Denied,
            ApprovalState::Rejected, LaunchState::NotStarted)
    }

    pub(super) fn start(request_id: String, start: impl FnOnce() -> StartOutcome) -> Self {
        let mut outcome = match catch_unwind(AssertUnwindSafe(start)) {
            Ok(start) => Self::from_start(start),
            Err(_) => Self::unknown_launch(None),
        };
        outcome.request_id = Some(request_id);
        outcome
    }

    pub(super) fn from_start(start: StartOutcome) -> Self {
        match start {
            StartOutcome::Running { session, reused_session } => {
                let mut outcome = Self::launch("RUNNING", None, LaunchState::Started);
                outcome.decision = Some("REVIEW");
                outcome.session = Some(session);
                outcome.reused_session = reused_session;
                outcome
            }
            StartOutcome::Refused { status, error } => Self::refusal(status, error),
            StartOutcome::LaunchNotStarted { phase, .. } => {
                let mut outcome = Self::launch("ERROR", Some("LaunchNotStarted"), LaunchState::NotStarted);
                outcome.launch_phase = Some(phase);
                outcome
            }
            StartOutcome::LaunchOutcomeUnknown { phase, .. } => Self::unknown_launch(Some(phase)),
        }
    }

    fn refusal(status: &'static str, error: &'static str) -> Self {
        let state = match (status, error) {
            ("BUSY", "SessionCapacity" | "ConcurrencyLimit")
            | ("DENY_REPLAY_GUARD_FULL", "ProtectedBrokerLedgerRequired")
            | ("DENY_DUPLICATE_CONFLICT", "RequestIdConflict")
            | ("DENY_REVIEW_RETIRED", "ReviewRetired")
            | ("ERROR", "JobManagerClosed") => LaunchState::NotStarted,
            ("DENY_DUPLICATE_UNKNOWN", "LaunchOutcomeUnknown" | "PossibleDuplicateLaunchOutcomeUnknown"
                | "RequestIdUsedInThisRun" | "RequestIdUsedInEarlierRun")
            | ("DENY_DUPLICATE_EXPIRED", "RequestIdRetired")
            | ("UNKNOWN" | "OUTCOME_UNKNOWN", "LaunchOutcomeUnknown") => LaunchState::Unknown,
            _ => return Self::unknown_launch(None),
        };
        let mut outcome = Self::launch(status, Some(error), state);
        outcome.decision = Some("REVIEW");
        outcome
    }

    fn unknown_launch(phase: Option<LaunchPhase>) -> Self {
        let mut outcome = Self::launch("OUTCOME_UNKNOWN", Some("LaunchOutcomeUnknown"), LaunchState::Unknown);
        outcome.launch_phase = phase;
        outcome
    }

    fn launch(status: &'static str, error: Option<&'static str>, state: LaunchState) -> Self {
        let reason = match state {
            LaunchState::NotStarted => ReviewReason::LaunchNotStarted,
            LaunchState::Unknown => ReviewReason::LaunchUnknown,
            LaunchState::Started => ReviewReason::LaunchAccepted,
        };
        Self::new(status, error, ReviewStage::Launch, reason, ApprovalState::Consumed, state)
    }
}
