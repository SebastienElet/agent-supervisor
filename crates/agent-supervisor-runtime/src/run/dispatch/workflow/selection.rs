use agent_supervisor_config::{
    Action, ResolvedWorkflowConfig, Step, StepProfileSelection, WorkflowConfig, WorkflowForge,
    WorkflowResolution,
};
use agent_supervisor_domain::{AdapterResult, PullRequest, PullRequestState};
use agent_supervisor_planning::{Candidate, CandidateKind, RepositoryPolicy, StepTrigger};
use agent_supervisor_store::store::{DecisionRecord, MachineState};

use super::{
    super::{DispatchConfig, DispatchRepository, Execution, ci},
    resolve_workflow,
};
use crate::{
    plan::PlanPolicy,
    run::{RunError, has_linear_ticket_event},
};

pub(in crate::run::dispatch) fn is_linear_ticket(
    decision: Option<&DecisionRecord>,
    candidate: &Candidate,
) -> bool {
    candidate.kind == CandidateKind::LinearIssue || decision.is_some_and(has_linear_ticket_event)
}

pub(super) fn first_unmet_condition<'a>(
    entry: &DispatchRepository,
    candidate: &Candidate,
    decision: Option<&DecisionRecord>,
    step: &'a Step,
) -> Option<&'a str> {
    let expected = if is_linear_ticket(decision, candidate) {
        entry.linear_assignee()
    } else {
        entry.assignee()
    };
    step.when.iter().flatten().find_map(|condition| {
        let allowed = match condition.as_str() {
            "assigned" => expected
                .is_some_and(|assignee| candidate.assignees.iter().any(|item| item == assignee)),
            "structured" => true,
            "open" => candidate.open,
            _ => false,
        };
        (!allowed).then_some(condition.as_str())
    })
}

pub(in crate::run) struct ResolvedCandidateStep {
    pub priority: i64,
    pub workflow: String,
    pub step: String,
    pub action: Option<Action>,
    pub profile_selection: Option<StepProfileSelection>,
}

pub(in crate::run) fn resolved_step_for_candidate(
    resolution: &WorkflowResolution,
    candidate: &Candidate,
    decision: Option<&DecisionRecord>,
    state: &MachineState,
) -> Result<ResolvedCandidateStep, &'static str> {
    let (name, id, step) = selected_step(&resolution.resolved, candidate, decision, state)?;
    Ok(ResolvedCandidateStep {
        priority: step.priority.unwrap_or(0),
        workflow: name.clone(),
        step: id.clone(),
        action: step.action,
        profile_selection: resolution.profile_selection(name, id),
    })
}

pub(in crate::run::dispatch) fn human_step_ready(
    loaded: &WorkflowConfig,
    config: &DispatchConfig,
    candidate: &Candidate,
    decision: &DecisionRecord,
    state: &MachineState,
) -> Result<bool, RunError> {
    let Some(repo) = candidate.repository.as_ref() else {
        return Ok(false);
    };
    let Some(entry) = config.entry(repo) else {
        return Ok(false);
    };
    let resolved = resolve_workflow(loaded, entry, repo)?;
    let Ok((_, _, step)) = selected_step(&resolved, candidate, Some(decision), state) else {
        return Ok(false);
    };
    Ok(step.action == Some(Action::Human)
        && first_unmet_condition(entry, candidate, Some(decision), step).is_none())
}

pub(in crate::run::dispatch) fn selected_step<'a>(
    resolved: &'a ResolvedWorkflowConfig,
    candidate: &Candidate,
    decision: Option<&DecisionRecord>,
    state: &MachineState,
) -> Result<(&'a String, &'a String, &'a Step), &'static str> {
    let event = match candidate.kind {
        CandidateKind::Issue | CandidateKind::LinearIssue => "ticket_ready",
        CandidateKind::CiFix => "ci_failed",
        CandidateKind::Resume => match decision.map(|decision| decision.kind().as_str()) {
            Some("ci_passed") => "ci_passed",
            Some("declared_blocked") => "blocked",
            Some(crate::run::KIND_POST_MERGE_VALIDATION) => "post_merge_validation",
            _ if candidate.trigger == StepTrigger::PostMergeValidation => "post_merge_validation",
            _ => "resume",
        },
        CandidateKind::Review => "review_requested",
        CandidateKind::Cleanup => return Err("cleanup"),
    };
    matching_step(
        resolved,
        state.planning().executions.get(&candidate.work_id),
        event,
        decision
            .and_then(|decision| ci::decision_pull_request(decision, state))
            .is_some(),
    )
    .ok_or(event)
}

pub(in crate::run::dispatch) fn can_locally_handle_ci_failed(
    config: &DispatchConfig,
    policy: &PlanPolicy,
    pr: &PullRequest,
    state: &MachineState,
) -> Result<bool, RunError> {
    let repo = pr.repository();
    if !policy
        .repositories
        .get(repo)
        .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
    {
        return Ok(false);
    }
    let Some(entry) = config.entry(repo) else {
        return Ok(false);
    };
    if WorkflowForge::try_from(pr.forge()).ok() != Some(entry.forge) {
        return Ok(false);
    }
    let loaded = config.load_config()?;
    let resolved = resolve_workflow(&loaded, entry, repo)?;
    let work_id = crate::run::planning::pr_work_id(&pr.key().to_string(), state);
    let Some((name, id, step)) = matching_step(
        &resolved,
        state.planning().executions.get(&work_id),
        "ci_failed",
        true,
    ) else {
        return Ok(false);
    };
    if step.action != Some(Action::Agent)
        || resolved
            .review
            .as_ref()
            .is_some_and(|settings| settings.workflow == *name)
    {
        return Ok(false);
    }
    if step.max_visits.is_some_and(|maximum| {
        state
            .planning()
            .step_visits
            .get(&format!("{work_id}:{name}:{id}"))
            .copied()
            .unwrap_or(0)
            >= maximum
    }) {
        return Ok(false);
    }
    let linked_ticket = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work_id);
    let open = pr.state() == PullRequestState::Open;
    Ok(step
        .when
        .iter()
        .flatten()
        .all(|condition| match condition.as_str() {
            "assigned" => entry.assignee().is_some_and(|assignee| {
                linked_ticket.is_some_and(|ticket| {
                    ticket.scheduling().assignees.iter().any(|a| a == assignee)
                })
            }),
            "structured" => true,
            "open" => open,
            _ => false,
        }))
}

pub(in crate::run::dispatch) fn matching_step<'a>(
    resolved: &'a ResolvedWorkflowConfig,
    previous: Option<&Execution>,
    event: &str,
    has_pr: bool,
) -> Option<(&'a String, &'a String, &'a Step)> {
    let transition = previous.and_then(|previous| {
        let workflow = resolved.workflows.get(&previous.workflow)?;
        let step = workflow.steps.get(&previous.step)?;
        let target = step.next.get(event).or_else(|| {
            if !has_pr {
                return None;
            }
            let waiting = step
                .next
                .get("pr_opened")
                .and_then(|target| workflow.steps.get(target))?;
            if waiting.action != Some(Action::Wait) {
                return None;
            }
            waiting.next.get(event)
        })?;
        Some((&previous.workflow, target))
    });
    let mut matches: Vec<_> = resolved
        .workflows
        .iter()
        .flat_map(|(name, workflow)| {
            workflow
                .steps
                .iter()
                .map(move |(id, step)| (name, id, step))
        })
        .filter(|(name, id, step)| {
            transition.map_or_else(
                || {
                    step.on
                        .as_ref()
                        .is_some_and(|on| on.iter().any(|trigger| trigger == event))
                },
                |(workflow, target)| workflow == *name && target == *id,
            )
        })
        .collect();
    matches.sort_by(|(a_name, a_id, a), (b_name, b_id, b)| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| (a_name, a_id).cmp(&(b_name, b_id)))
    });
    matches.first().copied()
}
