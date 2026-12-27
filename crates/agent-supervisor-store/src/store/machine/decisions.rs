use std::num::NonZeroU64;

use agent_supervisor_domain::{NonEmptyText, Timestamp};

use super::MachineState;
use crate::store::{
    DecisionId, DeliveryChannel, HumanDecisionContext, PersistedWebhookRoute, StoreError,
};

impl MachineState {
    fn active_decision_index(&self, id: &DecisionId) -> Result<usize, StoreError> {
        self.decisions
            .iter()
            .position(|d| d.id() == id)
            .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })
    }

    /// # Errors
    /// Returns an error when the decision is no longer active.
    pub fn set_decision_human_context(
        &mut self,
        id: &DecisionId,
        context: HumanDecisionContext,
    ) -> Result<(), StoreError> {
        let decision = self
            .decisions
            .iter_mut()
            .find(|decision| decision.id() == id)
            .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
        decision.set_human_context(context);
        Ok(())
    }

    /// Records the resolved origin context on an active decision.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or already has a conflicting context.
    pub fn set_decision_origin_context(
        &mut self,
        id: &DecisionId,
        context: NonEmptyText,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.set_origin_context(context)
    }

    /// Records the persisted webhook route on an active decision.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or the route conflicts with existing
    /// delivery metadata.
    pub fn record_decision_webhook_route(
        &mut self,
        id: &DecisionId,
        route: PersistedWebhookRoute,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.record_webhook_route(route)
    }

    /// # Errors
    /// Returns an error when the decision is no longer bound to a submitted execution.
    pub fn record_agent_question(
        &mut self,
        id: &DecisionId,
        question: NonEmptyText,
    ) -> Result<(), StoreError> {
        let (work_id, _) = self
            .planning
            .executions
            .iter()
            .find(|(_, execution)| execution.submitted && execution.decision_id == id.as_str())
            .ok_or(StoreError::InvalidCombination {
                reason: "question requires a submitted execution",
            })?;
        let work_id =
            NonEmptyText::parse(work_id.clone()).map_err(|_| StoreError::InvalidCombination {
                reason: "invalid execution work identity",
            })?;
        let origin = self
            .decisions
            .iter_mut()
            .chain(self.history.iter_mut())
            .find(|decision| decision.id() == id)
            .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?;
        if origin.is_operator_notification() {
            return Err(StoreError::InvalidCombination {
                reason: "question must refer to the agent's launch decision",
            });
        }
        origin.set_human_context(HumanDecisionContext {
            work_id,
            question: Some(question),
        });
        Ok(())
    }

    pub fn take_agent_question(&mut self, id: &DecisionId) -> Option<NonEmptyText> {
        self.decisions
            .iter_mut()
            .chain(self.history.iter_mut())
            .find(|decision| decision.id() == id)?
            .take_agent_question()
    }

    /// # Errors
    /// Returns an error when the shared window is full, the clock regresses, or the execution is not a Linear ticket.
    pub fn reserve_linear_status_update(
        &mut self,
        id: &DecisionId,
        now: Timestamp,
    ) -> Result<(), StoreError> {
        let eligible = self
            .planning
            .executions
            .values()
            .any(|execution| execution.submitted && execution.decision_id == id.as_str())
            && self.find_decision(id).is_some_and(|origin| {
                origin.event_ids().iter().any(|event| {
                    matches!(
                        event,
                        agent_supervisor_domain::EventId::Ticket {
                            tracker: agent_supervisor_domain::Tracker::Linear,
                            ..
                        } | agent_supervisor_domain::EventId::TicketComment {
                            tracker: agent_supervisor_domain::Tracker::Linear,
                            ..
                        }
                    )
                })
            });
        if !eligible {
            return Err(StoreError::InvalidCombination {
                reason: "status update requires a submitted Linear ticket execution",
            });
        }
        let reservations = &mut self.planning.linear_status_reservations;
        if reservations.iter().any(|reserved| reserved > &now) {
            return Err(StoreError::InvalidCombination {
                reason: "status update clock precedes a recorded reservation",
            });
        }
        let mut current = Vec::new();
        for reserved in reservations.iter() {
            let expiration = agent_supervisor_domain::add_duration(
                reserved,
                std::time::Duration::from_secs(300),
            )
            .map_err(|_| StoreError::InvalidCombination {
                reason: "status update reservation timestamp overflow",
            })?;
            if expiration > now {
                current.push(reserved.clone());
            }
        }
        *reservations = current;
        if reservations.len() >= 5 {
            return Err(StoreError::InvalidCombination {
                reason: "shared Linear status update window is full",
            });
        }
        reservations.push(now);
        Ok(())
    }

    /// Marks an active `pending` decision as `sent`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or the transition is invalid.
    pub fn mark_decision_sent(&mut self, id: &DecisionId, at: Timestamp) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.mark_sent(at.clone())?;
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Marks an active `pending` decision as `sent` and records its delivery channel.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent, the transition is invalid, or the channel
    /// conflicts with a previously recorded channel.
    pub fn mark_decision_sent_via(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
        channel: DeliveryChannel,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.mark_sent_via(at.clone(), channel)?;
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Records an unverified direct submission before a prompt is sent to Herdr.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent, not `pending`, or belongs to the webhook
    /// channel.
    pub fn record_direct_submission(&mut self, id: &DecisionId) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.record_direct_submission()
    }

    /// Marks a direct submission as observed and verified.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or belongs to the webhook channel.
    pub fn verify_direct_submission(&mut self, id: &DecisionId) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.verify_direct_submission()
    }

    /// Marks an active direct workflow decision as `handled` and archives it into `history`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent, belongs to the webhook channel, or the
    /// transition is invalid.
    pub fn mark_direct_decision_completed(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
        note: NonEmptyText,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.mark_direct_completed(at.clone(), note)?;
        let archived = self.decisions.remove(index);
        self.history.push(archived);
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Claims an active delivered decision with a strictly increasing claim number.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or the transition is invalid.
    pub fn mark_decision_claimed(
        &mut self,
        id: &DecisionId,
        claim_number: NonZeroU64,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.mark_claimed(claim_number, at.clone())?;
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Returns a `sent` or `claimed` decision to `pending` for re-evaluation.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or the transition is invalid.
    pub fn requeue_decision_pending(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.requeue_pending(at.clone(), reason)?;
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Reopens a parked review notification for direct dispatch.
    ///
    /// # Errors
    /// Returns an error if the decision is absent, ineligible or the timestamp regresses.
    pub fn resume_parked_review_request(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.resume_parked_review_request(at.clone())?;
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Marks a `sent` or `claimed` decision as `handled` and archives it into `history`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or the transition is invalid.
    pub fn mark_decision_handled(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        note: Option<NonEmptyText>,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.mark_handled(at.clone(), claim_number, note)?;
        let archived = self.decisions.remove(index);
        self.history.push(archived);
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// # Errors
    /// Returns a store error for an unknown decision, invalid transition or regressing timestamp.
    pub fn await_decision_human(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.await_human(at.clone(), reason)?;
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }

    /// Marks an active decision as `obsolete` and archives it into `history`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is absent or the transition is invalid.
    pub fn mark_decision_obsolete(
        &mut self,
        id: &DecisionId,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        let index = self.active_decision_index(id)?;
        let Some(decision) = self.decisions.get_mut(index) else {
            return Err(StoreError::DecisionNotFound { id: id.to_string() });
        };
        decision.mark_obsolete(at.clone(), reason)?;
        let archived = self.decisions.remove(index);
        self.history.push(archived);
        if at > self.updated_at {
            self.updated_at = at;
        }
        Ok(())
    }
}
