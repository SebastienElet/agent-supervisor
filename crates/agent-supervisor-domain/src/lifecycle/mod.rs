mod aggregate;
mod command;
mod dimensions;
mod identity;
mod intention;
mod observation;
mod reconcile;
mod session;
mod snapshot;

#[cfg(test)]
mod intention_invariants_tests;
#[cfg(test)]
mod invariants_tests;
#[cfg(test)]
mod observation_invariants_tests;
#[cfg(test)]
mod reference_path_tests;
#[cfg(test)]
mod regressions_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests_batch;
#[cfg(test)]
mod tests_escalation;

use std::{error::Error, fmt};

use crate::ValidationError;

pub use aggregate::WorkItemLifecycle;
pub use command::{
    BatchBudget, BatchWorkItem, NoOpReason, SuspendReason, WorkItemCommand, WorkItemOutcome,
};
pub use dimensions::{
    EscalationQuestion, EscalationReason, EscalationResolution, HumanEscalation, ObsolescenceProof,
    PublishedPullRequest, PullRequestLifecycle,
};
pub use identity::{Repository, TicketIdentity, WorkItemEpoch, WorkItemId};
pub use intention::{
    ActiveIntention, FencingToken, IdempotencyKey, IntentionKind, IntentionState, OwnershipLease,
    ProbeOutcome, ProbeResolution,
};
pub use observation::{Observation, ObservationCoverage, ObservationDimension, UnknownReason};
pub use reconcile::{reconcile, reconcile_batch};
pub use session::SessionLifecycle;
pub use snapshot::{
    EpochPullRequest, ObservedCheckout, ObservedPullRequest, ObservedPullRequestState,
    ObservedSession, ObservedTicket, ReconcileContext, WorkItemObservations,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleError {
    Validation(ValidationError),
    RepositoryMismatch {
        expected: Repository,
        observed: Repository,
    },
    EpochMismatch {
        expected: WorkItemEpoch,
        observed: WorkItemEpoch,
    },
    IntentionAlreadyInFlight {
        key: IdempotencyKey,
    },
    ProbeRequiredBeforeReemission {
        key: IdempotencyKey,
    },
    NoActiveIntention,
    StaleFencingToken {
        expected: FencingToken,
        received: FencingToken,
    },
    InvalidIntentionTransition {
        reason: &'static str,
    },
    NoEscalationPending,
    CompletionConfirmationMismatch,
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(err) => err.fmt(f),
            Self::RepositoryMismatch { expected, observed } => write!(
                f,
                "repository identity mismatch: expected `{expected}`, observed `{observed}`"
            ),
            Self::EpochMismatch { expected, observed } => write!(
                f,
                "work-item epoch mismatch: expected `{expected}`, observed `{observed}`"
            ),
            Self::IntentionAlreadyInFlight { key } => {
                write!(f, "intention `{key}` is already active for this work item")
            }
            Self::ProbeRequiredBeforeReemission { key } => write!(
                f,
                "uncertain intention `{key}` requires an external probe before re-emission"
            ),
            Self::NoActiveIntention => f.write_str("no active intention for this work item"),
            Self::StaleFencingToken { expected, received } => write!(
                f,
                "stale fencing token `{received}`: expected strictly newer or matching `{expected}`"
            ),
            Self::InvalidIntentionTransition { reason } => {
                write!(f, "invalid intention transition: {reason}")
            }
            Self::NoEscalationPending => f.write_str("no human escalation is pending"),
            Self::CompletionConfirmationMismatch => {
                f.write_str("session completion confirmation does not match pending turn")
            }
        }
    }
}

impl Error for LifecycleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(err) => Some(err),
            Self::RepositoryMismatch { .. }
            | Self::EpochMismatch { .. }
            | Self::IntentionAlreadyInFlight { .. }
            | Self::ProbeRequiredBeforeReemission { .. }
            | Self::NoActiveIntention
            | Self::StaleFencingToken { .. }
            | Self::InvalidIntentionTransition { .. }
            | Self::NoEscalationPending
            | Self::CompletionConfirmationMismatch => None,
        }
    }
}

impl From<ValidationError> for LifecycleError {
    fn from(value: ValidationError) -> Self {
        Self::Validation(value)
    }
}
