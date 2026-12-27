mod human;
mod route;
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
pub struct DecisionRecordInput {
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
    pub fn from_input(input: DecisionRecordInput) -> Result<Self, StoreError> {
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
            validate_handled_transition(current_status, transition.to(), sent)?;
            sent |= transition.to() == DecisionStatus::Sent;
            if transition.to() == DecisionStatus::Claimed {
                let Some(claim_number) = transition.claim_number() else {
                    return Err(StoreError::InvalidCombination {
                        reason: "claimed transition must include claim_number",
                    });
                };
                if let Some(prev) = highest_claim
                    && claim_number <= prev
                {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: claim_number.get(),
                    });
                }
                highest_claim = Some(claim_number);
            } else if transition.to() == DecisionStatus::Handled
                && let Some(claim_number) = transition.claim_number()
            {
                if let Some(prev) = highest_claim
                    && claim_number < prev
                {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: claim_number.get(),
                    });
                }
                highest_claim = Some(claim_number);
            }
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

    fn apply_transition(
        &mut self,
        to: DecisionStatus,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        reason: Option<NonEmptyText>,
    ) -> Result<(), StoreError> {
        if at < self.updated_at {
            return Err(StoreError::InvalidCombination {
                reason: "transition timestamp cannot precede decision updated_at",
            });
        }
        validate_handled_transition(
            self.status,
            to,
            self.transitions
                .iter()
                .any(|entry| entry.to() == DecisionStatus::Sent),
        )?;
        let transition =
            DecisionTransition::new(self.status, to, at.clone(), claim_number, reason)?;
        let next_claim = match to {
            DecisionStatus::Claimed => {
                let Some(next) = claim_number else {
                    return Err(StoreError::InvalidCombination {
                        reason: "claimed transition must include claim_number",
                    });
                };
                if let Some(prev) = self.last_claim_number
                    && next <= prev
                {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: next.get(),
                    });
                }
                Some(next)
            }
            DecisionStatus::Handled => match (self.last_claim_number, claim_number) {
                (Some(prev), Some(next)) if next < prev => {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: next.get(),
                    });
                }
                (_, Some(next)) => Some(next),
                (prev, None) => prev,
            },
            DecisionStatus::Pending
            | DecisionStatus::Sent
            | DecisionStatus::AwaitingHuman
            | DecisionStatus::Obsolete => self.last_claim_number,
        };

        self.status = to;
        self.updated_at = at;
        self.last_claim_number = next_claim;
        if to != DecisionStatus::Pending {
            self.direct_submission_unverified = false;
        }
        self.transitions.push(transition);
        Ok(())
    }

    /// Transitions a `pending` decision to `sent`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `pending` or `at` precedes `updated_at`.
    pub fn mark_sent(&mut self, at: Timestamp) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Sent, at, None, None)
    }

    /// Transitions a `pending` decision to `sent` and persists its delivery channel.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `pending`, `at` precedes `updated_at`, or the
    /// channel conflicts with a previously recorded delivery channel.
    pub fn mark_sent_via(
        &mut self,
        at: Timestamp,
        channel: DeliveryChannel,
    ) -> Result<(), StoreError> {
        if self
            .delivery_channel
            .is_some_and(|existing| existing != channel)
            || (channel == DeliveryChannel::Direct && self.webhook_route.is_some())
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision delivery_channel cannot change after delivery",
            });
        }
        self.apply_transition(DecisionStatus::Sent, at, None, None)?;
        self.delivery_channel = Some(channel);
        self.direct_submission_unverified = false;
        Ok(())
    }

    /// Persists an unverified direct submission before sending a prompt to Herdr.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `pending` or already belongs to the webhook
    /// delivery channel.
    pub const fn record_direct_submission(&mut self) -> Result<(), StoreError> {
        if !matches!(self.status, DecisionStatus::Pending) {
            return Err(StoreError::InvalidCombination {
                reason: "unverified direct submission is only valid while `pending`",
            });
        }
        if matches!(self.delivery_channel, Some(DeliveryChannel::Webhook))
            || self.webhook_route.is_some()
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision delivery_channel cannot change after delivery",
            });
        }
        self.delivery_channel = Some(DeliveryChannel::Direct);
        self.direct_submission_unverified = true;
        Ok(())
    }

    /// Clears the unverified flag once a direct submission start is observed.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision belongs to the webhook delivery channel.
    pub const fn verify_direct_submission(&mut self) -> Result<(), StoreError> {
        if matches!(self.delivery_channel, Some(DeliveryChannel::Webhook))
            || self.webhook_route.is_some()
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision delivery_channel cannot change after delivery",
            });
        }
        self.delivery_channel = Some(DeliveryChannel::Direct);
        self.direct_submission_unverified = false;
        Ok(())
    }

    /// Marks a direct workflow decision as completed (`handled`) while persisting its channel.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision belongs to the webhook channel, is terminal, or `at`
    /// precedes `updated_at`.
    pub fn mark_direct_completed(
        &mut self,
        at: Timestamp,
        note: NonEmptyText,
    ) -> Result<(), StoreError> {
        if matches!(self.delivery_channel, Some(DeliveryChannel::Webhook))
            || self.webhook_route.is_some()
        {
            return Err(StoreError::InvalidCombination {
                reason: "webhook decision cannot complete as direct delivery",
            });
        }
        if self.status == DecisionStatus::Pending {
            self.mark_sent_via(at.clone(), DeliveryChannel::Direct)?;
        }
        self.delivery_channel = Some(DeliveryChannel::Direct);
        self.direct_submission_unverified = false;
        self.mark_handled(at, None, Some(note))
    }

    /// Claims a delivered decision, including one awaiting human input.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the transition is invalid, `at` regresses, or `claim_number` does
    /// not strictly increase.
    pub fn mark_claimed(
        &mut self,
        claim_number: NonZeroU64,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Claimed, at, Some(claim_number), None)
    }

    /// Returns a `sent` or `claimed` decision back to `pending` for re-evaluation.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `sent` or `claimed`, or `at` regresses.
    pub fn requeue_pending(
        &mut self,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Pending, at, None, Some(reason))
    }

    /// Marks a delivered decision as `handled`, including one requeued or awaiting human input.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the transition is invalid, `at` regresses, or `claim_number` is
    /// older than the latest recorded claim number.
    pub fn mark_handled(
        &mut self,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        note: Option<NonEmptyText>,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Handled, at, claim_number, note)
    }

    pub(crate) fn await_human(
        &mut self,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        if self.status == DecisionStatus::AwaitingHuman && at >= self.updated_at {
            return Ok(());
        }
        self.apply_transition(DecisionStatus::AwaitingHuman, at, None, Some(reason))
    }

    /// Marks an active decision (`pending`, `sent`, `claimed`, or `awaiting_human`) as `obsolete`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is already terminal or `at` regresses.
    pub fn mark_obsolete(&mut self, at: Timestamp, reason: NonEmptyText) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Obsolete, at, None, Some(reason))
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

fn validate_handled_transition(
    from: DecisionStatus,
    to: DecisionStatus,
    sent: bool,
) -> Result<(), StoreError> {
    if from == DecisionStatus::Pending && to == DecisionStatus::Handled && !sent {
        return Err(StoreError::InvalidTransition {
            from: from.as_str(),
            to: to.as_str(),
        });
    }
    Ok(())
}
