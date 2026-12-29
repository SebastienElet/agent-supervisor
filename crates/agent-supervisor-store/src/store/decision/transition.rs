use std::num::NonZeroU64;

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use serde::{Deserialize, Serialize};

use super::DecisionStatus;
use crate::store::StoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawDecisionTransition")]
pub struct DecisionTransition {
    from: DecisionStatus,
    to: DecisionStatus,
    at: Timestamp,
    claim_number: Option<NonZeroU64>,
    reason: Option<NonEmptyText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecisionTransition {
    from: DecisionStatus,
    to: DecisionStatus,
    at: Timestamp,
    claim_number: Option<NonZeroU64>,
    reason: Option<NonEmptyText>,
}

impl DecisionTransition {
    /// Creates a validated decision state transition entry.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the transition edge is disallowed or its metadata conflicts with
    /// the target state.
    pub fn new(
        from: DecisionStatus,
        to: DecisionStatus,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        reason: Option<NonEmptyText>,
    ) -> Result<Self, StoreError> {
        if !from.can_transition_to(to) {
            return Err(StoreError::InvalidTransition {
                from: from.as_str(),
                to: to.as_str(),
            });
        }
        match to {
            DecisionStatus::Claimed => {
                if claim_number.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `claimed` requires claim_number",
                    });
                }
            }
            DecisionStatus::Pending => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `pending` must not carry claim_number",
                    });
                }
                if reason.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "requeue transition to `pending` requires a reason",
                    });
                }
            }
            DecisionStatus::Sent => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `sent` must not carry claim_number",
                    });
                }
            }
            DecisionStatus::Handled => {}
            DecisionStatus::AwaitingHuman | DecisionStatus::Obsolete => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to waiting or obsolete must not carry claim_number",
                    });
                }
                if reason.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to waiting or obsolete requires a reason",
                    });
                }
            }
        }
        Ok(Self {
            from,
            to,
            at,
            claim_number,
            reason,
        })
    }

    #[must_use]
    pub const fn from(&self) -> DecisionStatus {
        self.from
    }

    #[must_use]
    pub const fn to(&self) -> DecisionStatus {
        self.to
    }

    #[must_use]
    pub const fn at(&self) -> &Timestamp {
        &self.at
    }

    #[must_use]
    pub const fn claim_number(&self) -> Option<NonZeroU64> {
        self.claim_number
    }

    #[must_use]
    pub const fn reason(&self) -> Option<&NonEmptyText> {
        self.reason.as_ref()
    }
}

impl TryFrom<RawDecisionTransition> for DecisionTransition {
    type Error = StoreError;

    fn try_from(raw: RawDecisionTransition) -> Result<Self, Self::Error> {
        Self::new(raw.from, raw.to, raw.at, raw.claim_number, raw.reason)
    }
}
