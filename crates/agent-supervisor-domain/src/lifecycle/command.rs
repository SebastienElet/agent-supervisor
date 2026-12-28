use serde::{Deserialize, Serialize};

use crate::{HerdrId, NonEmptyText, Timestamp};

use super::{
    LifecycleError,
    aggregate::WorkItemLifecycle,
    dimensions::{EscalationQuestion, EscalationReason, ObsolescenceProof},
    identity::{Repository, WorkItemEpoch, WorkItemId},
    intention::{FencingToken, IdempotencyKey, IntentionKind},
    observation::{ObservationDimension, UnknownReason},
    snapshot::WorkItemObservations,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SuspendReason {
    UnknownObservation {
        dimension: ObservationDimension,
        reason: UnknownReason,
    },
    PartialRetainedObservation {
        dimension: ObservationDimension,
        observed_at: Timestamp,
        scope: NonEmptyText,
    },
    RepositoryIdentityMismatch {
        expected: Repository,
        observed: Repository,
    },
    FutureEpochObserved {
        current: WorkItemEpoch,
        observed: WorkItemEpoch,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NoOpReason {
    IntentionInFlight { idempotency_key: IdempotencyKey },
    SessionActive,
    AwaitingCompletionConfirmation,
    PullRequestAlreadyPublished,
    PullRequestTerminalInEpoch,
    UnpublishedWorkPresent,
    TicketNotEligible,
    SessionAlreadyFinished,
    CapacityExhausted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkItemCommand {
    Suspend {
        reason: SuspendReason,
    },
    NoOp {
        reason: NoOpReason,
    },
    AwaitHuman {
        reason: EscalationReason,
        question: EscalationQuestion,
    },
    EscalateToHuman {
        reason: EscalationReason,
        question: EscalationQuestion,
    },
    ResolveObsoleteEscalation {
        proof: ObsolescenceProof,
    },
    ProbeUncertainIntention {
        idempotency_key: IdempotencyKey,
        kind: IntentionKind,
        fencing_token: FencingToken,
    },
    DispatchPendingIntention {
        idempotency_key: IdempotencyKey,
        kind: IntentionKind,
        fencing_token: FencingToken,
    },
    ConfirmSessionCompletion {
        terminal_id: HerdrId,
        completion_seq: u64,
    },
    StartSession,
    ResumeSession,
    CleanupWorkspace {
        terminal_id: HerdrId,
    },
}

impl WorkItemCommand {
    #[must_use]
    pub const fn has_external_effect(&self) -> bool {
        match self {
            Self::DispatchPendingIntention { .. }
            | Self::StartSession
            | Self::ResumeSession
            | Self::CleanupWorkspace { .. } => true,
            Self::Suspend { .. }
            | Self::NoOp { .. }
            | Self::AwaitHuman { .. }
            | Self::EscalateToHuman { .. }
            | Self::ResolveObsoleteEscalation { .. }
            | Self::ProbeUncertainIntention { .. }
            | Self::ConfirmSessionCompletion { .. } => false,
        }
    }

    #[must_use]
    pub const fn consumes_start_budget(&self) -> bool {
        match self {
            Self::StartSession
            | Self::ResumeSession
            | Self::DispatchPendingIntention {
                kind: IntentionKind::StartSession | IntentionKind::ResumeSession,
                ..
            } => true,
            Self::DispatchPendingIntention {
                kind: IntentionKind::CleanupWorkspace,
                ..
            }
            | Self::Suspend { .. }
            | Self::NoOp { .. }
            | Self::AwaitHuman { .. }
            | Self::EscalateToHuman { .. }
            | Self::ResolveObsoleteEscalation { .. }
            | Self::ProbeUncertainIntention { .. }
            | Self::ConfirmSessionCompletion { .. }
            | Self::CleanupWorkspace { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_suspended(&self) -> bool {
        matches!(self, Self::Suspend { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchBudget {
    pub active_limit: usize,
    pub new_starts_per_pass: usize,
    pub now: Timestamp,
    pub completion_confirm_secs: u64,
}

#[derive(Debug)]
pub struct BatchWorkItem<'a> {
    pub lifecycle: &'a WorkItemLifecycle,
    pub observations: Result<&'a WorkItemObservations, LifecycleError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkItemOutcome {
    Reconciled {
        work_item_id: WorkItemId,
        command: WorkItemCommand,
    },
    Failed {
        work_item_id: WorkItemId,
        error: LifecycleError,
    },
}
