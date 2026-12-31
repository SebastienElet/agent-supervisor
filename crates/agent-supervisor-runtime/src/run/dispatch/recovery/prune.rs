use agent_supervisor_domain::{
    AdapterResult, AgentStatus, HerdrId, HerdrRuntime, NonEmptyText, Timestamp,
};
use agent_supervisor_process::herdr::{AgentSnapshot, DispatchSnapshot, HerdrSnapshot};
use agent_supervisor_store::store::{DecisionId, DecisionStatus, MachineState};

use super::{
    super::{
        finish_alerts::{
            FINISHED_WITHOUT_PR_KIND, RESUMED_WORKING_REASON, SESSION_INACTIVE_REASON,
            alert_finished_without_pr, holds_operator_question, matches_finished_without_pr_alert,
            retire_finished_without_pr_alerts,
        },
        herdr, is_delivered_direct_review,
        start_alerts::{START_UNVERIFIED_KIND, matches_start_unverified_alert},
    },
    finishes::has_confirmed_missing_pr,
    retained::prune_retained_cleanups,
};
use crate::run::RunError;

pub(in crate::run::dispatch) fn prune_dispatch_snapshot(
    state: &mut MachineState,
    snapshot: &DispatchSnapshot,
    now: &Timestamp,
    runtime: HerdrRuntime,
) -> Result<Vec<DecisionId>, RunError> {
    prune(state, now, Some(runtime), |terminal| {
        herdr::session_status(snapshot, terminal)
    })
}

pub(in crate::run) fn prune_bindings(
    state: &mut MachineState,
    snapshot: &HerdrSnapshot,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let tui_down = snapshot.is_runtime_unavailable(HerdrRuntime::Tui);
    let core_down = snapshot.is_runtime_unavailable(HerdrRuntime::Core);
    let runtime_filter = match (tui_down, core_down) {
        (true, true) => return Ok(Vec::new()),
        (true, false) => Some(HerdrRuntime::Core),
        (false, true) => Some(HerdrRuntime::Tui),
        (false, false) => None,
    };
    prune(state, now, runtime_filter, |terminal| {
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
    runtime_filter: Option<HerdrRuntime>,
    session_status: impl Fn(&str) -> Option<AgentStatus>,
) -> Result<Vec<DecisionId>, RunError> {
    let matches_runtime = |rt: HerdrRuntime| runtime_filter.is_none_or(|only| only == rt);
    let dead: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            matches_runtime(execution.runtime)
                && (!execution.submitted || session_status(&execution.terminal_id).is_none())
        })
        .map(|(work, execution)| (work.clone(), execution.clone()))
        .collect();
    let mut retired = Vec::new();
    for (work, execution) in dead {
        state.planning_mut().executions.remove(&work);
        state.planning_mut().unconfirmed_entry_skills.remove(&work);
        let origin = state
            .decisions()
            .iter()
            .chain(state.history().iter())
            .find(|decision| decision.id().as_str() == execution.decision_id)
            .cloned();
        if execution.verified
            && execution.expects_pr
            && execution.completion.is_some()
            && has_confirmed_missing_pr(state, &work)
            && let Some(origin) = origin.as_ref()
        {
            alert_finished_without_pr(state, &work, &execution, origin, now)?;
        }
        if let Some(origin) = origin
            && !is_delivered_direct_review(&origin)
            && origin.status() != DecisionStatus::AwaitingHuman
            && (origin.status() != DecisionStatus::Pending || execution.submitted)
        {
            retired.push((origin.id().clone(), SESSION_INACTIVE_REASON));
        }
    }
    prune_retained_cleanups(state, runtime_filter, &session_status);
    state.planning_mut().claude_sessions.retain(|terminal, _| {
        let rt = HerdrId::parse(terminal).map_or(HerdrRuntime::Tui, |id| id.runtime());
        !matches_runtime(rt) || session_status(terminal).is_some()
    });
    let resumed: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            matches_runtime(execution.runtime)
                && execution.verified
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
        if let Some(only_rt) = runtime_filter
            && state.planning().executions.iter().any(|(work, execution)| {
                execution.runtime != only_rt
                    && (matches_start_unverified_alert(state, work, execution, decision)
                        || matches_finished_without_pr_alert(state, work, execution, decision))
            })
        {
            continue;
        }
        let (live, retire_reason) = alert_liveness(state, decision, &session_status);
        if !live && !holds_operator_question(decision) {
            retired.push((decision.id().clone(), retire_reason));
        }
    }
    retire_decisions(state, now, retired, &mut retired_ids)?;
    Ok(retired_ids)
}

fn alert_liveness(
    state: &MachineState,
    decision: &agent_supervisor_store::store::DecisionRecord,
    session_status: &impl Fn(&str) -> Option<AgentStatus>,
) -> (bool, &'static str) {
    match decision.kind().as_str() {
        START_UNVERIFIED_KIND => (
            state.planning().executions.iter().any(|(work, execution)| {
                !execution.verified
                    && matches_start_unverified_alert(state, work, execution, decision)
            }),
            SESSION_INACTIVE_REASON,
        ),
        FINISHED_WITHOUT_PR_KIND => {
            let matching_exec_working =
                state.planning().executions.iter().any(|(work, execution)| {
                    matches_finished_without_pr_alert(state, work, execution, decision)
                        && session_status(&execution.terminal_id) == Some(AgentStatus::Working)
                });
            let ticket_still_missing_pr = decision
                .human_context()
                .map(|ctx| ctx.work_id.as_str())
                .map_or_else(
                    || {
                        decision.event_ids().iter().all(|event| {
                            let Some((tracker, ticket_id)) = event.ticket() else {
                                return true;
                            };
                            agent_supervisor_domain::find_ticket(
                                state.adapters(),
                                tracker,
                                ticket_id,
                            )
                            .is_none_or(|ticket| {
                                ticket.state().is_open_for_work()
                                    && !ticket.has_open_pull_request()
                                    && ticket.scheduling().linked_pull_requests.is_empty()
                            })
                        })
                    },
                    |work| {
                        state
                            .adapters()
                            .values()
                            .flat_map(AdapterResult::tickets)
                            .all(|ticket| {
                                ticket.key().as_str() != work
                                    || ticket.state().is_open_for_work()
                                        && !ticket.has_open_pull_request()
                                        && ticket.scheduling().linked_pull_requests.is_empty()
                            })
                    },
                );
            let reason = if matching_exec_working {
                RESUMED_WORKING_REASON
            } else {
                "Missing pull request is no longer confirmed"
            };
            (!matching_exec_working && ticket_still_missing_pr, reason)
        }
        _ => (false, SESSION_INACTIVE_REASON),
    }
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
