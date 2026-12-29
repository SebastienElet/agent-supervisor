use agent_supervisor_domain::{EventId, HerdrId, Timestamp};

use super::MachineState;
use crate::{
    planning::DirectReviewStop,
    store::{DecisionId, DeliveryChannel, StoreError},
};

impl MachineState {
    /// Records an explicit stop for a supervisor-managed direct review bound to a verified
    /// session.
    ///
    /// Duplicate stops for the same decision and terminal are idempotent.
    ///
    /// # Errors
    /// Returns [`StoreError`] when the decision is missing, not a tracked direct review, already
    /// has an observed verdict, lacks a matching verified execution, or conflicts with an
    /// existing stop record.
    pub fn record_direct_review_stop(
        &mut self,
        id: &DecisionId,
        terminal: Option<&HerdrId>,
        now: Timestamp,
    ) -> Result<(), StoreError> {
        let decision = self
            .find_decision(id)
            .ok_or_else(|| StoreError::DecisionNotFound { id: id.to_string() })?
            .clone();
        if decision.kind().as_str() != "review_requested"
            || decision.delivery_channel() != Some(DeliveryChannel::Direct)
        {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review stop requires a direct review decision",
            });
        }
        let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review stop requires a pull request head decision",
            });
        };
        let review =
            self.planning
                .direct_reviews
                .get(event)
                .ok_or(StoreError::InvalidCombination {
                    reason: "decision has no tracked direct review state",
                })?;
        if review.verdict_observed {
            return Err(StoreError::InvalidCombination {
                reason: "direct review verdict is already observed",
            });
        }
        if review.disposition.is_some() {
            return Err(StoreError::InvalidCombination {
                reason: "direct review already has an explicit follow-up disposition",
            });
        }
        let existing_stop = review.stopped.clone();
        let Some((work_id, bound_terminal)) =
            self.resolve_stop_binding(id, terminal, existing_stop.as_ref())?
        else {
            return Ok(());
        };
        if let Some(requested) = terminal
            && requested != &bound_terminal
        {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review stop terminal does not match bound session",
            });
        }
        if let Some(cleanup) = self.planning.session_cleanups.get(bound_terminal.as_str())
            && cleanup.work_id != work_id
        {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review stop workspace binding does not match execution",
            });
        }
        if let Some(existing) = existing_stop {
            if existing.decision_id == *id && existing.terminal_id == bound_terminal {
                return Ok(());
            }
            return Err(StoreError::InvalidCombination {
                reason: "a different explicit stop is already recorded for this review",
            });
        }
        if !decision.status().is_active() {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review stop requires an active direct review decision",
            });
        }
        if &now < decision.created_at() {
            return Err(StoreError::InvalidCombination {
                reason: "explicit review stop timestamp precedes review decision",
            });
        }
        if let Some(review) = self.planning.direct_reviews.get_mut(event) {
            review.stopped = Some(DirectReviewStop {
                decision_id: id.clone(),
                terminal_id: bound_terminal,
                stopped_at: now.clone(),
            });
        }
        self.advance_updated_at(now);
        Ok(())
    }

    fn resolve_stop_binding(
        &self,
        id: &DecisionId,
        terminal: Option<&HerdrId>,
        existing_stop: Option<&DirectReviewStop>,
    ) -> Result<Option<(String, HerdrId)>, StoreError> {
        let mut active = self.planning.executions.iter().filter(|(_, execution)| {
            execution.decision_id == id.as_str() && execution.submitted && execution.verified
        });
        if let Some((work, execution)) = active.next() {
            if active.next().is_some() {
                return Err(StoreError::InvalidCombination {
                    reason: "explicit review stop has ambiguous execution bindings",
                });
            }
            let bound = HerdrId::parse(&execution.terminal_id).map_err(|_| {
                StoreError::InvalidCombination {
                    reason: "invalid execution terminal identity",
                }
            })?;
            return Ok(Some((work.clone(), bound)));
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
                    reason: "explicit review stop has ambiguous retained bindings",
                });
            }
            let bound = HerdrId::parse(term).map_err(|_| StoreError::InvalidCombination {
                reason: "invalid cleanup terminal identity",
            })?;
            return Ok(Some((record.work_id.clone(), bound)));
        }
        if let Some(existing) = existing_stop
            && existing.decision_id == *id
        {
            if let Some(requested) = terminal
                && requested != &existing.terminal_id
            {
                return Err(StoreError::InvalidCombination {
                    reason: "explicit review stop terminal does not match bound session",
                });
            }
            return Ok(None);
        }
        Err(StoreError::InvalidCombination {
            reason: "explicit review stop requires a verified review execution",
        })
    }
}
