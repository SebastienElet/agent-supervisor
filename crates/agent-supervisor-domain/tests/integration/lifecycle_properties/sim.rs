use std::error::Error;

use agent_supervisor_domain::{
    ActorId, AgentStatus, HerdrId, TicketState,
    lifecycle::{
        EpochPullRequest, EscalationResolution, FencingToken, IntentionKind, IntentionState,
        LifecycleError, NoOpReason, Observation, ObservedPullRequest, ObservedPullRequestState,
        ObservedSession, ObservedTicket, ObsolescenceProof, ProbeOutcome, ProbeResolution,
        ReconcileContext, SessionLifecycle, UnknownReason, WorkItemCommand, WorkItemId,
        WorkItemLifecycle, WorkItemObservations, reconcile,
    },
};

use super::fixtures::{
    Rng, gen_checkout, gen_pr_obs, make_intention, open_pr, ready_obs, text, ts, wrap_obs,
};

#[derive(Default)]
pub struct CoverageStats {
    pub starts: usize,
    pub resumes: usize,
    pub confirms: usize,
    pub cleanups: usize,
    pub probes: usize,
    pub escalations: usize,
    pub obsolete_resolutions: usize,
    pub suspends: usize,
    pub reopens: usize,
}

impl CoverageStats {
    pub const fn record_command(&mut self, cmd: &WorkItemCommand) {
        match cmd {
            WorkItemCommand::StartSession => self.starts += 1,
            WorkItemCommand::ResumeSession => self.resumes += 1,
            WorkItemCommand::ConfirmSessionCompletion { .. } => self.confirms += 1,
            WorkItemCommand::CleanupWorkspace { .. } => self.cleanups += 1,
            WorkItemCommand::ProbeUncertainIntention { .. } => self.probes += 1,
            WorkItemCommand::EscalateToHuman { .. } => self.escalations += 1,
            WorkItemCommand::ResolveObsoleteEscalation { .. } => self.obsolete_resolutions += 1,
            WorkItemCommand::Suspend { .. } => self.suspends += 1,
            WorkItemCommand::NoOp { .. }
            | WorkItemCommand::AwaitHuman { .. }
            | WorkItemCommand::DispatchPendingIntention { .. } => {}
        }
    }

    pub fn assert_all_transitions_reached(&self) {
        assert!(self.starts > 0, "expected StartSession coverage");
        assert!(self.resumes > 0, "expected ResumeSession coverage");
        assert!(
            self.confirms > 0,
            "expected ConfirmSessionCompletion coverage"
        );
        assert!(self.cleanups > 0, "expected CleanupWorkspace coverage");
        assert!(self.probes > 0, "expected ProbeUncertainIntention coverage");
        assert!(self.escalations > 0, "expected Escalation coverage");
        assert!(
            self.obsolete_resolutions > 0,
            "expected ResolveObsoleteEscalation coverage"
        );
        assert!(self.suspends > 0, "expected Suspend coverage");
        assert!(self.reopens > 0, "expected epoch reopen coverage");
    }
}

pub struct SimItem {
    pub lifecycle: WorkItemLifecycle,
    next_token: u64,
    attempt: u64,
    term_seq: u64,
    active_term: Option<HerdrId>,
    completion_seq: u64,
    pr: Option<EpochPullRequest>,
}

impl SimItem {
    pub const fn new(id: WorkItemId) -> Self {
        Self {
            lifecycle: WorkItemLifecycle::new(id),
            next_token: 1,
            attempt: 1,
            term_seq: 0,
            active_term: None,
            completion_seq: 0,
            pr: None,
        }
    }

    pub fn gen_observations(
        &mut self,
        rng: &mut Rng,
        now_secs: u64,
    ) -> Result<WorkItemObservations, Box<dyn Error>> {
        self.evolve_pr(rng, now_secs)?;
        let session_val = self.evolve_session(rng, now_secs)?;
        let pr_val = gen_pr_obs(rng, self.lifecycle.id(), now_secs, self.pr.as_ref())?;
        let checkout_val = gen_checkout(rng)?;
        let ticket_state = if rng.chance(4, 5) { "open" } else { "closed" };
        let assigned = rng.chance(5, 6);
        let ticket = ObservedTicket {
            state: TicketState::parse(ticket_state)?,
            assigned_to_supervisor: assigned,
        };
        Ok(WorkItemObservations {
            ticket: wrap_obs(rng, ticket, now_secs)?,
            pull_request: wrap_obs(rng, pr_val, now_secs)?,
            session: wrap_obs(rng, session_val, now_secs)?,
            checkout: wrap_obs(rng, checkout_val, now_secs)?,
        })
    }

    fn evolve_pr(&mut self, rng: &mut Rng, now_secs: u64) -> Result<(), Box<dyn Error>> {
        let id = self.lifecycle.id().clone();
        let updated = match &self.pr {
            None if rng.chance(1, 7) => Some(open_pr(
                id.repository().forge(),
                id.repository().id().as_str(),
                100 + id.epoch().get(),
                id.epoch(),
                rng.chance(1, 2),
                'a',
            )?),
            Some(existing) if rng.chance(1, 4) => {
                let next_state = match existing.state() {
                    ObservedPullRequestState::Open {
                        is_draft: true,
                        head_sha,
                    } => ObservedPullRequestState::Open {
                        is_draft: false,
                        head_sha: head_sha.clone(),
                    },
                    ObservedPullRequestState::Open {
                        is_draft: false,
                        head_sha,
                    } => {
                        if rng.chance(2, 3) {
                            ObservedPullRequestState::Merged {
                                head_sha: head_sha.clone(),
                                merged_at: ts(now_secs)?,
                            }
                        } else {
                            ObservedPullRequestState::Closed {
                                head_sha: head_sha.clone(),
                                closed_at: ts(now_secs)?,
                            }
                        }
                    }
                    ObservedPullRequestState::Merged { .. }
                    | ObservedPullRequestState::Closed { .. } => return Ok(()),
                };
                Some(EpochPullRequest::new(
                    existing.key().clone(),
                    existing.epoch(),
                    next_state,
                    existing.source_branch().cloned(),
                ))
            }
            Some(_) | None => None,
        };
        if let Some(pr) = updated {
            if rng.chance(1, 2) {
                self.lifecycle.set_pull_request(pr.to_lifecycle())?;
            }
            self.pr = Some(pr);
        }
        Ok(())
    }

    fn evolve_session(
        &mut self,
        rng: &mut Rng,
        now_secs: u64,
    ) -> Result<ObservedSession, Box<dyn Error>> {
        let Some(term) = self.active_term.clone() else {
            return Ok(ObservedSession::Absent);
        };
        let already_confirmed = self.lifecycle.is_finished();
        let (status, seq) = match rng.next_mod(10) {
            0..=1 => (AgentStatus::Working, Some(self.completion_seq)),
            2..=6 => {
                let advance_seq = if already_confirmed {
                    rng.chance(1, 5)
                } else {
                    rng.chance(1, 3) || self.completion_seq == 0
                };
                if advance_seq {
                    self.completion_seq += 1;
                }
                let quiet = if rng.chance(1, 2) {
                    AgentStatus::Idle
                } else {
                    AgentStatus::Done
                };
                (quiet, Some(self.completion_seq))
            }
            7 => (AgentStatus::Blocked, Some(self.completion_seq)),
            8 => (AgentStatus::Unknown, Some(self.completion_seq)),
            _ => {
                self.active_term = None;
                self.lifecycle.set_session(SessionLifecycle::Lost {
                    terminal_id: Some(term),
                    lost_at: ts(now_secs)?,
                    reason: text("pane closed")?,
                });
                return Ok(ObservedSession::Absent);
            }
        };
        if rng.chance(3, 4) && status != AgentStatus::Unknown {
            let next = self.lifecycle.session().observe_live_turn(
                term.clone(),
                None,
                status,
                seq,
                ts(now_secs)?,
            );
            self.lifecycle.set_session(next);
        }
        Ok(ObservedSession::Live {
            terminal_id: term,
            session_id: None,
            status,
            completion_seq: seq,
        })
    }

    pub fn apply_command(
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

    fn run_intention(
        &mut self,
        rng: &mut Rng,
        kind: IntentionKind,
        obs: &WorkItemObservations,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        let (token_num, attempt) = (self.next_token, self.attempt);
        self.next_token += 1;
        self.attempt += 1;
        let (token, intention) =
            make_intention(self.lifecycle.id(), kind, attempt, token_num, now_secs)?;
        self.lifecycle.register_intention(intention.clone())?;
        assert!(matches!(
            self.lifecycle.register_intention(intention),
            Err(LifecycleError::IntentionAlreadyInFlight { .. })
        ));
        let ctx = ReconcileContext {
            now: ts(now_secs)?,
            has_capacity: true,
            completion_confirm_secs: 300,
        };
        assert!(matches!(
            reconcile(&self.lifecycle, obs, &ctx),
            WorkItemCommand::DispatchPendingIntention { kind: got, .. } if got == kind
        ));
        let mut unknown_obs = obs.clone();
        unknown_obs.checkout = Observation::unknown(UnknownReason::Unobserved);
        assert!(reconcile(&self.lifecycle, &unknown_obs, &ctx).is_suspended());
        if rng.chance(1, 3) {
            self.lifecycle.mark_intention_uncertain(
                token,
                ts(now_secs)?,
                text("crash before dispatch")?,
            )?;
            return Ok(());
        }
        self.lifecycle
            .mark_intention_dispatched(token, ts(now_secs)?)?;
        match rng.next_mod(3) {
            0 => self.lifecycle.mark_intention_uncertain(
                token,
                ts(now_secs + 1)?,
                text("rpc timeout")?,
            )?,
            1 => {
                self.lifecycle.confirm_intention(token, ts(now_secs + 1)?)?;
                self.lifecycle.clear_confirmed_intention(token)?;
                self.apply_effect(kind)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn resolve_probe(
        &mut self,
        rng: &mut Rng,
        kind: IntentionKind,
        token: FencingToken,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        assert!(matches!(
            self.lifecycle.confirm_intention(token, ts(now_secs)?),
            Err(LifecycleError::ProbeRequiredBeforeReemission { .. })
        ));
        let outcome = match rng.next_mod(3) {
            0 => ProbeOutcome::StillUnknown {
                reason: UnknownReason::Unobserved,
            },
            1 => ProbeOutcome::EffectObserved,
            _ => ProbeOutcome::EffectConfirmedAbsent,
        };
        match self
            .lifecycle
            .resolve_uncertain_intention(token, &outcome, ts(now_secs)?)?
        {
            ProbeResolution::Confirmed => {
                self.lifecycle.clear_confirmed_intention(token)?;
                self.apply_effect(kind)?;
            }
            ProbeResolution::ClearedForReemission | ProbeResolution::RemainsUncertain => {}
        }
        Ok(())
    }

    fn settle_dispatched_intention(
        &mut self,
        rng: &mut Rng,
        now_secs: u64,
    ) -> Result<(), Box<dyn Error>> {
        let Some(intention) = self.lifecycle.active_intention() else {
            return Ok(());
        };
        if !matches!(intention.state(), IntentionState::Dispatched { .. }) {
            return Ok(());
        }
        let (kind, token) = (intention.kind(), intention.fencing_token());
        match rng.next_mod(3) {
            0 => self.lifecycle.mark_intention_uncertain(
                token,
                ts(now_secs)?,
                text("delayed rpc timeout")?,
            )?,
            1 => {
                self.lifecycle.confirm_intention(token, ts(now_secs)?)?;
                self.lifecycle.clear_confirmed_intention(token)?;
                self.apply_effect(kind)?;
            }
            _ => {}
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

    fn apply_effect(&mut self, kind: IntentionKind) -> Result<(), Box<dyn Error>> {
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

    pub fn maybe_reopen(&mut self, rng: &mut Rng) -> Result<bool, Box<dyn Error>> {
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
