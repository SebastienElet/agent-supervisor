use std::collections::BTreeSet;

use agent_supervisor_domain::Timestamp;

use crate::store::{DecisionRecord, MachineStateInput, StoreError};

pub(super) fn validate_machine_state_input(input: &MachineStateInput) -> Result<(), StoreError> {
    if input.schema_version != super::STATE_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: input.schema_version,
            expected: super::STATE_SCHEMA_VERSION,
        });
    }
    for (adapter_key, snapshot) in &input.adapters {
        if *adapter_key != snapshot.adapter() {
            return Err(StoreError::InvalidCombination {
                reason: "adapter map key must match adapter_result.adapter",
            });
        }
    }

    let mut seen_ids = BTreeSet::new();
    validate_decision_bucket(
        &input.decisions,
        &input.updated_at,
        &mut seen_ids,
        |d| d.status().is_active(),
        "active decisions list may only contain pending, sent, or claimed decisions",
        "decision updated_at cannot exceed machine state updated_at",
    )?;
    validate_decision_bucket(
        &input.history,
        &input.updated_at,
        &mut seen_ids,
        |d| d.status().is_terminal(),
        "history may only contain handled or obsolete decisions",
        "historical decision updated_at cannot exceed machine state updated_at",
    )?;

    validate_planning(&input.planning, &input.updated_at)?;
    input.lifecycles.validate(&input.updated_at)
}

fn validate_decision_bucket<'a>(
    bucket: &'a [DecisionRecord],
    state_updated_at: &Timestamp,
    seen_ids: &mut BTreeSet<&'a crate::store::DecisionId>,
    status_ok: impl Fn(&DecisionRecord) -> bool,
    status_reason: &'static str,
    timestamp_reason: &'static str,
) -> Result<(), StoreError> {
    for decision in bucket {
        if !status_ok(decision) {
            return Err(StoreError::InvalidCombination {
                reason: status_reason,
            });
        }
        if decision.updated_at() > state_updated_at {
            return Err(StoreError::InvalidCombination {
                reason: timestamp_reason,
            });
        }
        if !seen_ids.insert(decision.id()) {
            return Err(StoreError::DuplicateDecision {
                id: decision.id().to_string(),
            });
        }
    }
    Ok(())
}

fn validate_planning(
    planning: &crate::planning::PlanState,
    updated_at: &Timestamp,
) -> Result<(), StoreError> {
    if planning.ci_attempts.values().any(|attempts| *attempts > 2) {
        return Err(StoreError::InvalidCombination {
            reason: "CI fix attempts exceed the two-attempt limit",
        });
    }
    for (work, execution) in &planning.executions {
        if !execution.valid_binding(work, planning.profiled_work.contains(work), updated_at) {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted workflow execution",
            });
        }
    }
    for record in planning.session_cleanups.values() {
        if let Some(retained) = &record.retained
            && !retained.valid_binding(&record.work_id, updated_at)
        {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted retained cleanup execution",
            });
        }
    }
    if planning.wakeups.iter().any(|at| at > updated_at) {
        return Err(StoreError::InvalidCombination {
            reason: "planning wake-up cannot exceed machine state timestamp",
        });
    }
    for (event, review) in &planning.direct_reviews {
        if let Some(continuation) = &review.continuation {
            if &continuation.authorized_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "direct review continuation timestamp cannot exceed machine state timestamp",
                });
            }
            crate::control::validate_review_answer(&continuation.answer)?;
        }
        if let Some(stopped) = &review.stopped {
            if review.verdict_observed {
                return Err(StoreError::InvalidCombination {
                    reason: "direct review cannot have both an observed verdict and an explicit stop",
                });
            }
            if &stopped.stopped_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "direct review stop timestamp cannot exceed machine state timestamp",
                });
            }
        }
        if let Some(disposition) = &review.disposition {
            if review.stopped.is_some() {
                return Err(StoreError::InvalidCombination {
                    reason: "direct review cannot have both an explicit stop and a follow-up disposition",
                });
            }
            if &disposition.disposed_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "direct review disposition timestamp cannot exceed machine state timestamp",
                });
            }
            if let Some(delivered_pr) = &disposition.delivered_pr {
                let agent_supervisor_domain::EventId::PullRequestHead { pr, .. } = event else {
                    return Err(StoreError::InvalidCombination {
                        reason: "direct review disposition requires a pull request head event",
                    });
                };
                if delivered_pr.forge() != pr.forge()
                    || !delivered_pr
                        .repository()
                        .as_str()
                        .eq_ignore_ascii_case(pr.repository().as_str())
                    || delivered_pr == pr
                {
                    return Err(StoreError::InvalidCombination {
                        reason: "direct review disposition delivered_pr must name another pull request in the same repository",
                    });
                }
            }
        }
    }
    for validation in planning.worktree_collisions.values() {
        if !validation.valid_binding() {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted worktree collision state",
            });
        }
    }
    for (work, validation) in &planning.post_merge_validations {
        if !validation.valid_binding(work) {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted post-merge validation state",
            });
        }
    }
    for (pool, circuit) in &planning.provider_circuits {
        circuit
            .validate(pool, updated_at)
            .map_err(|_| StoreError::InvalidCombination {
                reason: "invalid persisted provider circuit state",
            })?;
    }
    Ok(())
}
