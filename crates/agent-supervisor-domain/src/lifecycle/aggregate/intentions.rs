use crate::{NonEmptyText, Timestamp};

use super::super::{
    LifecycleError,
    dimensions::{HumanEscalation, PullRequestLifecycle},
    intention::{ActiveIntention, FencingToken, ProbeOutcome, ProbeResolution},
    session::SessionLifecycle,
};
use super::WorkItemLifecycle;

impl WorkItemLifecycle {
    #[must_use]
    pub const fn has_in_flight_intention(&self) -> bool {
        match &self.active_intention {
            Some(intention) => intention.is_in_flight(),
            None => false,
        }
    }

    #[must_use]
    pub const fn requires_intention_probe(&self) -> bool {
        match &self.active_intention {
            Some(intention) => intention.requires_probe(),
            None => false,
        }
    }

    /// Registers a single active intention with a strictly monotonic fencing token.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if an intention is already present or if the lease fencing
    /// token does not strictly advance past the last accepted token.
    pub fn register_intention(&mut self, intention: ActiveIntention) -> Result<(), LifecycleError> {
        if let Some(existing) = &self.active_intention {
            if existing.requires_probe() {
                return Err(LifecycleError::ProbeRequiredBeforeReemission {
                    key: existing.idempotency_key().clone(),
                });
            }
            return Err(LifecycleError::IntentionAlreadyInFlight {
                key: existing.idempotency_key().clone(),
            });
        }
        let next_token = intention.fencing_token();
        if let Some(last_token) = self.last_fencing_token
            && next_token <= last_token
        {
            return Err(LifecycleError::StaleFencingToken {
                expected: last_token,
                received: next_token,
            });
        }
        self.last_fencing_token = Some(next_token);
        self.active_intention = Some(intention);
        Ok(())
    }

    /// Marks the active `Pending` intention as `Dispatched`.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if no intention is active, `token` is stale, or the transition
    /// is invalid.
    pub fn mark_intention_dispatched(
        &mut self,
        token: FencingToken,
        dispatched_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        self.active_intention
            .as_mut()
            .ok_or(LifecycleError::NoActiveIntention)?
            .mark_dispatched(token, dispatched_at)
    }

    /// Marks the active intention as `Uncertain`.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if no intention is active, `token` is stale, or the intention
    /// is already confirmed.
    pub fn mark_intention_uncertain(
        &mut self,
        token: FencingToken,
        uncertain_since: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), LifecycleError> {
        self.active_intention
            .as_mut()
            .ok_or(LifecycleError::NoActiveIntention)?
            .mark_uncertain(token, uncertain_since, reason)
    }

    /// Confirms the active `Dispatched` intention.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if no intention is active, `token` is stale, or probing is
    /// required first.
    pub fn confirm_intention(
        &mut self,
        token: FencingToken,
        confirmed_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        self.active_intention
            .as_mut()
            .ok_or(LifecycleError::NoActiveIntention)?
            .confirm(token, confirmed_at)
    }

    /// Resolves an `Uncertain` intention using an external probe result, clearing the slot only
    /// when the effect is confirmed absent.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if no intention is active, `token` is stale, or the intention
    /// is not `Uncertain`.
    pub fn resolve_uncertain_intention(
        &mut self,
        token: FencingToken,
        outcome: &ProbeOutcome,
        probed_at: Timestamp,
    ) -> Result<ProbeResolution, LifecycleError> {
        let resolution = self
            .active_intention
            .as_mut()
            .ok_or(LifecycleError::NoActiveIntention)?
            .resolve_probe(token, outcome, probed_at)?;
        if resolution == ProbeResolution::ClearedForReemission {
            self.active_intention = None;
        }
        Ok(resolution)
    }

    /// Clears a `Confirmed` intention after its effects have been absorbed into lifecycle state.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if no intention is active, `token` is stale, or the intention
    /// is not yet `Confirmed`.
    pub fn clear_confirmed_intention(&mut self, token: FencingToken) -> Result<(), LifecycleError> {
        let intention = self
            .active_intention
            .as_ref()
            .ok_or(LifecycleError::NoActiveIntention)?;
        if !intention.lease().accepts_token(token) {
            return Err(LifecycleError::StaleFencingToken {
                expected: intention.fencing_token(),
                received: token,
            });
        }
        if intention.requires_probe() {
            return Err(LifecycleError::ProbeRequiredBeforeReemission {
                key: intention.idempotency_key().clone(),
            });
        }
        if !intention.is_confirmed() {
            return Err(LifecycleError::IntentionAlreadyInFlight {
                key: intention.idempotency_key().clone(),
            });
        }
        self.active_intention = None;
        Ok(())
    }

    /// Opens the next epoch lifecycle for a reopened ticket, isolating historical PR state while
    /// preserving fencing token monotonicity.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if an intention is still in flight or the epoch overflows.
    pub fn reopen_next_epoch(&self) -> Result<Self, LifecycleError> {
        if let Some(existing) = &self.active_intention
            && existing.is_in_flight()
        {
            return Err(LifecycleError::IntentionAlreadyInFlight {
                key: existing.idempotency_key().clone(),
            });
        }
        let next_id = self.id.next_epoch().map_err(LifecycleError::Validation)?;
        Ok(Self {
            id: next_id,
            session: SessionLifecycle::None,
            pull_request: PullRequestLifecycle::None,
            human_escalation: HumanEscalation::None,
            active_intention: None,
            last_fencing_token: self.last_fencing_token,
        })
    }
}
