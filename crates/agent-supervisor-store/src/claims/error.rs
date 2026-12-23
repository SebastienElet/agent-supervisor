use std::{error::Error, fmt, io};

use agent_supervisor_domain::Timestamp;

use crate::store::{DecisionId, DecisionStatus, StoreError};

use super::{ClaimNumber, ExecutionId};

#[derive(Debug)]
pub enum ClaimError {
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    InvalidCombination {
        reason: &'static str,
    },
    Clock {
        reason: &'static str,
    },
    ClockRegression {
        previous: Timestamp,
        now: Timestamp,
    },
    ClaimNumberOverflow {
        current: u64,
    },
    Io {
        operation: &'static str,
        path: String,
        source: io::Error,
    },
    InvalidJson {
        path: String,
        source: serde_json::Error,
    },
    Store(StoreError),
    AlreadyHandled {
        decision_id: DecisionId,
    },
    LeaseNotFound {
        decision_id: DecisionId,
    },
    LeaseExpired {
        decision_id: DecisionId,
        claim_number: ClaimNumber,
        expires_at: Timestamp,
        now: Timestamp,
    },
    StaleClaimNumber {
        decision_id: DecisionId,
        active: ClaimNumber,
        presented: ClaimNumber,
    },
    ClaimNumberMismatch {
        decision_id: DecisionId,
        active: ClaimNumber,
        presented: ClaimNumber,
    },
    ExecutionMismatch {
        decision_id: DecisionId,
        active: ExecutionId,
        presented: ExecutionId,
    },
    DecisionNotClaimable {
        decision_id: DecisionId,
        status: DecisionStatus,
    },
    LeaseIntegrityMismatch {
        decision_id: DecisionId,
        reason: &'static str,
    },
    HandledRecordConflict {
        decision_id: DecisionId,
    },
    TraceProbeFailed {
        decision_id: DecisionId,
        detail: String,
    },
    InvalidTrace {
        decision_id: DecisionId,
        reason: &'static str,
    },
}

impl From<StoreError> for ClaimError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

impl fmt::Display for ClaimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidField { field, reason } => {
                write!(f, "invalid claim field `{field}`: {reason}")
            }
            Self::InvalidCombination { reason } => {
                write!(f, "invalid claim combination: {reason}")
            }
            Self::Clock { reason } => write!(f, "clock error: {reason}"),
            Self::ClockRegression { previous, now } => write!(
                f,
                "clock regression: current time `{now}` precedes previous timestamp `{previous}`"
            ),
            Self::ClaimNumberOverflow { current } => {
                write!(f, "claim number overflow after {current}")
            }
            Self::Io {
                operation,
                path,
                source,
            } => write!(f, "failed to {operation} `{path}`: {source}"),
            Self::InvalidJson { path, source } => {
                write!(f, "invalid claim JSON in `{path}`: {source}")
            }
            Self::Store(err) => write!(f, "{err}"),
            Self::AlreadyHandled { decision_id } => {
                write!(f, "decision `{decision_id}` is already handled")
            }
            Self::LeaseNotFound { decision_id } => {
                write!(f, "no active lease found for decision `{decision_id}`")
            }
            Self::LeaseExpired {
                decision_id,
                claim_number,
                expires_at,
                now,
            } => write!(
                f,
                "lease #{claim_number} for decision `{decision_id}` expired at `{expires_at}` (now `{now}`)"
            ),
            Self::StaleClaimNumber {
                decision_id,
                active,
                presented,
            } => write!(
                f,
                "stale claim number {presented} for decision `{decision_id}`: active lease is #{active}"
            ),
            Self::ClaimNumberMismatch {
                decision_id,
                active,
                presented,
            } => write!(
                f,
                "claim number mismatch for decision `{decision_id}`: active lease is #{active}, presented #{presented}"
            ),
            Self::ExecutionMismatch {
                decision_id,
                active,
                presented,
            } => write!(
                f,
                "execution mismatch for decision `{decision_id}`: active `{active}`, presented `{presented}`"
            ),
            Self::DecisionNotClaimable {
                decision_id,
                status,
            } => write!(
                f,
                "decision `{decision_id}` in status `{status}` is not claimable"
            ),
            Self::LeaseIntegrityMismatch {
                decision_id,
                reason,
            } => write!(f, "lease integrity mismatch for `{decision_id}`: {reason}"),
            Self::HandledRecordConflict { decision_id } => write!(
                f,
                "conflicting handled record already exists for decision `{decision_id}`"
            ),
            Self::TraceProbeFailed {
                decision_id,
                detail,
            } => write!(
                f,
                "trace probe failed for decision `{decision_id}`: {detail}"
            ),
            Self::InvalidTrace {
                decision_id,
                reason,
            } => write!(
                f,
                "invalid action trace for decision `{decision_id}`: {reason}"
            ),
        }
    }
}

impl Error for ClaimError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidJson { source, .. } => Some(source),
            Self::Store(err) => Some(err),
            Self::InvalidField { .. }
            | Self::InvalidCombination { .. }
            | Self::Clock { .. }
            | Self::ClockRegression { .. }
            | Self::ClaimNumberOverflow { .. }
            | Self::AlreadyHandled { .. }
            | Self::LeaseNotFound { .. }
            | Self::LeaseExpired { .. }
            | Self::StaleClaimNumber { .. }
            | Self::ClaimNumberMismatch { .. }
            | Self::ExecutionMismatch { .. }
            | Self::DecisionNotClaimable { .. }
            | Self::LeaseIntegrityMismatch { .. }
            | Self::HandledRecordConflict { .. }
            | Self::TraceProbeFailed { .. }
            | Self::InvalidTrace { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum GuardedActionError<E> {
    Claim(ClaimError),
    Action(E),
}

impl<E: fmt::Display> fmt::Display for GuardedActionError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claim(err) => write!(f, "claim guard refused action: {err}"),
            Self::Action(err) => write!(f, "{err}"),
        }
    }
}

impl<E: Error + 'static> Error for GuardedActionError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Claim(err) => Some(err),
            Self::Action(err) => Some(err),
        }
    }
}
