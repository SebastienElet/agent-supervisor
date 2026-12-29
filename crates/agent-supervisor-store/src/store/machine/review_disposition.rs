use agent_supervisor_domain::{
    CommitSha, EventId, HerdrId, NonEmptyText, PullRequestKey, Timestamp,
};

use super::MachineState;
use crate::{
    planning::DirectReviewDisposition,
    store::{DecisionId, DeliveryChannel, StoreError},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectReviewDispositionInput {
    pub decision_id: DecisionId,
    pub terminal_id: Option<HerdrId>,
    pub checkout_head: CommitSha,
    pub delivered_pr: Option<PullRequestKey>,
    pub reason: Option<NonEmptyText>,
    pub disposed_at: Timestamp,
}

impl MachineState {
    /// Records an explicit operator disposition for follow-up commit(s) on a bound direct review
    /// workspace checkout.
    ///
    /// Duplicate dispositions with the same binding and payload are idempotent. Recording a new
    /// disposition for the same decision and terminal updates the target checkout head once the
    /// operator inspects a newer commit.
    ///
    /// # Errors
    /// Returns [`StoreError`] when the decision is missing, not a tracked direct review, lacks a
    /// matching open verified execution or retained cleanup binding, references an unrelated pull
    /// request, has an invalid timestamp, or conflicts with a different disposition binding.
    pub fn record_direct_review_disposition(
        &mut self,
        input: DirectReviewDispositionInput,
    ) -> Result<(), StoreError> {
        let decision = self
            .find_decision(&input.decision_id)
            .ok_or_else(|| StoreError::DecisionNotFound {
                id: input.decision_id.to_string(),
            })?
            .clone();
        if decision.kind().as_str() != "review_requested"
            || decision.delivery_channel() != Some(DeliveryChannel::Direct)
        {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review disposition requires a direct review decision",
            });
        }
        let [event @ EventId::PullRequestHead { pr, .. }] = decision.event_ids() else {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review disposition requires a pull request head decision",
            });
        };
        if let Some(delivered_pr) = &input.delivered_pr
            && (delivered_pr.forge() != pr.forge()
                || !delivered_pr
                    .repository()
                    .as_str()
                    .eq_ignore_ascii_case(pr.repository().as_str())
                || delivered_pr == pr)
        {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review disposition delivered_pr must name another pull request in the same repository",
            });
        }
        let review =
            self.planning
                .direct_reviews
                .get(event)
                .ok_or(StoreError::InvalidCombination {
                    reason: "decision has no tracked direct review state",
                })?;
        if review.stopped.is_some() {
            return Err(StoreError::InvalidCombination {
                reason: "cannot record a follow-up disposition on an explicitly stopped review",
            });
        }
        let existing = review.disposition.clone();
        let (work_id, bound_terminal) = self.resolve_disposition_binding(&input.decision_id)?;
        if let Some(requested) = &input.terminal_id
            && requested != &bound_terminal
        {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review disposition terminal does not match bound session",
            });
        }
        if let Some(cleanup) = self.planning.session_cleanups.get(bound_terminal.as_str()) {
            if cleanup.closed {
                return Err(StoreError::InvalidCombination {
                    reason: "review workspace cleanup is already closed",
                });
            }
            if cleanup.work_id != work_id {
                return Err(StoreError::InvalidCombination {
                    reason: "explicit review disposition workspace binding does not match execution",
                });
            }
        }
        if &input.disposed_at < decision.created_at() {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review disposition timestamp precedes review decision",
            });
        }
        if let Some(existing) = existing {
            if existing.decision_id != input.decision_id || existing.terminal_id != bound_terminal {
                return Err(StoreError::InvalidCombination {
                    reason: "a different explicit disposition is already recorded for this review",
                });
            }
            if existing.checkout_head == input.checkout_head
                && existing.delivered_pr == input.delivered_pr
                && existing.reason == input.reason
            {
                return Ok(());
            }
            if input.disposed_at < existing.disposed_at {
                return Err(StoreError::InvalidCombination {
                    reason: "explicit review disposition timestamp precedes existing disposition",
                });
            }
        }
        if let Some(review) = self.planning.direct_reviews.get_mut(event) {
            review.disposition = Some(DirectReviewDisposition {
                decision_id: input.decision_id,
                terminal_id: bound_terminal,
                checkout_head: input.checkout_head,
                delivered_pr: input.delivered_pr,
                reason: input.reason,
                disposed_at: input.disposed_at.clone(),
            });
        }
        self.advance_updated_at(input.disposed_at);
        Ok(())
    }

    fn resolve_disposition_binding(
        &self,
        id: &DecisionId,
    ) -> Result<(String, HerdrId), StoreError> {
        let mut active = self.planning.executions.iter().filter(|(_, execution)| {
            execution.decision_id == id.as_str() && execution.submitted && execution.verified
        });
        if let Some((work, execution)) = active.next() {
            if active.next().is_some() {
                return Err(StoreError::InvalidCombination {
                    reason: "explicit review disposition has ambiguous execution bindings",
                });
            }
            let bound = HerdrId::parse(&execution.terminal_id).map_err(|_| {
                StoreError::InvalidCombination {
                    reason: "invalid execution terminal identity",
                }
            })?;
            return Ok((work.clone(), bound));
        }
        let mut retained = self.planning.session_cleanups.iter().filter(|(_, record)| {
            !record.closed
                && record
                    .retained
                    .as_ref()
                    .is_some_and(|retained| retained.decision_id == id.as_str())
        });
        if let Some((term, record)) = retained.next() {
            if retained.next().is_some() {
                return Err(StoreError::InvalidCombination {
                    reason: "explicit review disposition has ambiguous retained bindings",
                });
            }
            let bound = HerdrId::parse(term).map_err(|_| StoreError::InvalidCombination {
                reason: "invalid cleanup terminal identity",
            })?;
            return Ok((record.work_id.clone(), bound));
        }
        Err(StoreError::InvalidCombination {
            reason: "explicit review disposition requires an open verified review execution",
        })
    }
}
