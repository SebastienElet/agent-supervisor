mod lease;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{NonEmptyText, Timestamp};

use super::{LifecycleError, observation::UnknownReason};

pub use lease::{FencingToken, IdempotencyKey, OwnershipLease};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentionKind {
    StartSession,
    ResumeSession,
    CleanupWorkspace,
}

impl IntentionKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StartSession => "start_session",
            Self::ResumeSession => "resume_session",
            Self::CleanupWorkspace => "cleanup_workspace",
        }
    }
}

impl fmt::Display for IntentionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntentionState {
    Pending {
        created_at: Timestamp,
    },
    Dispatched {
        dispatched_at: Timestamp,
    },
    Uncertain {
        uncertain_since: Timestamp,
        reason: NonEmptyText,
    },
    Confirmed {
        confirmed_at: Timestamp,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProbeOutcome {
    EffectObserved,
    EffectConfirmedAbsent,
    StillUnknown { reason: UnknownReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeResolution {
    Confirmed,
    ClearedForReemission,
    RemainsUncertain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveIntention {
    idempotency_key: IdempotencyKey,
    kind: IntentionKind,
    lease: OwnershipLease,
    state: IntentionState,
}

impl ActiveIntention {
    #[must_use]
    pub const fn new_pending(
        idempotency_key: IdempotencyKey,
        kind: IntentionKind,
        lease: OwnershipLease,
        created_at: Timestamp,
    ) -> Self {
        Self {
            idempotency_key,
            kind,
            lease,
            state: IntentionState::Pending { created_at },
        }
    }

    #[must_use]
    pub const fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }

    #[must_use]
    pub const fn kind(&self) -> IntentionKind {
        self.kind
    }

    #[must_use]
    pub const fn lease(&self) -> &OwnershipLease {
        &self.lease
    }

    #[must_use]
    pub const fn fencing_token(&self) -> FencingToken {
        self.lease.fencing_token()
    }

    #[must_use]
    pub const fn state(&self) -> &IntentionState {
        &self.state
    }

    #[must_use]
    pub(in crate::lifecycle) const fn requires_probe(&self) -> bool {
        matches!(self.state, IntentionState::Uncertain { .. })
    }

    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        !matches!(self.state, IntentionState::Confirmed { .. })
    }

    #[must_use]
    pub(in crate::lifecycle) const fn is_confirmed(&self) -> bool {
        matches!(self.state, IntentionState::Confirmed { .. })
    }

    /// Transitions a `Pending` intention to `Dispatched` for the active lease holder.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` does not match the lease or the intention is not
    /// `Pending`.
    pub(in crate::lifecycle) fn mark_dispatched(
        &mut self,
        token: FencingToken,
        dispatched_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Pending { .. } => {
                self.state = IntentionState::Dispatched { dispatched_at };
                Ok(())
            }
            IntentionState::Dispatched { .. }
            | IntentionState::Uncertain { .. }
            | IntentionState::Confirmed { .. } => Err(LifecycleError::InvalidIntentionTransition {
                reason: "only a pending intention can transition to dispatched",
            }),
        }
    }

    /// Marks an in-flight intention as `Uncertain`, requiring a probe before any re-emission.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` is stale or the intention is already `Confirmed`.
    pub(in crate::lifecycle) fn mark_uncertain(
        &mut self,
        token: FencingToken,
        uncertain_since: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Pending { .. }
            | IntentionState::Dispatched { .. }
            | IntentionState::Uncertain { .. } => {
                self.state = IntentionState::Uncertain {
                    uncertain_since,
                    reason,
                };
                Ok(())
            }
            IntentionState::Confirmed { .. } => Err(LifecycleError::InvalidIntentionTransition {
                reason: "confirmed intention cannot become uncertain",
            }),
        }
    }

    /// Confirms a `Dispatched` intention. An `Uncertain` intention must be resolved via
    /// [`Self::resolve_probe`].
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` is stale or the intention is not `Dispatched`.
    pub fn confirm(
        &mut self,
        token: FencingToken,
        confirmed_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Dispatched { .. } => {
                self.state = IntentionState::Confirmed { confirmed_at };
                Ok(())
            }
            IntentionState::Uncertain { .. } => {
                Err(LifecycleError::ProbeRequiredBeforeReemission {
                    key: self.idempotency_key.clone(),
                })
            }
            IntentionState::Pending { .. } | IntentionState::Confirmed { .. } => {
                Err(LifecycleError::InvalidIntentionTransition {
                    reason: "only a dispatched intention can be confirmed directly",
                })
            }
        }
    }

    /// Resolves an `Uncertain` intention using an explicit external probe outcome.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` is stale or the intention is not `Uncertain`.
    pub fn resolve_probe(
        &mut self,
        token: FencingToken,
        outcome: &ProbeOutcome,
        probed_at: Timestamp,
    ) -> Result<ProbeResolution, LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Uncertain { .. } => match outcome {
                ProbeOutcome::EffectObserved => {
                    self.state = IntentionState::Confirmed {
                        confirmed_at: probed_at,
                    };
                    Ok(ProbeResolution::Confirmed)
                }
                ProbeOutcome::EffectConfirmedAbsent => Ok(ProbeResolution::ClearedForReemission),
                ProbeOutcome::StillUnknown { .. } => Ok(ProbeResolution::RemainsUncertain),
            },
            IntentionState::Pending { .. }
            | IntentionState::Dispatched { .. }
            | IntentionState::Confirmed { .. } => Err(LifecycleError::InvalidIntentionTransition {
                reason: "probe resolution applies only to an uncertain intention",
            }),
        }
    }

    const fn verify_token(&self, token: FencingToken) -> Result<(), LifecycleError> {
        if self.lease.accepts_token(token) {
            Ok(())
        } else {
            Err(LifecycleError::StaleFencingToken {
                expected: self.lease.fencing_token(),
                received: token,
            })
        }
    }
}
