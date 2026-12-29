use std::num::NonZeroU64;

use agent_supervisor_domain::{NonEmptyText, Timestamp};

use crate::store::{DecisionStatus, DecisionTransition, DeliveryChannel, StoreError};

use super::DecisionRecord;

impl DecisionRecord {
    pub(super) fn apply_transition(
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
        let next_claim = advance_claim_number(to, self.last_claim_number, claim_number)?;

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

    const fn set_direct_submission_unverified(
        &mut self,
        unverified: bool,
    ) -> Result<(), StoreError> {
        if matches!(self.delivery_channel, Some(DeliveryChannel::Webhook))
            || self.webhook_route.is_some()
        {
            return Err(StoreError::InvalidCombination {
                reason: "decision delivery_channel cannot change after delivery",
            });
        }
        self.delivery_channel = Some(DeliveryChannel::Direct);
        self.direct_submission_unverified = unverified;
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
        self.set_direct_submission_unverified(true)
    }

    /// Clears the unverified flag once a direct submission start is observed.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision belongs to the webhook delivery channel.
    pub const fn verify_direct_submission(&mut self) -> Result<(), StoreError> {
        self.set_direct_submission_unverified(false)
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
        if self.status == DecisionStatus::AwaitingHuman {
            return Err(StoreError::InvalidTransition {
                from: self.status.as_str(),
                to: DecisionStatus::Pending.as_str(),
            });
        }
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

    /// Marks an active decision (`pending`, `sent`, `claimed`, or `awaiting_human`) as `obsolete`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is already terminal or `at` regresses.
    pub(in crate::store) fn mark_obsolete(
        &mut self,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Obsolete, at, None, Some(reason))
    }
}

pub(super) fn advance_claim_number(
    to: DecisionStatus,
    previous: Option<NonZeroU64>,
    claim_number: Option<NonZeroU64>,
) -> Result<Option<NonZeroU64>, StoreError> {
    match to {
        DecisionStatus::Claimed => {
            let Some(next) = claim_number else {
                return Err(StoreError::InvalidCombination {
                    reason: "claimed transition must include claim_number",
                });
            };
            if let Some(prev) = previous
                && next <= prev
            {
                return Err(StoreError::ClaimNumberNotIncreasing {
                    previous: prev.get(),
                    attempted: next.get(),
                });
            }
            Ok(Some(next))
        }
        DecisionStatus::Handled => match (previous, claim_number) {
            (Some(prev), Some(next)) if next < prev => Err(StoreError::ClaimNumberNotIncreasing {
                previous: prev.get(),
                attempted: next.get(),
            }),
            (_, Some(next)) => Ok(Some(next)),
            (prev, None) => Ok(prev),
        },
        DecisionStatus::Pending
        | DecisionStatus::Sent
        | DecisionStatus::AwaitingHuman
        | DecisionStatus::Obsolete => Ok(previous),
    }
}

pub(super) fn validate_handled_transition(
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
