mod helpers;

use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterResult, Permission, PullRequestState, SessionEventKind, Timestamp,
};
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_process::herdr::{AgentStatus, HerdrSnapshot};
use agent_supervisor_store::{
    cleanup::CleanupRecord,
    outcome_metrics::{
        AttemptObservation, AttemptOutcome, AutonomousOutcomeMetrics, HumanInterventionKind,
        OutcomeMetricsConfig, TaskClass, TaskObservation, TaskOutcome,
    },
    store::MachineState,
};

use crate::plan::{Plan, PlanPolicy};
use helpers::{
    collect_incidents_and_decisions, entry, evaluate_first_ci, normalize_pr_key, resolve_pr_task_id,
};

/// Collects local task-outcome and attempt observations for one pass when opt-in is enabled.
///
/// Strictly observational: never alters routing, planning, dispatch, webhooks, or forge state.
#[must_use]
pub fn evaluate_pass(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    now: &Timestamp,
    plan: &Plan,
    policy: &PlanPolicy,
    had_partial_reads: bool,
    config: Option<OutcomeMetricsConfig>,
) -> Option<AutonomousOutcomeMetrics> {
    let config = config.filter(|cfg| cfg.enabled)?;
    let observations = collect_observations(state, herdr, plan, policy);
    state
        .planning_mut()
        .outcome_metrics
        .record_pass(&observations, now, config, had_partial_reads);
    Some(state.planning().outcome_metrics.aggregate())
}

fn collect_observations(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    plan: &Plan,
    policy: &PlanPolicy,
) -> Vec<TaskObservation> {
    let mut by_task: BTreeMap<String, TaskObservation> = BTreeMap::new();
    let existing = &state.planning().outcome_metrics;

    collect_tickets(state, &mut by_task);
    collect_pull_requests(state, policy, &mut by_task);
    collect_cleanups(state, &mut by_task);
    collect_executions_and_agents(state, herdr, plan, &mut by_task);
    collect_session_events(state, &mut by_task);
    collect_incidents_and_decisions(state, &mut by_task);

    let mut out = Vec::new();
    for (task_id, obs) in by_task {
        let relevant = existing.tasks.contains_key(&task_id)
            || !obs.attempts.is_empty()
            || !obs.linked_prs.is_empty()
            || !obs.human_interventions.is_empty()
            || obs.outcome == Some(TaskOutcome::Merged);
        if relevant {
            out.push(obs);
        }
    }
    out
}

fn collect_tickets(state: &MachineState, by_task: &mut BTreeMap<String, TaskObservation>) {
    let tracked = &state.planning().outcome_metrics.tasks;
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
        let task_id = ticket.key().to_string();
        let is_incident_fix = state.planning().incidents.fix_work.contains_key(&task_id);
        let class = TaskClass::classify(&ticket.scheduling().labels, is_incident_fix, None);
        let obs = entry(by_task, &task_id);
        if obs.task_class.is_none() || class != TaskClass::Unknown {
            obs.task_class = Some(class);
        }
        for linked in &ticket.scheduling().linked_pull_requests {
            let pr_key = normalize_pr_key(linked);
            if !obs.linked_prs.contains(&pr_key) {
                obs.linked_prs.push(pr_key);
            }
        }
        let closed = matches!(
            ticket.state().as_str().to_ascii_lowercase().as_str(),
            "closed" | "done" | "canceled" | "cancelled" | "completed" | "not_planned"
        );
        if closed {
            if tracked.contains_key(&task_id) && obs.outcome.is_none() {
                obs.outcome = Some(TaskOutcome::Abandoned);
            }
        } else {
            obs.active_in_pass = true;
            if obs.outcome.is_none() {
                obs.outcome = Some(TaskOutcome::Pending);
            }
        }
    }
}

fn collect_pull_requests(
    state: &MachineState,
    policy: &PlanPolicy,
    by_task: &mut BTreeMap<String, TaskObservation>,
) {
    let tracked = &state.planning().outcome_metrics;
    for pr in state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
    {
        let pr_key = pr.key().to_string();
        let task_id = resolve_pr_task_id(state, &pr_key);
        let is_incident_fix = state.planning().incidents.fix_work.contains_key(&task_id);
        let bot_user = policy
            .repositories
            .get(pr.repository())
            .and_then(|rule| rule.user.as_deref());
        let (first_ci_head, first_ci_outcome) = evaluate_first_ci(pr);

        let obs = entry(by_task, &task_id);
        if !obs.linked_prs.contains(&pr_key) {
            obs.linked_prs.push(pr_key.clone());
        }
        if is_incident_fix {
            obs.task_class = Some(TaskClass::IncidentFix);
        }
        if let Some(head) = first_ci_head
            && obs.first_ci_head_sha.is_none()
        {
            obs.first_ci_head_sha = Some(head);
            obs.first_ci_outcome = first_ci_outcome;
        }
        for review in pr.reviews() {
            if review.submitted_at().is_some()
                && bot_user.is_none_or(|bot| review.author().as_str() != bot)
            {
                obs.manual_review = true;
                obs.human_interventions.push((
                    format!("review:{}", review.id()),
                    HumanInterventionKind::ManualReview,
                ));
            }
        }
        let review_key = format!("{}#{}", pr.repository(), pr.number());
        if state
            .planning()
            .reviews
            .get(&pr_key)
            .or_else(|| state.planning().reviews.get(&review_key))
            .is_some_and(|progress| progress.completed.contains(&Permission::Merge))
        {
            obs.automated_merge = true;
        }
        match pr.state() {
            PullRequestState::Open => {
                obs.active_in_pass = true;
                if obs.outcome.is_none() {
                    obs.outcome = Some(TaskOutcome::Pending);
                }
            }
            PullRequestState::Merged => {
                obs.outcome = Some(TaskOutcome::Merged);
            }
            PullRequestState::Closed => {
                if (tracked.tasks.contains_key(&task_id) || !obs.attempts.is_empty())
                    && obs.outcome != Some(TaskOutcome::Merged)
                {
                    obs.outcome = Some(TaskOutcome::Abandoned);
                }
            }
        }
    }
}

fn collect_cleanups(state: &MachineState, by_task: &mut BTreeMap<String, TaskObservation>) {
    for pr_key in state
        .cleanups()
        .iter()
        .filter_map(CleanupRecord::confirmed_merge)
    {
        let pr_key_str = pr_key.to_string();
        let task_id = resolve_pr_task_id(state, &pr_key_str);
        let obs = entry(by_task, &task_id);
        if !obs.linked_prs.contains(&pr_key_str) {
            obs.linked_prs.push(pr_key_str);
        }
        obs.outcome = Some(TaskOutcome::Merged);
    }
}

fn collect_executions_and_agents(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    plan: &Plan,
    by_task: &mut BTreeMap<String, TaskObservation>,
) {
    let version = env!("CARGO_PKG_VERSION").to_owned();
    for (work_id, execution) in &state.planning().executions {
        let visits = state
            .planning()
            .step_visits
            .get(&format!(
                "{work_id}:{}:{}",
                execution.workflow, execution.step
            ))
            .copied()
            .unwrap_or(1);
        let agent = herdr
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == execution.terminal_id);
        let outcome = match agent {
            Some(agent)
                if execution.verified
                    && matches!(agent.status(), AgentStatus::Done | AgentStatus::Idle)
                    && agent.completion_seq() > execution.before_completion =>
            {
                AttemptOutcome::Succeeded
            }
            Some(agent) if agent.status() == AgentStatus::Blocked => AttemptOutcome::Failed,
            _ => AttemptOutcome::Running,
        };
        let is_ci_fix = execution.step.to_ascii_lowercase().contains("ci")
            || plan.items.iter().any(|item| {
                item.candidate.work_id == *work_id && item.candidate.kind == CandidateKind::CiFix
            });
        let attempt_id = format!("{}:{}:{visits}", execution.workflow, execution.step);
        let profile = execution.profile.as_ref();
        let obs = entry(by_task, work_id);
        obs.active_in_pass = true;
        obs.version = Some(version.clone());
        if obs.task_class.is_none() && is_ci_fix {
            obs.task_class = Some(TaskClass::CiFix);
        }
        obs.attempts.push(AttemptObservation {
            attempt_id,
            workflow: Some(execution.workflow.clone()),
            step: execution.step.clone(),
            profile_name: profile.map(|p| p.name.clone()),
            harness: profile.map(|p| p.definition.harness.as_str().to_owned()),
            model: profile.and_then(|p| p.definition.model.clone()),
            provider_pool: profile.map(|p| p.definition.provider_pool.clone()),
            version: Some(version.clone()),
            is_retry: visits > 1 || is_ci_fix,
            outcome,
            usage_events: Vec::new(),
        });
    }
    for agent in herdr.agents() {
        if agent.agent().is_none() {
            continue;
        }
        let managed = state
            .planning()
            .executions
            .values()
            .any(|exec| exec.terminal_id == agent.terminal_id().as_str());
        if !managed && let Some(issue) = agent.issue_key() {
            let obs = entry(by_task, issue.as_str());
            obs.active_in_pass = true;
            obs.version = Some(version.clone());
        }
    }
}

fn collect_session_events(state: &MachineState, by_task: &mut BTreeMap<String, TaskObservation>) {
    let session_state = &state.planning().session_events;
    let version = env!("CARGO_PKG_VERSION").to_owned();
    for event in &session_state.recent_events {
        let work_id = session_state
            .sessions
            .get(&event.session)
            .and_then(|s| s.work_id.clone())
            .or_else(|| {
                event.terminal_id.as_ref().and_then(|tid| {
                    state
                        .planning()
                        .executions
                        .iter()
                        .find(|(_, exec)| exec.terminal_id == tid.as_str())
                        .map(|(work, _)| work.clone())
                })
            });
        let Some(work_id) = work_id else { continue };
        let obs = entry(by_task, &work_id);
        if event.kind == SessionEventKind::PermissionWait {
            obs.human_interventions.push((
                format!("session_event:{}", event.event_id),
                HumanInterventionKind::PermissionWait,
            ));
        }
        if let Some(usage) = event.token_usage {
            let event_id_str = event.event_id.to_string();
            let already_recorded = state
                .planning()
                .outcome_metrics
                .tasks
                .get(&work_id)
                .is_some_and(|task| {
                    task.attempts
                        .values()
                        .any(|attempt| attempt.seen_usage_event_ids.contains(&event_id_str))
                });
            if already_recorded {
                continue;
            }
            let entry_pair = (event_id_str, usage);
            if let Some(attempt) = obs.attempts.last_mut() {
                attempt.usage_events.push(entry_pair);
            } else {
                let attempt_id = format!("session:{}:attempt={}", event.session, event.attempt);
                if let Some(existing) = obs.attempts.iter_mut().find(|a| a.attempt_id == attempt_id)
                {
                    existing.usage_events.push(entry_pair);
                } else {
                    obs.attempts.push(AttemptObservation {
                        attempt_id,
                        workflow: None,
                        step: "session".to_owned(),
                        profile_name: None,
                        harness: Some(event.source.as_str().to_owned()),
                        model: None,
                        provider_pool: session_state
                            .sessions
                            .get(&event.session)
                            .and_then(|s| s.provider_pool.clone()),
                        version: Some(version.clone()),
                        is_retry: event.attempt.get() > 1,
                        outcome: AttemptOutcome::Running,
                        usage_events: vec![entry_pair],
                    });
                }
            }
        }
    }
}
