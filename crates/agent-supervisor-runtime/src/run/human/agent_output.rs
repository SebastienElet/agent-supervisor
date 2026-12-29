mod extract;
mod redact;
#[cfg(test)]
mod tests;

pub use extract::redact_question;

use std::collections::BTreeMap;

use agent_supervisor_domain::AgentStatus;
use agent_supervisor_process::herdr::{AgentSnapshot, HerdrSnapshot};
use agent_supervisor_store::{
    planning::Execution,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState},
};

use crate::run::{HerdrSource, KIND_FINISHED_WITHOUT_PR, PassInputs, RunError};
use extract::{AgentKind, asks_for_input, extract_message};

pub(in crate::run) fn backfill_questions(
    state: &mut MachineState,
    inputs: &PassInputs,
    herdr: &dyn HerdrSource,
) -> Result<(), RunError> {
    let mut messages = BTreeMap::new();
    let mut updates = Vec::new();
    for decision in state.decisions() {
        let skip = [
            !decision.is_operator_notification(),
            decision.kind().as_str() == super::REVIEW_REQUESTED,
            !matches!(
                decision.status(),
                DecisionStatus::Pending | DecisionStatus::Sent | DecisionStatus::AwaitingHuman
            ),
        ]
        .into_iter()
        .any(std::convert::identity);
        if skip {
            continue;
        }
        let Some(context) = decision
            .human_context()
            .filter(|context| context.question.is_none())
        else {
            continue;
        };
        let Some(agent) = linked_agent(state, &inputs.herdr_snapshot, decision) else {
            continue;
        };
        let Some(kind) = agent
            .agent()
            .and_then(|kind| AgentKind::from_name(kind.as_str()))
        else {
            continue;
        };
        let cached = state
            .planning()
            .executions
            .values()
            .find(|exec| exec.terminal_id == agent.terminal_id().as_str())
            .and_then(|exec| DecisionId::parse(&exec.decision_id).ok())
            .and_then(|id| state.find_decision(&id))
            .and_then(DecisionRecord::human_context)
            .and_then(|context| context.question.clone());
        let question = messages.entry(agent.pane_id()).or_insert_with(|| {
            cached.or_else(|| {
                let output = herdr.read_recent_agent_output(agent)?;
                extract_message(kind, &output).filter(|question| asks_for_input(question.as_str()))
            })
        });
        if let Some(question) = question.as_ref().filter(|question| {
            !super::is_known_prerequisite_wait_question(
                state,
                context.work_id.as_str(),
                question.as_str(),
            )
        }) {
            let mut context = context.clone();
            context.question = Some(question.clone());
            updates.push((decision.id().clone(), context));
        }
    }
    for (id, context) in updates {
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run) fn linked_agent<'a>(
    state: &MachineState,
    snapshot: &'a HerdrSnapshot,
    decision: &DecisionRecord,
) -> Option<&'a AgentSnapshot> {
    let matches = |agent: &&AgentSnapshot| {
        matches!(
            agent.status(),
            AgentStatus::Idle | AgentStatus::Done | AgentStatus::Blocked
        ) && !snapshot.is_workspace_unresolved(agent.workspace_id())
    };
    let mut anchors = decision.event_ids().iter().filter_map(|event| {
        event
            .herdr()
            .map(|(terminal_id, _, seq)| (terminal_id, seq))
    });
    let agents = snapshot.agents().iter().filter(matches);
    if let Some((terminal, sequence)) = anchors.next() {
        return (!anchors.any(|anchor| anchor != (terminal, sequence)))
            .then(|| {
                agents.into_iter().find(|agent| {
                    agent.terminal_id() == terminal && agent.state_change_seq() == sequence
                })
            })
            .flatten();
    }
    let mut bindings = state
        .planning()
        .executions
        .values()
        .filter(|execution| matches_execution(state, execution, decision));
    let execution = bindings.next()?;
    bindings.next().is_none().then(|| {
        agents.into_iter().find(|agent| {
            agent.terminal_id().as_str() == execution.terminal_id
                && (decision.kind().as_str() != KIND_FINISHED_WITHOUT_PR
                    || matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
                        && execution.completion.as_ref().is_some_and(|completion| {
                            Some(completion.completion_seq) == agent.completion_seq()
                        }))
        })
    })?
}

fn matches_execution(
    state: &MachineState,
    execution: &Execution,
    decision: &DecisionRecord,
) -> bool {
    let confirmed_if_needed = decision.kind().as_str() != KIND_FINISHED_WITHOUT_PR
        || execution.completion.as_ref().is_some_and(|completion| {
            completion.confirmed && &completion.observed_at <= decision.created_at()
        });
    let origin_matches = DecisionId::parse(&execution.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|origin| {
            origin.created_at() <= decision.created_at()
                && origin.event_ids() == decision.event_ids()
        });
    [
        execution.submitted,
        execution.verified,
        confirmed_if_needed,
        origin_matches,
    ]
    .into_iter()
    .all(std::convert::identity)
}

pub(in crate::run) fn observe_questions(
    state: &mut MachineState,
    inputs: &PassInputs,
    herdr: &dyn HerdrSource,
) -> Result<(), RunError> {
    let questions: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.verified && execution.submitted)
        .filter_map(|(work, execution)| {
            let id = DecisionId::parse(&execution.decision_id).ok()?;
            let _ = state.find_decision(&id).filter(|decision| {
                decision
                    .human_context()
                    .is_none_or(|context| context.question.is_none())
            })?;
            let agent = inputs.herdr_snapshot.agents().iter().find(|agent| {
                let status_ready = agent.status() == AgentStatus::Blocked
                    || (matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
                        && agent.completion_seq() > execution.before_completion);
                [
                    agent.terminal_id().as_str() == execution.terminal_id,
                    !inputs
                        .herdr_snapshot
                        .is_workspace_unresolved(agent.workspace_id()),
                    status_ready,
                ]
                .into_iter()
                .all(std::convert::identity)
            })?;
            let kind = AgentKind::from_name(agent.agent()?.as_str())?;
            let question = extract_message(kind, &herdr.read_recent_agent_output(agent)?)?;
            [
                asks_for_input(question.as_str()),
                !super::is_known_prerequisite_wait_question(state, work, question.as_str()),
            ]
            .into_iter()
            .all(std::convert::identity)
            .then_some((id, question))
        })
        .collect();
    for (id, question) in questions {
        state
            .record_agent_question(&id, question)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(in crate::run) fn can_resume_stopped_agent(
    state: &MachineState,
    snapshot: &HerdrSnapshot,
    source: &dyn HerdrSource,
    candidate: &agent_supervisor_planning::Candidate,
) -> bool {
    if !candidate.issue || candidate.resume_authorized {
        return true;
    }
    let execution = state.planning().executions.get(&candidate.work_id);
    let Some(agent) = snapshot.agents().iter().find(|agent| {
        execution.is_some_and(|execution| agent.terminal_id().as_str() == execution.terminal_id)
            || agent
                .issue_key()
                .is_some_and(|key| key.as_str() == candidate.work_id)
                && (agent.completion_seq().is_some() || agent.status() == AgentStatus::Blocked)
    }) else {
        return true;
    };
    let all_deps_completed = !candidate.dependencies.is_empty()
        && candidate
            .dependencies
            .iter()
            .all(|dep| dep.resolution == agent_supervisor_domain::DependencyResolution::Completed);
    let resolved_blockers: Vec<String> = if all_deps_completed {
        candidate
            .dependencies
            .iter()
            .map(|dep| dep.key.clone())
            .collect()
    } else {
        Vec::new()
    };
    matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
        && agent
            .agent()
            .and_then(|kind| AgentKind::from_name(kind.as_str()))
            .and_then(|kind| extract_message(kind, &source.read_recent_agent_output(agent)?))
            .is_some_and(|message| {
                !asks_for_input(message.as_str())
                    || super::is_prerequisite_wait_question(message.as_str(), &resolved_blockers)
            })
}
