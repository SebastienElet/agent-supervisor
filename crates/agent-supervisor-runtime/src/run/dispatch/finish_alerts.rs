use agent_supervisor_domain::{AgentStatus, EventId, NonEmptyText, Timestamp, find_ticket};
use agent_supervisor_process::herdr::{DispatchSnapshot, HerdrSnapshot};
use agent_supervisor_store::{
    planning::Execution,
    store::{DecisionId, DecisionRecord, HumanDecisionContext, MachineState},
};

use super::{herdr, recovery::has_confirmed_missing_pr, start_alerts::execution_alert_id};
use crate::run::{FinishedWithoutPrAction, RunError, build_derived_decision};

pub(super) const FINISHED_WITHOUT_PR_KIND: &str = "finished_without_pr";
const FINISHED_WITHOUT_PR_PREFIX: &str = "finished_without_pr-";
pub(super) const RESUMED_WORKING_REASON: &str = "Bound Herdr session resumed working";
pub(super) const NEWER_TURN_REASON: &str =
    "Bound Herdr session completed a newer turn; reconfirming completion";
pub(super) const SESSION_INACTIVE_REASON: &str = "Workflow session is no longer active";

pub(super) fn holds_operator_question(decision: &DecisionRecord) -> bool {
    decision.kind().as_str() == FINISHED_WITHOUT_PR_KIND
        && decision
            .human_context()
            .is_some_and(|context| context.question.is_some())
}

fn finished_without_pr_alert_id(
    state: &MachineState,
    work: &str,
    execution: &Execution,
) -> Result<DecisionId, RunError> {
    let completion_seq = execution
        .completion
        .as_ref()
        .map(|completion| completion.completion_seq.to_string());
    let observed_at = execution
        .completion
        .as_ref()
        .map_or("", |completion| completion.observed_at.as_str());
    execution_alert_id(
        state,
        FINISHED_WITHOUT_PR_KIND,
        FINISHED_WITHOUT_PR_PREFIX,
        work,
        execution,
        (completion_seq.as_deref().unwrap_or(""), observed_at),
    )
}

pub(crate) fn matches_finished_without_pr_alert(
    state: &MachineState,
    work: &str,
    execution: &Execution,
    decision: &DecisionRecord,
) -> bool {
    if decision.kind().as_str() != FINISHED_WITHOUT_PR_KIND {
        return false;
    }
    if finished_without_pr_alert_id(state, work, execution)
        .ok()
        .as_ref()
        == Some(decision.id())
    {
        return true;
    }
    DecisionId::parse(&execution.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|origin| origin.event_ids() == decision.event_ids())
}

pub(super) fn alert_finished_without_pr(
    state: &mut MachineState,
    work: &str,
    execution: &Execution,
    origin: &DecisionRecord,
    now: &Timestamp,
) -> Result<(), RunError> {
    if state.decisions().iter().any(|decision| {
        matches_finished_without_pr_alert(state, work, execution, decision)
            || decision.status() == agent_supervisor_store::store::DecisionStatus::Pending
                && decision.kind().as_str() == crate::run::evaluate::KIND_ISSUE_START
                && decision.event_ids() == origin.event_ids()
    }) {
        return Ok(());
    }
    let id = finished_without_pr_alert_id(state, work, execution)?;
    if state.find_decision(&id).is_none() {
        let decision = build_derived_decision(
            id.clone(),
            FINISHED_WITHOUT_PR_KIND,
            origin,
            "Agent stopped before publishing the expected pull request",
            now,
        )?;
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
        let origin_context = origin.human_context().filter(|ctx| ctx.explicit);
        let context = HumanDecisionContext {
            work_id: NonEmptyText::parse(work).map_err(RunError::Validation)?,
            question: origin_context.and_then(|context| context.question.clone()),
            explicit: origin_context.is_some_and(|context| context.question.is_some()),
        };
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(super) fn retire_finished_without_pr_alerts(
    state: &mut MachineState,
    work: &str,
    execution: &Execution,
    now: &Timestamp,
    reason: &str,
) -> Result<Vec<DecisionId>, RunError> {
    let matching: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| matches_finished_without_pr_alert(state, work, execution, decision))
        .map(|decision| decision.id().clone())
        .collect();
    for alert_id in &matching {
        state
            .mark_decision_obsolete(
                alert_id,
                now.clone(),
                NonEmptyText::parse(reason).map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
    }
    Ok(matching)
}

pub(in crate::run) fn bound_session_status(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    decision: &DecisionRecord,
) -> Option<AgentStatus> {
    if decision.kind().as_str() != FINISHED_WITHOUT_PR_KIND {
        return None;
    }
    if let Some((_, execution)) = state
        .planning()
        .executions
        .iter()
        .find(|(work, execution)| {
            matches_finished_without_pr_alert(state, work, execution, decision)
        })
    {
        return herdr
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == execution.terminal_id)
            .map(agent_supervisor_process::herdr::AgentSnapshot::status);
    }
    decision.event_ids().iter().find_map(|event| {
        let EventId::Ticket {
            tracker, ticket_id, ..
        } = event
        else {
            return None;
        };
        let ticket = find_ticket(state.adapters(), *tracker, ticket_id)?;
        herdr
            .agents()
            .iter()
            .find(|agent| agent.issue_key() == Some(ticket.key()))
            .map(agent_supervisor_process::herdr::AgentSnapshot::status)
    })
}

fn evaluate_missing_session(state: &MachineState, work: Option<&str>) -> FinishedWithoutPrAction {
    if let Some(work) = work {
        if state
            .adapters()
            .values()
            .flat_map(agent_supervisor_domain::AdapterResult::tickets)
            .any(|ticket| {
                ticket.key().as_str() == work
                    && (ticket.forge_pull_requests_unavailable()
                        || !ticket.scheduling().unresolved_pull_requests.is_empty())
            })
        {
            return FinishedWithoutPrAction::Suppress {
                work_id: Some(work.to_owned()),
                reset_confirmation: false,
            };
        }
        if !has_confirmed_missing_pr(state, work) {
            return FinishedWithoutPrAction::Obsolete {
                reason: "Missing pull request is no longer confirmed".to_owned(),
                work_id: Some(work.to_owned()),
            };
        }
    }
    FinishedWithoutPrAction::Deliver
}

fn evaluate_bound_session(
    state: &MachineState,
    work: &str,
    execution: &Execution,
    session: Option<(AgentStatus, Option<u64>)>,
) -> FinishedWithoutPrAction {
    let Some((status, completion_seq)) = session else {
        return evaluate_missing_session(state, Some(work));
    };
    match status {
        AgentStatus::Working => FinishedWithoutPrAction::Obsolete {
            reason: RESUMED_WORKING_REASON.to_owned(),
            work_id: Some(work.to_owned()),
        },
        AgentStatus::Blocked | AgentStatus::Unknown => FinishedWithoutPrAction::Suppress {
            work_id: Some(work.to_owned()),
            reset_confirmation: true,
        },
        AgentStatus::Done | AgentStatus::Idle => {
            if completion_seq <= execution.before_completion {
                return FinishedWithoutPrAction::Suppress {
                    work_id: Some(work.to_owned()),
                    reset_confirmation: true,
                };
            }
            if execution
                .completion
                .as_ref()
                .is_some_and(|completion| completion_seq != Some(completion.completion_seq))
            {
                return FinishedWithoutPrAction::Obsolete {
                    reason: NEWER_TURN_REASON.to_owned(),
                    work_id: Some(work.to_owned()),
                };
            }
            if !execution.is_completion_confirmed() {
                return FinishedWithoutPrAction::Suppress {
                    work_id: Some(work.to_owned()),
                    reset_confirmation: false,
                };
            }
            if state
                .adapters()
                .values()
                .flat_map(agent_supervisor_domain::AdapterResult::tickets)
                .any(|ticket| {
                    ticket.key().as_str() == work
                        && (ticket.forge_pull_requests_unavailable()
                            || !ticket.scheduling().unresolved_pull_requests.is_empty())
                })
            {
                return FinishedWithoutPrAction::Suppress {
                    work_id: Some(work.to_owned()),
                    reset_confirmation: false,
                };
            }
            if !has_confirmed_missing_pr(state, work) {
                return FinishedWithoutPrAction::Obsolete {
                    reason: "Missing pull request is no longer confirmed".to_owned(),
                    work_id: Some(work.to_owned()),
                };
            }
            FinishedWithoutPrAction::Deliver
        }
    }
}

pub(super) fn recheck_from_dispatch_snapshot(
    decision: &DecisionRecord,
    state: &MachineState,
    snapshot: &DispatchSnapshot,
) -> FinishedWithoutPrAction {
    let Some((work, execution)) = state
        .planning()
        .executions
        .iter()
        .find(|(work, execution)| {
            matches_finished_without_pr_alert(state, work, execution, decision)
        })
    else {
        let work_id = decision
            .human_context()
            .map(|context| context.work_id.as_str());
        return evaluate_missing_session(state, work_id);
    };
    let observed = herdr::session(snapshot, &execution.terminal_id).map(|session| {
        let status = session
            .status
            .parse::<AgentStatus>()
            .unwrap_or(AgentStatus::Unknown);
        (status, session.completion_seq)
    });
    evaluate_bound_session(state, work, execution, observed)
}

pub(in crate::run) fn recheck_from_herdr_snapshot(
    decision: &DecisionRecord,
    state: &MachineState,
    snapshot: &HerdrSnapshot,
) -> FinishedWithoutPrAction {
    if let Some((work, execution)) = state
        .planning()
        .executions
        .iter()
        .find(|(work, execution)| {
            matches_finished_without_pr_alert(state, work, execution, decision)
        })
    {
        let observed = snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == execution.terminal_id)
            .map(|agent| (agent.status(), agent.completion_seq()));
        return evaluate_bound_session(state, work, execution, observed);
    }
    match bound_session_status(state, snapshot, decision) {
        Some(AgentStatus::Working) => FinishedWithoutPrAction::Obsolete {
            reason: RESUMED_WORKING_REASON.to_owned(),
            work_id: None,
        },
        Some(AgentStatus::Blocked | AgentStatus::Unknown) => FinishedWithoutPrAction::Suppress {
            work_id: None,
            reset_confirmation: false,
        },
        Some(AgentStatus::Done | AgentStatus::Idle) | None => {
            let work_id = decision
                .human_context()
                .map(|context| context.work_id.as_str());
            evaluate_missing_session(state, work_id)
        }
    }
}
