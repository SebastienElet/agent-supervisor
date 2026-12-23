mod evaluate;
mod failures;
mod git;
mod oscillation;

use std::{collections::BTreeMap, num::NonZeroU32, time::Duration};

use agent_supervisor_domain::{AdapterResult, CiConclusion, HerdrId, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_process::herdr::{ActiveWorktree, AgentSnapshot, HerdrSnapshot};
use agent_supervisor_store::{
    planning::Execution, session_events::StoredSessionEvent, store::MachineState,
};

use crate::{plan::Plan, run::RunError};

pub use agent_supervisor_store::loop_detection::{
    AttemptLoopState, ConfirmedIncidentLink, DiffFingerprintSample, FailureEvidence,
    LoopDetectionConfig, LoopDetectionCounters, LoopDetectionReport, LoopDetectionState,
    LoopWarning, LoopWarningKind,
};
pub use evaluate::{SubjectSignals, apply_pass};
pub use git::{WorktreeDiffSnapshot, read_worktree_diff_snapshot};

/// Evaluates repeated normalized tool failures and oscillating worktree diffs in observation mode.
///
/// Updates bounded per-attempt history in `state.planning_mut().loop_detection` when enabled.
/// Never mutates incidents, decisions, dispatch state, or external systems.
///
/// # Errors
/// Returns [`RunError::SourceConfig`] if `config` fails validation.
#[expect(
    clippy::too_many_arguments,
    reason = "pass evaluation combines read-only snapshots with bounded state"
)]
pub fn evaluate_pass(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    plan: &Plan,
    reconciled_events: &[StoredSessionEvent],
    config: LoopDetectionConfig,
    now: &Timestamp,
    timeout: Duration,
) -> Result<LoopDetectionReport, RunError> {
    config.validate().map_err(|error| RunError::SourceConfig {
        message: error.to_string(),
    })?;
    if !config.enabled {
        return Ok(LoopDetectionReport::default());
    }

    let (signals, unreadable_worktrees) =
        gather_signals(state, herdr, worktrees, plan, reconciled_events, timeout);

    let loop_state = &mut state.planning_mut().loop_detection;
    loop_state.counters.unreadable_worktrees = loop_state
        .counters
        .unreadable_worktrees
        .saturating_add(unreadable_worktrees);

    Ok(apply_pass(loop_state, &signals, config, now))
}

fn gather_signals(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    plan: &Plan,
    reconciled_events: &[StoredSessionEvent],
    timeout: Duration,
) -> (Vec<SubjectSignals>, u64) {
    let mut by_subject: BTreeMap<String, SubjectSignals> = BTreeMap::new();
    let (workspace_diffs, unreadable_worktrees) = read_worktree_diffs(worktrees, timeout);

    collect_agent_signals(state, herdr, plan, &workspace_diffs, &mut by_subject);
    collect_uncovered_worktrees(
        state,
        herdr,
        worktrees,
        plan,
        &workspace_diffs,
        &mut by_subject,
    );
    merge_session_events(state, plan, reconciled_events, &mut by_subject);
    retain_active_warning_subjects(state, plan, &mut by_subject);

    (by_subject.into_values().collect(), unreadable_worktrees)
}

fn read_worktree_diffs(
    worktrees: &[ActiveWorktree],
    timeout: Duration,
) -> (BTreeMap<HerdrId, WorktreeDiffSnapshot>, u64) {
    let mut workspace_diffs = BTreeMap::new();
    let mut unreadable: u64 = 0;
    for worktree in worktrees {
        match read_worktree_diff_snapshot(&worktree.checkout_path, timeout) {
            Ok(snapshot) => {
                workspace_diffs.insert(worktree.workspace_id.clone(), snapshot);
            }
            Err(_) => {
                unreadable = unreadable.saturating_add(1);
            }
        }
    }
    (workspace_diffs, unreadable)
}

fn collect_agent_signals(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    plan: &Plan,
    workspace_diffs: &BTreeMap<HerdrId, WorktreeDiffSnapshot>,
    by_subject: &mut BTreeMap<String, SubjectSignals>,
) {
    for agent in herdr.agents() {
        if agent.agent().is_none() && !workspace_diffs.contains_key(agent.workspace_id()) {
            continue;
        }
        let subject_key = format!("herdr:{}", agent.terminal_id());
        let execution = find_execution_for_terminal(state, agent.terminal_id());
        let task = resolve_agent_task(agent, execution);
        let attempt = execution_attempt(state, execution);
        let (pr_head_sha, passing_ci_keys) = pr_progress(state, task.as_deref());
        let in_normal_wait = is_normal_wait(plan, task.as_deref());
        let worktree_diff = workspace_diffs.get(agent.workspace_id()).cloned();
        let confirmed_incident = lookup_confirmed_incident(state, task.as_deref(), &subject_key);

        by_subject.insert(
            subject_key.clone(),
            SubjectSignals {
                subject_key,
                task,
                session: None,
                terminal_id: Some(agent.terminal_id().clone()),
                workspace_id: Some(agent.workspace_id().clone()),
                attempt,
                herdr_status: Some(agent.status()),
                completion_seq: agent.completion_seq(),
                pr_head_sha,
                passing_ci_keys,
                in_normal_wait,
                worktree_diff,
                new_events: Vec::new(),
                confirmed_incident,
            },
        );
    }
}

fn collect_uncovered_worktrees(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    plan: &Plan,
    workspace_diffs: &BTreeMap<HerdrId, WorktreeDiffSnapshot>,
    by_subject: &mut BTreeMap<String, SubjectSignals>,
) {
    for worktree in worktrees {
        let covered = herdr
            .agents()
            .iter()
            .any(|agent| agent.workspace_id() == &worktree.workspace_id);
        if covered {
            continue;
        }
        let subject_key = format!("workspace:{}", worktree.workspace_id);
        let task = worktree.issue_key.as_ref().map(ToString::to_string);
        let (pr_head_sha, passing_ci_keys) = pr_progress(state, task.as_deref());
        let in_normal_wait = is_normal_wait(plan, task.as_deref());
        let worktree_diff = workspace_diffs.get(&worktree.workspace_id).cloned();
        let confirmed_incident = lookup_confirmed_incident(state, task.as_deref(), &subject_key);

        by_subject.insert(
            subject_key.clone(),
            SubjectSignals {
                subject_key,
                task,
                session: None,
                terminal_id: None,
                workspace_id: Some(worktree.workspace_id.clone()),
                attempt: None,
                herdr_status: Some(worktree.agent_status),
                completion_seq: None,
                pr_head_sha,
                passing_ci_keys,
                in_normal_wait,
                worktree_diff,
                new_events: Vec::new(),
                confirmed_incident,
            },
        );
    }
}

fn merge_session_events(
    state: &MachineState,
    plan: &Plan,
    reconciled_events: &[StoredSessionEvent],
    by_subject: &mut BTreeMap<String, SubjectSignals>,
) {
    for event in reconciled_events {
        let subject_key = event.terminal_id.as_ref().map_or_else(
            || format!("session:{}", event.session),
            |tid| format!("herdr:{tid}"),
        );
        let session_obs = state.planning().session_events.sessions.get(&event.session);
        let task = session_obs.and_then(|obs| obs.work_id.clone());
        let entry = by_subject.entry(subject_key.clone()).or_insert_with(|| {
            let (pr_head_sha, passing_ci_keys) = pr_progress(state, task.as_deref());
            let in_normal_wait = is_normal_wait(plan, task.as_deref());
            let confirmed_incident =
                lookup_confirmed_incident(state, task.as_deref(), &subject_key);
            SubjectSignals {
                subject_key: subject_key.clone(),
                task: task.clone(),
                session: Some(event.session.clone()),
                terminal_id: event.terminal_id.clone(),
                workspace_id: None,
                attempt: Some(event.attempt),
                herdr_status: event.herdr_status,
                completion_seq: None,
                pr_head_sha,
                passing_ci_keys,
                in_normal_wait,
                worktree_diff: None,
                new_events: Vec::new(),
                confirmed_incident,
            }
        });
        if entry.session.is_none() {
            entry.session = Some(event.session.clone());
        }
        if entry.task.is_none() {
            entry.task = task;
        }
        entry.new_events.push(event.clone());
    }
}

fn retain_active_warning_subjects(
    state: &MachineState,
    plan: &Plan,
    by_subject: &mut BTreeMap<String, SubjectSignals>,
) {
    for (subject_key, tracked) in &state.planning().loop_detection.attempts {
        if tracked.active_warnings.is_empty() || by_subject.contains_key(subject_key) {
            continue;
        }
        let confirmed_incident =
            lookup_confirmed_incident(state, tracked.task.as_deref(), subject_key);
        let (pr_head_sha, passing_ci_keys) = pr_progress(state, tracked.task.as_deref());
        let in_normal_wait = is_normal_wait(plan, tracked.task.as_deref());
        by_subject.insert(
            subject_key.clone(),
            SubjectSignals {
                subject_key: subject_key.clone(),
                task: tracked.task.clone(),
                session: tracked.session.clone(),
                terminal_id: tracked.terminal_id.clone(),
                workspace_id: tracked.workspace_id.clone(),
                attempt: Some(tracked.attempt),
                herdr_status: None,
                completion_seq: tracked.last_completion_seq,
                pr_head_sha,
                passing_ci_keys,
                in_normal_wait,
                worktree_diff: None,
                new_events: Vec::new(),
                confirmed_incident,
            },
        );
    }
}

fn find_execution_for_terminal<'a>(
    state: &'a MachineState,
    terminal_id: &HerdrId,
) -> Option<(&'a str, &'a Execution)> {
    state
        .planning()
        .executions
        .iter()
        .find(|(_, execution)| execution.terminal_id == terminal_id.as_str())
        .map(|(work, execution)| (work.as_str(), execution))
}

fn resolve_agent_task(
    agent: &AgentSnapshot,
    execution: Option<(&str, &Execution)>,
) -> Option<String> {
    execution
        .map(|(work, _)| work.to_owned())
        .or_else(|| agent.issue_key().map(ToString::to_string))
}

fn execution_attempt(
    state: &MachineState,
    execution: Option<(&str, &Execution)>,
) -> Option<NonZeroU32> {
    let (work, exec) = execution?;
    let key = format!("{work}:{}:{}", exec.workflow, exec.step);
    state
        .planning()
        .step_visits
        .get(&key)
        .copied()
        .and_then(NonZeroU32::new)
}

fn is_normal_wait(plan: &Plan, task: Option<&str>) -> bool {
    if plan.input.as_ref().is_some_and(|input| {
        input
            .snapshot
            .quota_used_percent
            .is_some_and(|used| used >= 85.0)
    }) {
        return true;
    }
    let Some(task) = task else {
        return false;
    };
    plan.items
        .iter()
        .filter(|item| item.candidate.work_id == task)
        .any(|item| {
            matches!(
                item.reason,
                Reason::WaitingForCi
                    | Reason::ReviewNotRequested
                    | Reason::QuotaUnknown
                    | Reason::QuotaExceeded
            )
        })
}

fn pr_progress(state: &MachineState, task: Option<&str>) -> (Option<String>, Vec<String>) {
    let Some(task) = task else {
        return (None, Vec::new());
    };
    let linked_pr = state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
        .find(|pr| {
            pr.key().to_string() == task
                || format!("{}#{}", pr.key().repository(), pr.key().number()) == task
        });
    let Some(pr) = linked_pr else {
        return (None, Vec::new());
    };
    let head_sha = Some(pr.head_sha().as_str().to_owned());
    let passing_ci: Vec<String> = pr
        .ci_runs()
        .iter()
        .filter(|run| run.conclusion() == Some(CiConclusion::Success))
        .map(|run| format!("{}:{}", run.id(), run.attempt()))
        .collect();
    (head_sha, passing_ci)
}

fn lookup_confirmed_incident(
    state: &MachineState,
    task: Option<&str>,
    subject_key: &str,
) -> Option<ConfirmedIncidentLink> {
    let incidents = &state.planning().incidents;
    let incident_id = task
        .and_then(|work| incidents.active.get(work))
        .or_else(|| incidents.active.get(subject_key))?;
    let incident = incidents.incidents.get(incident_id)?;
    if incident.resolved {
        return None;
    }
    Some(ConfirmedIncidentLink {
        incident_id: incident.id.clone(),
        fingerprint: incident.fingerprint.clone(),
        publication: incident.publication.clone(),
        history: incident.history.clone(),
    })
}
