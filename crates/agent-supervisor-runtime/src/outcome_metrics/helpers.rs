use std::collections::BTreeMap;

use agent_supervisor_domain::{AdapterResult, CiConclusion, CiStatus, EventId, PullRequest};
use agent_supervisor_store::{
    incidents::{Evidence, Publication},
    outcome_metrics::{FirstCiOutcome, HumanInterventionKind, TaskObservation, TaskOutcome},
    store::{DecisionStatus, MachineState},
};

pub(super) fn entry<'a>(
    by_task: &'a mut BTreeMap<String, TaskObservation>,
    task_id: &str,
) -> &'a mut TaskObservation {
    by_task
        .entry(task_id.to_owned())
        .or_insert_with(|| TaskObservation {
            task_id: task_id.to_owned(),
            ..TaskObservation::default()
        })
}

pub(super) fn collect_incidents_and_decisions(
    state: &MachineState,
    by_task: &mut BTreeMap<String, TaskObservation>,
) {
    for incident in state.planning().incidents.incidents.values() {
        let obs = entry(by_task, &incident.task);
        if obs.version.is_none() {
            obs.version = Some(incident.harness_version.clone());
        }
        if incident.publication == Publication::Arbitration
            || matches!(
                incident.evidence,
                Evidence::StartUnverified
                    | Evidence::MissingPullRequest
                    | Evidence::Unknown
                    | Evidence::FixBlocked
            )
        {
            obs.human_interventions.push((
                format!("incident:{}", incident.id),
                HumanInterventionKind::IncidentArbitration,
            ));
        }
    }
    for decision in state.decisions().iter().chain(state.history()) {
        let Some(task_id) = decision_task_id(decision.event_ids(), state) else {
            continue;
        };
        let intervention = if matches!(
            decision.kind().as_str(),
            "workflow_human" | "ci_intervention"
        ) {
            Some(HumanInterventionKind::WorkflowHumanStep)
        } else if decision.status() == DecisionStatus::AwaitingHuman {
            Some(HumanInterventionKind::AwaitingHumanDecision)
        } else if decision.id().as_str().starts_with("relaunch-") {
            Some(HumanInterventionKind::OperatorControl)
        } else {
            None
        };
        if let Some(kind) = intervention {
            entry(by_task, &task_id)
                .human_interventions
                .push((format!("decision:{}", decision.id()), kind));
        }
    }
    for work_id in &state.planning().ignored_work {
        if state.planning().outcome_metrics.tasks.contains_key(work_id)
            || by_task.contains_key(work_id)
        {
            let obs = entry(by_task, work_id);
            obs.human_interventions.push((
                format!("ignored:{work_id}"),
                HumanInterventionKind::OperatorControl,
            ));
            if obs.outcome != Some(TaskOutcome::Merged) {
                obs.outcome = Some(TaskOutcome::Abandoned);
            }
        }
    }
}

pub(super) fn evaluate_first_ci(pr: &PullRequest) -> (Option<String>, Option<FirstCiOutcome>) {
    if pr.ci_runs().is_empty() {
        return (None, None);
    }
    let head = pr.head_sha().to_string();
    let mut latest = BTreeMap::new();
    for check in pr.ci_runs() {
        let slot = latest.entry(check.name().as_str()).or_insert(check);
        if (check.attempt(), check.updated_at()) > (slot.attempt(), slot.updated_at()) {
            *slot = check;
        }
    }
    let any_failed = latest.values().any(|check| {
        matches!(
            check.conclusion(),
            Some(
                CiConclusion::Failure
                    | CiConclusion::TimedOut
                    | CiConclusion::ActionRequired
                    | CiConclusion::Cancelled
            )
        )
    });
    if any_failed {
        return (Some(head), Some(FirstCiOutcome::Failed));
    }
    let all_first_attempt_passed = !latest.is_empty()
        && latest.values().all(|check| {
            check.status() == CiStatus::Completed
                && check.attempt().get() == 1
                && matches!(
                    check.conclusion(),
                    Some(CiConclusion::Success | CiConclusion::Neutral | CiConclusion::Skipped)
                )
        });
    if all_first_attempt_passed {
        (Some(head), Some(FirstCiOutcome::Passed))
    } else {
        (Some(head), None)
    }
}

pub(super) fn resolve_pr_task_id(state: &MachineState, pr_key: &str) -> String {
    if let Some(existing) = state.planning().outcome_metrics.resolve_task_for_pr(pr_key) {
        return existing.to_owned();
    }
    let short_pr = pr_key
        .strip_prefix("github:")
        .or_else(|| pr_key.strip_prefix("bitbucket:"))
        .or_else(|| pr_key.strip_prefix("gitlab:"))
        .unwrap_or(pr_key);
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
        if ticket
            .scheduling()
            .linked_pull_requests
            .iter()
            .any(|linked| linked == pr_key || linked == short_pr)
        {
            return ticket.key().to_string();
        }
    }
    format!("pr:{pr_key}")
}

pub(super) fn normalize_pr_key(raw: &str) -> String {
    if raw.starts_with("github:") || raw.starts_with("bitbucket:") || raw.starts_with("gitlab:") {
        raw.to_owned()
    } else {
        format!("github:{raw}")
    }
}

fn decision_task_id(events: &[EventId], state: &MachineState) -> Option<String> {
    for event in events {
        match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => return Some(resolve_pr_task_id(state, &pr.to_string())),
            EventId::Ticket {
                tracker, ticket_id, ..
            }
            | EventId::TicketComment {
                tracker, ticket_id, ..
            } => {
                if let Some(ticket) = state
                    .adapters()
                    .values()
                    .flat_map(AdapterResult::tickets)
                    .find(|t| t.tracker() == *tracker && t.id() == ticket_id)
                {
                    return Some(ticket.key().to_string());
                }
            }
            EventId::Herdr { terminal_id, .. } => {
                if let Some((work, _)) = state
                    .planning()
                    .executions
                    .iter()
                    .find(|(_, exec)| exec.terminal_id == terminal_id.as_str())
                {
                    return Some(work.clone());
                }
            }
        }
    }
    None
}
