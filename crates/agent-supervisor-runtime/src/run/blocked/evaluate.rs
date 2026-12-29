use agent_supervisor_domain::{Timestamp, add_duration};
use agent_supervisor_store::store::{DecisionId, DecisionStatus};

use super::{
    BlockedConfig, BlockedEvaluation, BlockedTrackerState, TrackedWork, WorkKey, WorkObservation,
    decisions::{build_blocked_decision, index_observations},
};
use crate::run::{RunError, should_reevaluate_decision};

impl BlockedTrackerState {
    /// Evaluates current observations at `now` against `config` and updates tracked progress.
    ///
    /// # Errors
    /// Returns [`RunError`] on clock regression, duplicate or malformed observations, threshold
    /// timestamp overflow, or decision construction failure.
    pub fn evaluate_observations<FDeferred, FStatus>(
        &mut self,
        now: Timestamp,
        config: BlockedConfig,
        observations: Vec<WorkObservation>,
        is_deferred: FDeferred,
        existing_decision_status: FStatus,
    ) -> Result<BlockedEvaluation, RunError>
    where
        FDeferred: Fn(&WorkKey) -> bool,
        FStatus: Fn(&DecisionId) -> Option<DecisionStatus>,
    {
        if now < self.updated_at {
            return Err(RunError::ClockRegression {
                previous: self.updated_at.clone(),
                current: now,
            });
        }

        let observed = index_observations(observations)?;
        let mut new_decisions = Vec::new();
        let mut obsolete_decisions = Vec::new();

        let vanished_keys: Vec<WorkKey> = self
            .works
            .keys()
            .filter(|key| !observed.contains_key(*key) && !is_deferred(key))
            .cloned()
            .collect();
        for key in vanished_keys {
            if let Some(removed) = self.works.remove(&key)
                && let Some(decision_id) = removed.declared_decision_id
            {
                obsolete_decisions.push((
                    decision_id,
                    format!("work item `{key}` is no longer active"),
                ));
            }
        }

        for (key, obs) in observed {
            if is_deferred(&key) {
                continue;
            }
            let entry = self
                .works
                .entry(key.clone())
                .or_insert_with(|| TrackedWork {
                    progress: obs.progress.clone(),
                    last_progress_at: now.clone(),
                    declared_decision_id: None,
                });
            if now < entry.last_progress_at {
                return Err(RunError::ClockRegression {
                    previous: entry.last_progress_at.clone(),
                    current: now,
                });
            }
            if entry.progress != obs.progress {
                entry.progress = obs.progress;
                entry.last_progress_at = now.clone();
                if let Some(old_id) = entry.declared_decision_id.take() {
                    obsolete_decisions.push((old_id, format!("work item `{key}` made progress")));
                }
                if !entry.progress.reported_blocked() {
                    continue;
                }
            }

            let deadline =
                add_duration(&entry.last_progress_at, config.threshold()).map_err(|_| {
                    RunError::InvalidConfig {
                        reason: "blocked threshold overflows timestamp range",
                    }
                })?;
            if now >= deadline || entry.progress.reported_blocked() {
                if entry.declared_decision_id.is_none() {
                    let decision = build_blocked_decision(
                        &key,
                        &entry.last_progress_at,
                        &entry.progress,
                        config.threshold(),
                        obs.anchor_events,
                        &now,
                    )?;
                    entry.declared_decision_id = Some(decision.id().clone());
                    new_decisions.push(decision);
                }
            } else if let Some(old_id) = &entry.declared_decision_id
                && existing_decision_status(old_id)
                    .is_none_or(|status| should_reevaluate_decision(status, self.mode))
            {
                obsolete_decisions.push((
                    old_id.clone(),
                    format!("work item `{key}` is below the configured blocked threshold"),
                ));
                entry.declared_decision_id = None;
            }
        }

        self.updated_at = now;
        Ok(BlockedEvaluation {
            new_decisions,
            obsolete_decisions,
        })
    }
}
