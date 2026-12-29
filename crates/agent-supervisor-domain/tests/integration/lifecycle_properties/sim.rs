use std::error::Error;

use agent_supervisor_domain::{
    AgentStatus, HerdrId, TicketState,
    lifecycle::{
        EpochPullRequest, ObservedPullRequestState, ObservedSession, ObservedTicket,
        SessionLifecycle, WorkItemId, WorkItemLifecycle, WorkItemObservations,
    },
};

use super::{
    fixtures::{Rng, open_pr, text, ts},
    generators::{gen_checkout, gen_pr_obs, wrap_obs},
};

pub(super) struct SimItem {
    pub lifecycle: WorkItemLifecycle,
    pub(super) next_token: u64,
    pub(super) attempt: u64,
    pub(super) term_seq: u64,
    pub(super) active_term: Option<HerdrId>,
    pub(super) completion_seq: u64,
    pub(super) pr: Option<EpochPullRequest>,
}

impl SimItem {
    pub(super) const fn new(id: WorkItemId) -> Self {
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

    pub(super) fn gen_observations(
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
}
