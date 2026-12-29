use agent_supervisor_domain::{AdapterResult, AgentStatus, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::{AgentSnapshot, DispatchSnapshot, HerdrSnapshot};
use agent_supervisor_store::store::{DecisionId, DecisionStatus, MachineState};

use super::{
    super::{
        finish_alerts::{
            FINISHED_WITHOUT_PR_KIND, RESUMED_WORKING_REASON, SESSION_INACTIVE_REASON,
            holds_operator_question, matches_finished_without_pr_alert,
            retire_finished_without_pr_alerts,
        },
        herdr, is_delivered_direct_review,
        start_alerts::{START_UNVERIFIED_KIND, matches_start_unverified_alert},
    },
    retained::prune_retained_cleanups,
};
use crate::run::RunError;

pub(in crate::run::dispatch) fn prune_dispatch_snapshot(
    state: &mut MachineState,
    snapshot: &DispatchSnapshot,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    prune(state, now, |terminal| {
        herdr::session_status(snapshot, terminal)
    })
}

pub(in crate::run) fn prune_bindings(
    state: &mut MachineState,
    snapshot: &HerdrSnapshot,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    prune(state, now, |terminal| {
        snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == terminal && agent.agent().is_some())
            .map(AgentSnapshot::status)
    })
}

pub(in crate::run::dispatch) fn prune(
    state: &mut MachineState,
    now: &Timestamp,
    session_status: impl Fn(&str) -> Option<AgentStatus>,
) -> Result<Vec<DecisionId>, RunError> {
    let dead: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            !execution.submitted || session_status(&execution.terminal_id).is_none()
        })
        .map(|(work, execution)| (work.clone(), execution.clone()))
        .collect();
    let mut retired = Vec::new();
    for (work, execution) in dead {
        state.planning_mut().executions.remove(&work);
        if let Some(origin) = state
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == execution.decision_id)
            && !is_delivered_direct_review(origin)
            && origin.status() != DecisionStatus::AwaitingHuman
            && (origin.status() != DecisionStatus::Pending || execution.submitted)
        {
            retired.push((origin.id().clone(), SESSION_INACTIVE_REASON));
        }
    }
    prune_retained_cleanups(state, &session_status);
    let resumed: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            execution.verified
                && session_status(&execution.terminal_id) == Some(AgentStatus::Working)
        })
        .map(|(work, execution)| (work.clone(), execution.clone()))
        .collect();
    let mut retired_ids = Vec::new();
    for (work, execution) in resumed {
        retired_ids.extend(retire_finished_without_pr_alerts(
            state,
            &work,
            &execution,
            now,
            RESUMED_WORKING_REASON,
        )?);
        if let Some(current) = state.planning_mut().executions.get_mut(&work) {
            current.clear_completion_observation();
        }
    }
    for decision in state.decisions().iter().filter(|decision| {
        [START_UNVERIFIED_KIND, FINISHED_WITHOUT_PR_KIND].contains(&decision.kind().as_str())
    }) {
        let live = state.planning().executions.iter().any(|(work, execution)| {
            match decision.kind().as_str() {
                START_UNVERIFIED_KIND => {
                    !execution.verified
                        && matches_start_unverified_alert(state, work, execution, decision)
                }
                FINISHED_WITHOUT_PR_KIND => {
                    matches_finished_without_pr_alert(state, work, execution, decision)
                        && execution.verified
                        && session_status(&execution.terminal_id) != Some(AgentStatus::Working)
                        && state
                            .adapters()
                            .values()
                            .flat_map(AdapterResult::tickets)
                            .all(|ticket| {
                                ticket.key().as_str() != work
                                    || ticket.state().is_open_for_work()
                                        && !ticket.has_open_pull_request()
                                        && ticket.scheduling().linked_pull_requests.is_empty()
                            })
                }
                _ => false,
            }
        });
        if !live && !holds_operator_question(decision) {
            retired.push((decision.id().clone(), SESSION_INACTIVE_REASON));
        }
    }
    retire_decisions(state, now, retired, &mut retired_ids)?;
    Ok(retired_ids)
}

fn retire_decisions(
    state: &mut MachineState,
    now: &Timestamp,
    retired: Vec<(DecisionId, &str)>,
    retired_ids: &mut Vec<DecisionId>,
) -> Result<(), RunError> {
    for (id, reason) in retired {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(
                    &id,
                    now.clone(),
                    NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
            retired_ids.push(id);
        }
    }
    Ok(())
}
