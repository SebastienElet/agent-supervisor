mod human;
mod route;
mod transitions;

pub use human::HumanDecisionContext;
pub use route::PersistedWebhookRoute;

use super::{
    DecisionId, DecisionKind, DecisionStatus, DecisionTransition, DeliveryChannel, StoreError,
};
use agent_supervisor_domain::{EventId, NonEmptyText, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::num::NonZeroU64;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionRecordInput {
    pub id: DecisionId,
    pub kind: DecisionKind,
    pub event_ids: Vec<EventId>,
    pub summary: NonEmptyText,
    #[serde(default)]
    pub human_context: Option<HumanDecisionContext>,
    #[serde(default)]
    pub origin_context: Option<NonEmptyText>,
    pub status: DecisionStatus,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub last_claim_number: Option<NonZeroU64>,
    #[serde(default)]
    pub delivery_channel: Option<DeliveryChannel>,
    #[serde(default)]
    pub webhook_route: Option<PersistedWebhookRoute>,
    #[serde(default)]
    pub direct_submission_unverified: bool,
    pub transitions: Vec<DecisionTransition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DecisionRecordInput")]
pub struct DecisionRecord {
    id: DecisionId,
    kind: DecisionKind,
    event_ids: Vec<EventId>,
    summary: NonEmptyText,
    #[serde(skip_serializing_if = "Option::is_none")]
    human_context: Option<HumanDecisionContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin_context: Option<NonEmptyText>,
    status: DecisionStatus,
    created_at: Timestamp,
    updated_at: Timestamp,
    last_claim_number: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_channel: Option<DeliveryChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    webhook_route: Option<PersistedWebhookRoute>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    direct_submission_unverified: bool,
    transitions: Vec<DecisionTransition>,
}

impl DecisionRecord {
    /// Creates a new decision in the initial `pending` state.
    ///
    /// # Errors
    /// Returns [`StoreError`] if `event_ids` is empty or contains duplicates.
    pub fn new_pending(
        id: DecisionId,
        kind: DecisionKind,
        event_ids: Vec<EventId>,
        summary: NonEmptyText,
        created_at: Timestamp,
    ) -> Result<Self, StoreError> {
        Self::from_input(DecisionRecordInput {
            id,
            kind,
            event_ids,
            summary,
            human_context: None,
            origin_context: None,
            status: DecisionStatus::Pending,
            created_at: created_at.clone(),
            updated_at: created_at,
            last_claim_number: None,
            delivery_channel: None,
            webhook_route: None,
            direct_submission_unverified: false,
            transitions: Vec::new(),
        })
    }

    /// Validates and constructs a [`DecisionRecord`] from raw fields.
    ///
    /// # Errors
    /// Returns [`StoreError`] if event IDs, timestamps, claim numbers, or the transition chain are
    /// inconsistent.
    fn from_input(input: DecisionRecordInput) -> Result<Self, StoreError> {
        if input.event_ids.is_empty() {
            return Err(StoreError::InvalidCombination {
                reason: "decision must reference at least one event_id",
            });
        }
        let mut seen_events = BTreeSet::new();
        for event_id in &input.event_ids {
            if !seen_events.insert(event_id) {
                return Err(StoreError::InvalidCombination {
                    reason: "decision event_ids must be unique",
                });
            }
        }
        if input.updated_at < input.created_at {
            return Err(StoreError::InvalidCombination {
                reason: "decision updated_at must be >= created_at",
            });
        }

        let mut current_status = DecisionStatus::Pending;
        let mut sent = false;
        let mut last_ts = &input.created_at;
        let mut highest_claim: Option<NonZeroU64> = None;

        for transition in &input.transitions {
            if transition.from() != current_status {
                return Err(StoreError::InvalidCombination {
                    reason: "decision transition chain is not contiguous from `pending`",
                });
            }
            if transition.at() < last_ts {
                return Err(StoreError::InvalidCombination {
                    reason: "decision transition timestamps must be non-decreasing",
                });
            }
            transitions::validate_handled_transition(current_status, transition.to(), sent)?;
            sent |= transition.to() == DecisionStatus::Sent;
            highest_claim = transitions::advance_claim_number(
                transition.to(),
                highest_claim,
                transition.claim_number(),
            )?;
            current_status = transition.to();
            last_ts = transition.at();
        }

        if current_status != input.status {
            return Err(StoreError::InvalidCombination {
                reason: "decision status does not match its transition history",
            });
        }
        if last_ts != &input.updated_at {
            return Err(StoreError::InvalidCombination {
                reason: "decision updated_at must equal its latest transition timestamp (or created_at)",
            });
        }
        if highest_claim != input.last_claim_number {
            return Err(StoreError::InvalidCombination {
                reason: "decision last_claim_number does not match its transition history",
            });
        }
        route::validate_delivery_metadata(&input, sent)?;

        Ok(Self {
            id: input.id,
            kind: input.kind,
            event_ids: input.event_ids,
            summary: input.summary,
            human_context: input.human_context,
            origin_context: input.origin_context,
            status: input.status,
            created_at: input.created_at,
            updated_at: input.updated_at,
            last_claim_number: input.last_claim_number,
            delivery_channel: input.delivery_channel,
            webhook_route: input.webhook_route,
            direct_submission_unverified: input.direct_submission_unverified,
            transitions: input.transitions,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &DecisionId {
        &self.id
    }

    #[must_use]
    pub const fn kind(&self) -> &DecisionKind {
        &self.kind
    }

    #[must_use]
    pub fn event_ids(&self) -> &[EventId] {
        &self.event_ids
    }

    #[must_use]
    pub const fn summary(&self) -> &NonEmptyText {
        &self.summary
    }

    #[must_use]
    pub const fn status(&self) -> DecisionStatus {
        self.status
    }

    #[must_use]
    pub const fn created_at(&self) -> &Timestamp {
        &self.created_at
    }

    #[must_use]
    pub const fn updated_at(&self) -> &Timestamp {
        &self.updated_at
    }

    #[must_use]
    pub const fn last_claim_number(&self) -> Option<NonZeroU64> {
        self.last_claim_number
    }

    #[must_use]
    pub const fn delivery_channel(&self) -> Option<DeliveryChannel> {
        self.delivery_channel
    }

    #[must_use]
    pub const fn has_unverified_direct_submission(&self) -> bool {
        self.direct_submission_unverified
    }

    #[must_use]
    pub fn transitions(&self) -> &[DecisionTransition] {
        &self.transitions
    }
}

impl TryFrom<DecisionRecordInput> for DecisionRecord {
    type Error = StoreError;

    fn try_from(input: DecisionRecordInput) -> Result<Self, Self::Error> {
        Self::from_input(input)
    }
}
