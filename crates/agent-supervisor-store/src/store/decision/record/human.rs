use agent_supervisor_domain::{EventId, NonEmptyText};
use serde::{Deserialize, Serialize};

use super::DecisionRecord;
use crate::store::{DecisionStatus, DeliveryChannel, StoreError};
use agent_supervisor_domain::Timestamp;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanDecisionContext {
    pub work_id: NonEmptyText,
    pub question: Option<NonEmptyText>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit: bool,
}

impl DecisionRecord {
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

    #[must_use]
    pub fn is_parked_review_request(&self) -> bool {
        self.kind.as_str() == "review_requested"
            && self.status == DecisionStatus::AwaitingHuman
            && self.delivery_channel != Some(DeliveryChannel::Direct)
            && self
                .human_context
                .as_ref()
                .is_none_or(|context| context.question.is_none())
    }

    /// Reopens an unanswered review notification for direct dispatch.
    ///
    /// # Errors
    /// Returns an error if the record is not a parked review request or the timestamp regresses.
    pub fn resume_parked_review_request(&mut self, at: Timestamp) -> Result<(), StoreError> {
        if !self.is_parked_review_request() {
            return Err(StoreError::InvalidCombination {
                reason: "only a parked review request may resume as direct dispatch",
            });
        }
        let reason = NonEmptyText::parse("Review request is eligible for direct dispatch")
            .map_err(|_| StoreError::InvalidField {
                field: "reason",
                reason: "invalid resumption reason",
            })?;
        self.apply_transition(DecisionStatus::Pending, at, None, Some(reason))?;
        self.delivery_channel = None;
        self.webhook_route = None;
        Ok(())
    }

    /// Reopens an `awaiting_human` decision back to `pending` once its blocking condition clears.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `awaiting_human` or the timestamp regresses.
    pub fn resume_resolved_human_wait(
        &mut self,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        if self.status != DecisionStatus::AwaitingHuman {
            return Err(StoreError::InvalidTransition {
                from: self.status.as_str(),
                to: DecisionStatus::Pending.as_str(),
            });
        }
        self.apply_transition(DecisionStatus::Pending, at, None, Some(reason))
    }

    #[must_use]
    pub const fn human_context(&self) -> Option<&HumanDecisionContext> {
        self.human_context.as_ref()
    }

    pub(in crate::store) fn set_human_context(&mut self, context: HumanDecisionContext) {
        self.human_context = Some(context);
    }

    pub(in crate::store) fn take_agent_question(&mut self) -> Option<NonEmptyText> {
        let context = self.human_context.as_mut()?;
        context.explicit = false;
        context.question.take()
    }

    #[must_use]
    pub fn is_operator_notification(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "agent_question"
                | "workflow_human"
                | "finished_without_pr"
                | "review_requested"
                | "ci_intervention"
                | "dispatch_start_unverified"
        ) || (self.kind.as_str() == "declared_blocked"
            && self
                .event_ids
                .iter()
                .any(|event| matches!(event, EventId::Herdr { .. })))
    }
}
