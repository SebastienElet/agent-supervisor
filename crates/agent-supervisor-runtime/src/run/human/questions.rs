use agent_supervisor_domain::{
    AdapterId, AdapterResult, DependencyResolution, EventId, PartialErrorScope, Timestamp,
    mentions_ticket_key,
};
use agent_supervisor_store::store::{DecisionId, DecisionRecord, MachineState, StatePaths};

use crate::{
    plan::PlanPolicy,
    run::{
        PassInputs, RunError, build_derived_decision, has_linear_ticket_event, hashed_decision_id,
        mark_decisions_obsolete,
    },
};

pub(super) const AGENT_QUESTION: &str = "agent_question";

fn dependency_keys(
    state: &MachineState,
    work: &str,
    include: impl Fn(DependencyResolution) -> bool,
) -> Vec<String> {
    state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| ticket.key().as_str() == work)
        .flat_map(|ticket| ticket.scheduling().dependencies.iter())
        .filter(|dependency| include(dependency.resolution))
        .map(|dependency| dependency.key.clone())
        .collect()
}

pub(in crate::run) fn unresolved_open_blockers(state: &MachineState, work: &str) -> Vec<String> {
    dependency_keys(state, work, |resolution| {
        resolution == DependencyResolution::Open
    })
}

pub(in crate::run) fn waitable_dependency_keys(state: &MachineState, work: &str) -> Vec<String> {
    dependency_keys(state, work, |resolution| {
        matches!(
            resolution,
            DependencyResolution::Open | DependencyResolution::Completed
        )
    })
}

pub(in crate::run) fn is_prerequisite_wait_question(question: &str, blockers: &[String]) -> bool {
    let lower = question.to_ascii_lowercase();
    let asks_about_waiting = [
        "wait",
        "waiting",
        "pause",
        "defer",
        "hold off",
        "proceed anyway",
        "proceed without",
        "widen",
        "same pr",
        "deliver it",
        "implement it",
        "attendre",
        "patiente",
        "en attente",
        "mettre en pause",
        "reporter",
        "élargir",
        "elargir",
        "même pr",
        "meme pr",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase));
    !blockers.is_empty()
        && asks_about_waiting
        && (blockers.iter().any(|blocker| {
            mentions_ticket_key(question, blocker)
                || blocker
                    .rsplit_once('#')
                    .is_some_and(|(_, number)| mentions_ticket_key(question, &format!("#{number}")))
        }) || [
            "prerequisite",
            "pre-requisite",
            "dependency",
            "dependencies",
            "blocker",
            "blocked by",
            "blocking",
            "upstream",
            "prérequis",
            "prerequis",
            "dépendance",
            "dependance",
            "bloquant",
            "bloqué par",
            "bloque par",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase)))
}

pub(in crate::run) fn should_auto_resolve_wait_question(
    state: &MachineState,
    work: &str,
    question: &str,
) -> bool {
    let blockers = unresolved_open_blockers(state, work);
    is_prerequisite_wait_question(question, &blockers)
}

pub(in crate::run) fn is_known_prerequisite_wait_question(
    state: &MachineState,
    work: &str,
    question: &str,
) -> bool {
    let blockers = waitable_dependency_keys(state, work);
    is_prerequisite_wait_question(question, &blockers)
}

pub(in crate::run) fn auto_resolve_dependency_wait_questions(
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let origin_ids: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter_map(|(work, execution)| {
            let id = DecisionId::parse(&execution.decision_id).ok()?;
            let question = state
                .find_decision(&id)?
                .human_context()?
                .question
                .as_ref()?;
            should_auto_resolve_wait_question(state, work, question.as_str()).then_some(id)
        })
        .collect();
    for id in origin_ids {
        let _ = state.take_agent_question(&id);
    }
    let obsolete: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            matches!(
                decision.kind().as_str(),
                AGENT_QUESTION | "declared_blocked" | crate::run::KIND_FINISHED_WITHOUT_PR
            )
        })
        .filter_map(|decision| {
            let context = decision.human_context()?;
            let question = context.question.as_ref()?;
            let blockers = unresolved_open_blockers(state, context.work_id.as_str());
            is_prerequisite_wait_question(question.as_str(), &blockers).then(|| {
                (
                    decision.id().clone(),
                    format!(
                        "Auto-resolved as wait: waiting on unresolved blocking dependency {}",
                        blockers.join(", ")
                    ),
                )
            })
        })
        .collect();
    mark_decisions_obsolete(state, now, obsolete)
}

pub(in crate::run) fn surface_questions(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut pending = Vec::new();
    for (work, execution) in state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.verified && execution.submitted)
    {
        let Some(origin) = DecisionId::parse(&execution.decision_id)
            .ok()
            .and_then(|id| state.find_decision(&id))
            .filter(|origin| {
                !(origin.kind().as_str() == super::REVIEW_REQUESTED
                    && origin.status().is_terminal())
            })
        else {
            continue;
        };
        let is_review = origin.kind().as_str() == super::REVIEW_REQUESTED;
        let Some((context, question)) = origin.human_context().and_then(|context| {
            (is_review || context.explicit)
                .then(|| {
                    context
                        .question
                        .as_ref()
                        .map(|question| (context, question))
                })
                .flatten()
        }) else {
            continue;
        };
        let agent_available = inputs.herdr_snapshot.agents().iter().any(|agent| {
            agent.terminal_id().as_str() == execution.terminal_id
                && matches!(
                    agent.status(),
                    agent_supervisor_domain::AgentStatus::Blocked
                        | agent_supervisor_domain::AgentStatus::Idle
                        | agent_supervisor_domain::AgentStatus::Done
                )
                && !inputs
                    .herdr_snapshot
                    .is_workspace_unresolved(agent.workspace_id())
        });
        let already_surfaced = state.decisions().iter().any(|decision| {
            (matches!(
                decision.kind().as_str(),
                AGENT_QUESTION | "declared_blocked"
            ) || decision.kind().as_str() == crate::run::KIND_FINISHED_WITHOUT_PR
                && decision.transitions().iter().any(|transition| {
                    transition.to() == agent_supervisor_store::store::DecisionStatus::Sent
                }))
                && decision.event_ids() == origin.event_ids()
                && decision
                    .human_context()
                    .is_some_and(|existing| existing.question == context.question)
        });
        if origin
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
            || work_has_ended(state, work, origin, inputs, policy)
            || !agent_available
            || already_surfaced
            || should_auto_resolve_wait_question(state, work, question.as_str())
        {
            continue;
        }
        let id = hashed_decision_id(
            "agent-question-",
            format!("{}\0{}", origin.id(), question.as_str()).as_bytes(),
        )?;
        if state.find_decision(&id).is_none() {
            let decision = build_derived_decision(
                id,
                AGENT_QUESTION,
                origin,
                "Agent requested an operator decision",
                &inputs.now,
            )?;
            pending.push((decision, context.clone()));
        }
    }
    let mut ids = Vec::new();
    for (decision, context) in pending {
        let id = decision.id().clone();
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
        ids.push(id);
    }
    Ok(ids)
}

pub(in crate::run) fn retire_answered_ticket_questions(
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let mut obsolete = Vec::new();
    let mut clear_origins = Vec::new();
    for (work, execution) in state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.verified && execution.submitted)
    {
        let Some(completion) = execution.completion.as_ref() else {
            continue;
        };
        let Ok(origin_id) = DecisionId::parse(&execution.decision_id) else {
            continue;
        };
        let Some(origin) = state.find_decision(&origin_id) else {
            continue;
        };
        if origin.kind().as_str() == super::REVIEW_REQUESTED {
            continue;
        }
        let origin_question = origin.human_context().and_then(|ctx| ctx.question.as_ref());
        let mut matched_origin_question = false;
        for decision in state.decisions() {
            if decision.kind().as_str() != AGENT_QUESTION {
                continue;
            }
            let same_work = decision
                .human_context()
                .is_some_and(|ctx| ctx.work_id.as_str() == work)
                || decision.event_ids() == origin.event_ids();
            if same_work && decision.created_at() < &completion.observed_at {
                if decision
                    .human_context()
                    .and_then(|ctx| ctx.question.as_ref())
                    == origin_question
                {
                    matched_origin_question = true;
                }
                obsolete.push((
                    decision.id().clone(),
                    "Agent resumed and finished".to_owned(),
                ));
            }
        }
        if matched_origin_question {
            clear_origins.push(origin_id);
        }
    }
    for origin_id in clear_origins {
        let _ = state.take_agent_question(&origin_id);
    }
    mark_decisions_obsolete(state, now, obsolete)
}

pub(in crate::run) fn work_has_ended(
    state: &MachineState,
    work: &str,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> bool {
    if linear_work_has_ended(work, decision, inputs, policy) {
        return true;
    }
    if inputs.degraded.iter().any(|(adapter, degraded)| {
        crate::run::evaluate::closed_work_reason(decision, *adapter, degraded, state.adapters())
            .is_some()
    }) {
        return true;
    }
    if let Ok(crate::run::WorkKey::PullRequest(pr_key)) = work.parse::<crate::run::WorkKey>()
        && inputs.degraded.iter().any(|(adapter, degraded)| {
            adapter.supports_forge(pr_key.forge())
                && !degraded.covers_pr(&pr_key)
                && state
                    .adapters()
                    .values()
                    .flat_map(AdapterResult::pull_requests)
                    .find(|current| current.key() == pr_key)
                    .is_none_or(|current| {
                        current.state() != agent_supervisor_domain::PullRequestState::Open
                    })
        })
    {
        return true;
    }
    inputs.adapter_results.iter().any(|adapter| {
        adapter.tickets().iter().any(|ticket| {
            ticket.key().as_str() == work
                && inputs
                    .degraded
                    .get(&adapter.adapter())
                    .is_some_and(|degraded| {
                        !degraded.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket))
                    })
                && matches!(
                    ticket.state().as_str(),
                    "done" | "completed" | "closed" | "canceled" | "cancelled"
                )
        })
    })
}

pub(super) fn linear_work_has_ended(
    work: &str,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> bool {
    if !has_linear_ticket_event(decision) && policy.linear_target(work).is_none() {
        return false;
    }
    let Some(linear) = inputs
        .adapter_results
        .iter()
        .find(|result| result.adapter() == AdapterId::Linear)
    else {
        return false;
    };
    if let Some(ticket) = linear
        .tickets()
        .iter()
        .find(|ticket| ticket.key().as_str() == work)
    {
        return matches!(
            ticket.state().as_str(),
            "done" | "completed" | "closed" | "canceled" | "cancelled"
        );
    }
    linear.partial_errors().iter().all(|error| {
        !matches!(
            error.scope(),
            PartialErrorScope::Adapter | PartialErrorScope::Ticket { .. }
        )
    })
}

pub(super) fn linked_work<'a>(
    decision: &'a DecisionRecord,
    inputs: &'a PassInputs,
) -> Option<&'a str> {
    decision
        .human_context()
        .map(|context| context.work_id.as_str())
        .or_else(|| {
            decision.event_ids().iter().find_map(|event| {
                let EventId::Herdr { terminal_id, .. } = event else {
                    return None;
                };
                inputs
                    .herdr_snapshot
                    .agents()
                    .iter()
                    .find(|agent| agent.terminal_id() == terminal_id)
                    .and_then(|agent| agent.issue_key())
                    .map(agent_supervisor_domain::TicketKey::as_str)
            })
        })
}
