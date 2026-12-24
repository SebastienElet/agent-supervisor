use std::num::NonZeroU64;

use agent_supervisor_domain::{NonEmptyText, Timestamp};

use super::MachineState;
use crate::store::{DecisionId, DeliveryChannel, StoreError};

impl MachineState {
    fn active_decision_index(&self, id: &DecisionId) -> Result<usize, StoreError> {
        self.decisions
            .iter()
            .position(|d| d.id() == id)
            .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })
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
