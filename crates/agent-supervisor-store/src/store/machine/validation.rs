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
    validate_session_cleanups(&planning.session_cleanups, updated_at)?;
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
    validate_dispatch_bindings(planning)?;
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

fn validate_dispatch_bindings(planning: &crate::planning::PlanState) -> Result<(), StoreError> {
    for validation in planning.worktree_collisions.values() {
        if !validation.valid_binding() {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted worktree collision state",
            });
        }
    }
    for (terminal, session_id) in &planning.claude_sessions {
        let valid_token = |value: &str| {
            !value.trim().is_empty()
                && !value.contains('/')
                && !value.contains('\\')
                && !value.contains("..")
                && value.bytes().all(|byte| !byte.is_ascii_control())
        };
        if !valid_token(terminal) || !valid_token(session_id) {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted Claude session binding",
            });
        }
    }
    for work in &planning.unconfirmed_entry_skills {
        let Some(execution) = planning.executions.get(work) else {
            return Err(StoreError::InvalidCombination {
                reason: "unconfirmed entry skill must reference an active execution",
            });
        };
        if !execution.submitted || execution.verified {
            return Err(StoreError::InvalidCombination {
                reason: "unconfirmed entry skill must reference a submitted unverified execution",
            });
        }
    }
    Ok(())
}

fn validate_session_cleanups(
    cleanups: &std::collections::BTreeMap<String, crate::cleanup::SessionCleanup>,
    updated_at: &Timestamp,
) -> Result<(), StoreError> {
    for (terminal, record) in cleanups {
        if let Some(launch) = &record.launch {
            let terminal_runtime = agent_supervisor_domain::HerdrId::parse(terminal)
                .map(|id| id.runtime())
                .ok();
            if launch.workspace.runtime() != launch.runtime
                || launch.root_pane.runtime() != launch.runtime
                || launch.workspace.is_core_pending()
                || launch.root_pane.is_core_pending()
                || terminal_runtime.is_some_and(|runtime| runtime != launch.runtime)
            {
                return Err(StoreError::InvalidCombination {
                    reason: "invalid persisted workspace launch runtime binding",
                });
            }
        }
        if let Some(event) = &record.delivered_event
            && (!matches!(event, agent_supervisor_domain::EventId::Ticket { .. })
                || record.work_id.starts_with("pr:"))
        {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted cleanup delivered ticket event",
            });
        }
        if let Some(resolution) = &record.revision_resolution
            && (!record.closed
                || record.work_id.starts_with("pr:")
                || &resolution.resolved_at > updated_at
                || (resolution.resolution
                    == crate::cleanup::CleanupRevisionResolutionKind::Delivered
                    && record.delivered_event.is_none()))
        {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted cleanup revision resolution",
            });
        }
        if let Some(retained) = &record.retained
            && !retained.valid_binding(&record.work_id, updated_at)
        {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted retained cleanup execution",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use agent_supervisor_domain::Timestamp;

    use crate::{
        planning::{Execution, PlanState},
        store::{MachineState, RunMode},
    };

    #[test]
    fn validates_claude_sessions_and_unconfirmed_entry_skills_bindings()
    -> Result<(), Box<dyn Error>> {
        let now = Timestamp::parse("2026-12-30T10:00:00Z")?;
        let mut state = MachineState::empty(RunMode::Live, now);
        state.planning_mut().claude_sessions.insert(
            "term-1".to_owned(),
            "11111111-2222-4333-8444-555555555555".to_owned(),
        );
        state.planning_mut().executions.insert(
            "pr:github:acme-corp/service#7".to_owned(),
            Execution {
                profile: None,
                decision_id: "review-1".to_owned(),
                workflow: "review".to_owned(),
                step: "inspect".to_owned(),
                terminal_id: "term-1".to_owned(),
                runtime: agent_supervisor_domain::HerdrRuntime::Tui,
                before_seq: 1,
                before_completion: None,
                submitted: true,
                verified: false,
                expects_pr: false,
                completion: None,
            },
        );
        state
            .planning_mut()
            .unconfirmed_entry_skills
            .insert("pr:github:acme-corp/service#7".to_owned());
        let encoded = serde_json::to_string(&state)?;
        let decoded: MachineState = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.planning(), state.planning());

        let mut bad_session = state.clone();
        bad_session
            .planning_mut()
            .claude_sessions
            .insert("term-2".to_owned(), "../escape".to_owned());
        let raw = serde_json::to_string(&bad_session)?;
        assert!(serde_json::from_str::<MachineState>(&raw).is_err());

        let mut orphan_unconfirmed = state.clone();
        orphan_unconfirmed
            .planning_mut()
            .unconfirmed_entry_skills
            .insert("pr:github:acme-corp/service#99".to_owned());
        let raw = serde_json::to_string(&orphan_unconfirmed)?;
        assert!(serde_json::from_str::<MachineState>(&raw).is_err());

        let mut verified_unconfirmed = state;
        if let Some(exec) = verified_unconfirmed
            .planning_mut()
            .executions
            .get_mut("pr:github:acme-corp/service#7")
        {
            exec.verified = true;
        }
        let raw = serde_json::to_string(&verified_unconfirmed)?;
        assert!(serde_json::from_str::<MachineState>(&raw).is_err());

        let _ = PlanState::empty();
        Ok(())
    }
}
