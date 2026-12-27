use agent_supervisor_domain::{AgentStatus, EventId, NonEmptyText, Timestamp, find_ticket, sha256};
use agent_supervisor_process::herdr::{DispatchSnapshot, HerdrSnapshot};
use agent_supervisor_store::{
    incidents::Evidence,
    planning::Execution,
    store::{DecisionId, DecisionKind, DecisionRecord, HumanDecisionContext, MachineState},
};

use super::{
    herdr,
    recovery::{bitbucket_skipped_for_poll_interval, has_confirmed_missing_pr},
};
use crate::run::{FinishedWithoutPrAction, RunError};

pub(super) const FINISHED_WITHOUT_PR_KIND: &str = "finished_without_pr";
const FINISHED_WITHOUT_PR_PREFIX: &str = "finished_without_pr-";
pub(super) const RESUMED_WORKING_REASON: &str = "Bound Herdr session resumed working";
pub(super) const NEWER_TURN_REASON: &str =
    "Bound Herdr session completed a newer turn; reconfirming completion";
pub(super) const SESSION_INACTIVE_REASON: &str = "Workflow session is no longer active";

fn finished_without_pr_alert_id(
    state: &MachineState,
    work: &str,
    execution: &Execution,
) -> Result<DecisionId, RunError> {
    use std::fmt::Write as _;

    let visits = state
        .planning()
        .step_visits
        .get(&format!("{work}:{}:{}", execution.workflow, execution.step))
        .copied()
        .unwrap_or(0);
    let mut payload = Vec::new();
    payload.extend_from_slice(FINISHED_WITHOUT_PR_KIND.as_bytes());
    payload.push(0);
    payload.extend_from_slice(work.as_bytes());
    payload.push(0);
    payload.extend_from_slice(execution.decision_id.as_bytes());
    payload.push(0);
    payload.extend_from_slice(execution.terminal_id.as_bytes());
    payload.push(0);
    if let Some(completion) = execution.completion.as_ref() {
        payload.extend_from_slice(completion.completion_seq.to_string().as_bytes());
        payload.push(0);
        payload.extend_from_slice(completion.observed_at.as_str().as_bytes());
    } else {
        payload.push(0);
    }
    payload.push(0);
    payload.extend_from_slice(visits.to_string().as_bytes());
    let digest = sha256(&payload);
    let mut id = String::with_capacity(FINISHED_WITHOUT_PR_PREFIX.len() + 32);
    id.push_str(FINISHED_WITHOUT_PR_PREFIX);
    for byte in digest.iter().take(16) {
        let _ = write!(id, "{byte:02x}");
    }
    DecisionId::parse(id).map_err(RunError::Store)
}

pub fn matches_finished_without_pr_alert(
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
    if state
        .decisions()
        .iter()
        .any(|decision| matches_finished_without_pr_alert(state, work, execution, decision))
    {
        return Ok(());
    }
    let id = finished_without_pr_alert_id(state, work, execution)?;
    if state.find_decision(&id).is_none() {
        let kind = DecisionKind::parse(FINISHED_WITHOUT_PR_KIND).map_err(RunError::Store)?;
        let decision = DecisionRecord::new_pending(
            id.clone(),
            kind,
            origin.event_ids().to_vec(),
            NonEmptyText::parse("Agent stopped before publishing the expected pull request")
                .map_err(RunError::Validation)?,
            now.clone(),
        )
        .map_err(RunError::Store)?;
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
        let context = HumanDecisionContext {
            work_id: NonEmptyText::parse(work).map_err(RunError::Validation)?,
            question: state.take_agent_question(origin.id()),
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

pub(super) fn resolve_missing_pr_incident(state: &mut MachineState, work: &str, now: &Timestamp) {
    let is_missing_pr = state
        .planning()
        .incidents
        .active
        .get(work)
        .and_then(|id| state.planning().incidents.incidents.get(id))
        .is_some_and(|incident| incident.evidence == Evidence::MissingPullRequest);
    if is_missing_pr {
        state.planning_mut().incidents.resolve(work, now);
    }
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

fn evaluate_bound_session(
    state: &MachineState,
    work: &str,
    execution: &Execution,
    session: Option<(AgentStatus, Option<u64>)>,
) -> FinishedWithoutPrAction {
    let Some((status, completion_seq)) = session else {
        return FinishedWithoutPrAction::Obsolete {
            reason: SESSION_INACTIVE_REASON.to_owned(),
            work_id: Some(work.to_owned()),
        };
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
            let bitbucket_skipped = bitbucket_skipped_for_poll_interval(state.adapters());
            if state
                .adapters()
                .values()
                .flat_map(agent_supervisor_domain::AdapterResult::tickets)
                .any(|ticket| {
                    ticket.key().as_str() == work
                        && (ticket.forge_pull_requests_unavailable()
                            || (ticket.tracker() == agent_supervisor_domain::Tracker::Linear
                                && bitbucket_skipped)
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
        return FinishedWithoutPrAction::Obsolete {
            reason: SESSION_INACTIVE_REASON.to_owned(),
            work_id: None,
        };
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
        Some(AgentStatus::Done | AgentStatus::Idle) | None => FinishedWithoutPrAction::Deliver,
    }
}
