use std::error::Error;

use agent_supervisor_domain::{
    ActorId, HerdrId,
    lifecycle::{
        EpochPullRequest, EscalationResolution, IntentionKind, LifecycleError, NoOpReason,
        Observation, ObservedPullRequest, ObservedPullRequestState, ObsolescenceProof,
        ReconcileContext, SessionLifecycle, WorkItemCommand, WorkItemObservations, reconcile,
    },
};

use super::{
    fixtures::{Rng, ts},
    generators::ready_obs,
    sim::SimItem,
};

impl SimItem {
    pub(super) fn apply_command(
        &mut self,
        rng: &mut Rng,
        cmd: &WorkItemCommand,
        obs: &WorkItemObservations,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        match cmd {
            WorkItemCommand::StartSession => {
                self.run_intention(rng, IntentionKind::StartSession, obs, now_secs)?;
            }
            WorkItemCommand::ResumeSession => {
                self.run_intention(rng, IntentionKind::ResumeSession, obs, now_secs)?;
            }
            WorkItemCommand::CleanupWorkspace { .. } => {
                self.run_intention(rng, IntentionKind::CleanupWorkspace, obs, now_secs)?;
            }
            WorkItemCommand::ProbeUncertainIntention {
                kind,
                fencing_token,
                ..
            } => self.resolve_probe(rng, *kind, *fencing_token, now_secs)?,
            WorkItemCommand::ConfirmSessionCompletion {
                terminal_id,
                completion_seq,
            } => {
                self.lifecycle.confirm_session_completion(
                    terminal_id,
                    *completion_seq,
                    ts(now_secs)?,
                )?;
                assert!(!self.lifecycle.consumes_capacity() && self.lifecycle.is_finished());
            }
            WorkItemCommand::EscalateToHuman { reason, question } => {
                self.lifecycle
                    .escalate_to_human(reason.clone(), question.clone(), ts(now_secs)?);
            }
            WorkItemCommand::ResolveObsoleteEscalation { proof } => {
                self.lifecycle
                    .resolve_human_escalation(&EscalationResolution::ProvenObsolete {
                        proof: proof.clone(),
                        verified_at: ts(now_secs)?,
                    })?;
            }
            WorkItemCommand::AwaitHuman { .. } => self.handle_await_human(rng, now_secs)?,
            WorkItemCommand::NoOp {
                reason: NoOpReason::IntentionInFlight { .. },
            } => self.settle_dispatched_intention(rng, now_secs)?,
            WorkItemCommand::DispatchPendingIntention { .. }
            | WorkItemCommand::Suspend { .. }
            | WorkItemCommand::NoOp { .. } => {}
        }
        Ok(())
    }

    fn handle_await_human(&mut self, rng: &mut Rng, now_secs: u64) -> Result<(), Box<dyn Error>> {
        let stale = EscalationResolution::ProvenObsolete {
            proof: ObsolescenceProof::WorkItemEpochSuperseded {
                new_epoch: self.lifecycle.id().epoch(),
            },
            verified_at: ts(now_secs)?,
        };
        assert!(matches!(
            self.lifecycle.resolve_human_escalation(&stale),
            Err(LifecycleError::EpochMismatch { .. })
        ));
        if rng.chance(1, 4) {
            self.lifecycle.resolve_human_escalation(
                &EscalationResolution::ExplicitHumanAnswer {
                    actor: ActorId::parse("human-op")?,
                    resolved_at: ts(now_secs)?,
                    note: None,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn apply_effect(&mut self, kind: IntentionKind) -> Result<(), Box<dyn Error>> {
        match kind {
            IntentionKind::StartSession | IntentionKind::ResumeSession => {
                self.term_seq += 1;
                let term = HerdrId::parse(format!("term-{}", self.term_seq))?;
                self.active_term = Some(term.clone());
                self.completion_seq = 0;
                self.lifecycle.set_session(SessionLifecycle::Active {
                    terminal_id: term,
                    session_id: None,
                    last_completion_seq: None,
                });
            }
            IntentionKind::CleanupWorkspace => {
                self.active_term = None;
                self.lifecycle.set_session(SessionLifecycle::None);
            }
        }
        Ok(())
    }

    pub(super) fn maybe_reopen(&mut self, rng: &mut Rng) -> Result<bool, Box<dyn Error>> {
        if self.lifecycle.has_in_flight_intention() {
            assert!(matches!(
                self.lifecycle.reopen_next_epoch(),
                Err(LifecycleError::IntentionAlreadyInFlight { .. })
            ));
            return Ok(false);
        }
        let terminal = matches!(
            self.pr.as_ref().map(EpochPullRequest::state),
            Some(ObservedPullRequestState::Merged { .. } | ObservedPullRequestState::Closed { .. })
        );
        if terminal && rng.chance(1, 3) {
            let reopened = self.lifecycle.reopen_next_epoch()?;
            if let Some(old_pr) = &self.pr {
                let mut obs = ready_obs(10)?;
                obs.pull_request =
                    Observation::fresh(ObservedPullRequest::Present(old_pr.clone()), ts(10)?);
                let ctx = ReconcileContext {
                    now: ts(10)?,
                    has_capacity: true,
                    completion_confirm_secs: 300,
                };
                assert_eq!(
                    reconcile(&reopened, &obs, &ctx),
                    WorkItemCommand::StartSession
                );
            }
            self.lifecycle = reopened;
            self.active_term = None;
            self.completion_seq = 0;
            self.pr = None;
            return Ok(true);
        }
        Ok(false)
    }
}
