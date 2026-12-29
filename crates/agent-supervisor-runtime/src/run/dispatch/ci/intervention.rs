use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_forge::dispatch::DispatchForgePort;
use agent_supervisor_process::herdr::{AgentStatus, HerdrSnapshot};
use agent_supervisor_store::store::{
    DecisionRecord, DecisionStatus, MachineState, RunLock, RunMode,
};

use super::{
    super::{
        DispatchConfig,
        ci_logs::{check_fingerprint, classify_check_run, log_unavailable_partial_error},
        error,
        notifications::NotificationDispatch,
        workflow,
    },
    FailureClass, MAX_CI_FIX_ATTEMPTS, decision_check_id, decision_pull_request,
    decision_recorded_head, is_failing_check,
};
use crate::{
    plan::PlanPolicy,
    run::{
        CiInterventionAction, KIND_CI_FAILURE, KIND_CI_INTERVENTION, RunError, WakeupDispatcher,
    },
};

pub(in crate::run::dispatch) fn evaluate_intervention(
    config: &DispatchConfig,
    forge: &dyn DispatchForgePort,
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    eligible: &[DecisionRecord],
) -> Result<CiInterventionAction, RunError> {
    let Some(pr) = decision_pull_request(decision, state) else {
        return Ok(CiInterventionAction::Obsolete {
            reason: "pull request is no longer open".to_owned(),
        });
    };
    let Some(ci_id) = decision_check_id(decision) else {
        return Ok(CiInterventionAction::Obsolete {
            reason: "ci_intervention decision lacks a CI run event".to_owned(),
        });
    };
    let expected_head = pr.head_sha().as_str();
    let check = forge
        .view_check_run(pr.repository(), expected_head, ci_id.as_str())
        .map_err(error)?;
    let current_head = forge
        .view_pull_request_head(pr.repository(), pr.number().get())
        .map_err(error)?;
    if decision_recorded_head(decision).is_some_and(|head| head != expected_head)
        || current_head.as_deref() != Some(expected_head)
        || check.head_sha.as_deref() != Some(expected_head)
    {
        return Ok(CiInterventionAction::Obsolete {
            reason: "CI failure belongs to an earlier PR head".to_owned(),
        });
    }
    if !is_failing_check(&check) {
        return Ok(CiInterventionAction::Obsolete {
            reason: "CI failure is no longer failing on the current PR head".to_owned(),
        });
    }
    let attempts = state
        .planning()
        .ci_attempts
        .get(&pr.key().to_string())
        .copied()
        .unwrap_or(0);
    if attempts >= MAX_CI_FIX_ATTEMPTS {
        return Ok(CiInterventionAction::Deliver);
    }
    if !workflow::can_locally_handle_ci_failed(config, policy, pr, state)? {
        return Ok(CiInterventionAction::Deliver);
    }
    let work_id = crate::run::planning::pr_work_id(&pr.key().to_string(), state);
    let active_local_execution =
        state
            .planning()
            .executions
            .get(&work_id)
            .is_some_and(|execution| {
                herdr.agents().iter().any(|agent| {
                    agent.terminal_id().as_str() == execution.terminal_id
                        && (!execution.verified
                            || [AgentStatus::Working, AgentStatus::Unknown]
                                .contains(&agent.status()))
                })
            });
    let pending_local_ci_failure = eligible.iter().any(|other| {
        other.id() != decision.id()
            && other.status() == DecisionStatus::Pending
            && other.kind().as_str() == KIND_CI_FAILURE
            && decision_pull_request(other, state)
                .is_some_and(|other_pr| other_pr.key() == pr.key())
    });
    if active_local_execution || pending_local_ci_failure {
        return Ok(CiInterventionAction::SuppressLocallyHandled);
    }
    let fingerprint = check_fingerprint(pr, expected_head, ci_id.as_str());
    let cached_diagnostic = state
        .planning()
        .ci_log_diagnostics
        .get(&fingerprint)
        .map(String::as_str);
    let classification = classify_check_run(forge, pr, ci_id.as_str(), &check, cached_diagnostic);
    match classification.class {
        FailureClass::Code => Ok(CiInterventionAction::SuppressLocallyHandled),
        FailureClass::Infrastructure | FailureClass::Unknown => {
            if classification.newly_recorded
                && let Some(diagnostic) = classification.log_diagnostic
            {
                Ok(CiInterventionAction::DeliverLogUnavailable {
                    fingerprint,
                    diagnostic,
                })
            } else {
                Ok(CiInterventionAction::Deliver)
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CI intervention recheck updates state, diagnostics and summary under the run lock"
)]
pub(in crate::run::dispatch) fn recheck_ci_interventions(
    lock: &RunLock,
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    now: &Timestamp,
    dispatcher: &dyn WakeupDispatcher,
    plan_policy: &PlanPolicy,
    eligible: &[DecisionRecord],
    summary: &mut NotificationDispatch,
) -> Result<(), RunError> {
    if state.mode() != RunMode::Live {
        return Ok(());
    }
    let mut state_dirty = false;
    for decision in eligible
        .iter()
        .filter(|decision| decision.kind().as_str() == KIND_CI_INTERVENTION)
    {
        match dispatcher.evaluate_ci_intervention(decision, state, herdr, plan_policy, eligible)? {
            CiInterventionAction::Obsolete { reason } => {
                state
                    .mark_decision_obsolete(
                        decision.id(),
                        now.clone(),
                        NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
                summary.obsoleted_decisions.push(decision.id().clone());
                state_dirty = true;
            }
            CiInterventionAction::DeliverLogUnavailable {
                fingerprint,
                diagnostic,
            } => {
                let inserted = state
                    .planning_mut()
                    .ci_log_diagnostics
                    .insert(fingerprint, diagnostic.clone())
                    .as_deref()
                    != Some(diagnostic.as_str());
                if inserted {
                    state_dirty = true;
                    if let Some(partial) =
                        log_unavailable_partial_error(state, decision, &diagnostic)?
                        && !summary.partial_errors.contains(&partial)
                    {
                        summary.partial_errors.push(partial);
                    }
                }
            }
            CiInterventionAction::Deliver | CiInterventionAction::SuppressLocallyHandled => {}
        }
    }
    if state_dirty {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}
