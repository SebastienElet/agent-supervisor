use serde::{Deserialize, Serialize};

use crate::{HerdrId, NonEmptyText, Timestamp};

use super::{
    LifecycleError,
    dimensions::{
        EscalationQuestion, EscalationReason, EscalationResolution, HumanEscalation,
        ObsolescenceProof, PullRequestLifecycle,
    },
    identity::WorkItemId,
    intention::{ActiveIntention, FencingToken, ProbeOutcome, ProbeResolution},
    session::SessionLifecycle,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawWorkItemLifecycle")]
pub struct WorkItemLifecycle {
    id: WorkItemId,
    session: SessionLifecycle,
    pull_request: PullRequestLifecycle,
    human_escalation: HumanEscalation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_intention: Option<ActiveIntention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_fencing_token: Option<FencingToken>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkItemLifecycle {
    id: WorkItemId,
    session: SessionLifecycle,
    pull_request: PullRequestLifecycle,
    human_escalation: HumanEscalation,
    #[serde(default)]
    active_intention: Option<ActiveIntention>,
    #[serde(default)]
    last_fencing_token: Option<FencingToken>,
}

impl WorkItemLifecycle {
    #[must_use]
    pub const fn new(id: WorkItemId) -> Self {
        Self {
            id,
            session: SessionLifecycle::None,
            pull_request: PullRequestLifecycle::None,
            human_escalation: HumanEscalation::None,
            active_intention: None,
            last_fencing_token: None,
        }
    }

    /// Reconstructs and validates a [`WorkItemLifecycle`] from persisted orthogonal state.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `pull_request` belongs to a different repository or epoch,
    /// or if `active_intention` has a fencing token newer than `last_fencing_token`.
    pub fn reconstruct(
        id: WorkItemId,
        session: SessionLifecycle,
        pull_request: PullRequestLifecycle,
        human_escalation: HumanEscalation,
        active_intention: Option<ActiveIntention>,
        last_fencing_token: Option<FencingToken>,
    ) -> Result<Self, LifecycleError> {
        validate_pull_request_binding(&id, &pull_request)?;
        let effective_token = match (&active_intention, last_fencing_token) {
            (Some(intention), Some(last)) => {
                if intention.fencing_token() > last {
                    return Err(LifecycleError::StaleFencingToken {
                        expected: intention.fencing_token(),
                        received: last,
                    });
                }
                Some(last)
            }
            (Some(intention), None) => Some(intention.fencing_token()),
            (None, last) => last,
        };
        Ok(Self {
            id,
            session,
            pull_request,
            human_escalation,
            active_intention,
            last_fencing_token: effective_token,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &WorkItemId {
        &self.id
    }

    #[must_use]
    pub const fn session(&self) -> &SessionLifecycle {
        &self.session
    }

    #[must_use]
    pub const fn pull_request(&self) -> &PullRequestLifecycle {
        &self.pull_request
    }

    #[must_use]
    pub const fn human_escalation(&self) -> &HumanEscalation {
        &self.human_escalation
    }

    #[must_use]
    pub const fn active_intention(&self) -> Option<&ActiveIntention> {
        self.active_intention.as_ref()
    }

    #[must_use]
    pub const fn last_fencing_token(&self) -> Option<FencingToken> {
        self.last_fencing_token
    }

    #[must_use]
    pub const fn consumes_capacity(&self) -> bool {
        self.session.consumes_capacity()
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.session.is_finished()
    }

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

    #[must_use]
    pub const fn can_start_or_resume(&self) -> bool {
        self.session.can_start_or_resume()
            && !self.pull_request.blocks_relaunch()
            && !self.human_escalation.is_awaiting_human()
            && !self.has_in_flight_intention()
    }

    #[must_use]
    pub const fn consumes_start_budget(&self) -> bool {
        self.can_start_or_resume()
    }

    pub fn set_session(&mut self, session: SessionLifecycle) {
        self.session = session;
    }

    /// Confirms a pending session completion matching both `terminal_id` and `completion_seq`.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if the session is not in `CompletionPendingConfirmation` for
    /// that exact terminal and completion sequence.
    pub fn confirm_session_completion(
        &mut self,
        terminal_id: &HerdrId,
        completion_seq: u64,
        confirmed_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        match &self.session {
            SessionLifecycle::CompletionPendingConfirmation {
                terminal_id: pending_terminal,
                completion_seq: pending_seq,
                ..
            } if pending_terminal == terminal_id && *pending_seq == completion_seq => {
                self.session = SessionLifecycle::CompletionConfirmed {
                    terminal_id: pending_terminal.clone(),
                    completion_seq,
                    confirmed_at,
                };
                Ok(())
            }
            SessionLifecycle::None
            | SessionLifecycle::Starting { .. }
            | SessionLifecycle::Active { .. }
            | SessionLifecycle::CompletionPendingConfirmation { .. }
            | SessionLifecycle::CompletionConfirmed { .. }
            | SessionLifecycle::Lost { .. } => Err(LifecycleError::CompletionConfirmationMismatch),
        }
    }

    /// Binds a pull request lifecycle state after verifying exact repository and epoch match.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if the pull request belongs to another repository or epoch.
    pub fn set_pull_request(
        &mut self,
        pull_request: PullRequestLifecycle,
    ) -> Result<(), LifecycleError> {
        validate_pull_request_binding(&self.id, &pull_request)?;
        self.pull_request = pull_request;
        Ok(())
    }

    pub fn escalate_to_human(
        &mut self,
        reason: EscalationReason,
        question: EscalationQuestion,
        raised_at: Timestamp,
    ) {
        self.human_escalation = HumanEscalation::AwaitingHuman {
            reason,
            question,
            raised_at,
        };
    }

    /// Resolves an active human escalation only with an explicit answer or obsolescence proof.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if no escalation is pending or if an obsolescence proof names a
    /// mismatched repository or non-advancing epoch.
    pub fn resolve_human_escalation(
        &mut self,
        resolution: &EscalationResolution,
    ) -> Result<(), LifecycleError> {
        if !self.human_escalation.is_awaiting_human() {
            return Err(LifecycleError::NoEscalationPending);
        }
        if let EscalationResolution::ProvenObsolete { proof, .. } = resolution {
            match proof {
                ObsolescenceProof::PullRequestMergedInEpoch { pr } => {
                    if !self.id.repository().matches_pull_request_key(pr) {
                        return Err(LifecycleError::RepositoryMismatch {
                            expected: self.id.repository().clone(),
                            observed: super::identity::Repository::new(
                                pr.forge(),
                                pr.repository().clone(),
                            ),
                        });
                    }
                }
                ObsolescenceProof::WorkItemEpochSuperseded { new_epoch } => {
                    if *new_epoch <= self.id.epoch() {
                        return Err(LifecycleError::EpochMismatch {
                            expected: self.id.epoch(),
                            observed: *new_epoch,
                        });
                    }
                }
                ObsolescenceProof::TicketClosedInTracker { .. }
                | ObsolescenceProof::ConditionCleared { .. } => {}
            }
        }
        self.human_escalation = HumanEscalation::None;
        Ok(())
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

impl TryFrom<RawWorkItemLifecycle> for WorkItemLifecycle {
    type Error = LifecycleError;

    fn try_from(raw: RawWorkItemLifecycle) -> Result<Self, Self::Error> {
        Self::reconstruct(
            raw.id,
            raw.session,
            raw.pull_request,
            raw.human_escalation,
            raw.active_intention,
            raw.last_fencing_token,
        )
    }
}

fn validate_pull_request_binding(
    work_item: &WorkItemId,
    pull_request: &PullRequestLifecycle,
) -> Result<(), LifecycleError> {
    let Some(published) = pull_request.published() else {
        return Ok(());
    };
    if !work_item
        .repository()
        .matches_pull_request_key(published.key())
    {
        return Err(LifecycleError::RepositoryMismatch {
            expected: work_item.repository().clone(),
            observed: super::identity::Repository::new(
                published.key().forge(),
                published.key().repository().clone(),
            ),
        });
    }
    if published.epoch() != work_item.epoch() {
        return Err(LifecycleError::EpochMismatch {
            expected: work_item.epoch(),
            observed: published.epoch(),
        });
    }
    Ok(())
}
