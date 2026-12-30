mod binding;
mod decisions;
mod legacy;
mod prepare;
mod publication;
mod pull_requests;
mod review;
mod review_followup;
mod squash;
mod ticket;
mod workspace;

use std::{collections::BTreeSet, time::Duration};

use agent_supervisor_domain::{AdapterResult, NonEmptyText};
use agent_supervisor_forge::cleanup::{CleanupForgePort, GithubCleanupAdapter};
use agent_supervisor_process::{
    git::{GitRepositoryPort, SystemGitAdapter},
    herdr::{HerdrSnapshot, HerdrWorkspacePort, SystemHerdrWorkspaceAdapter},
};
use agent_supervisor_store::{
    cleanup::SessionCleanup,
    store::{DecisionId, MachineState, RunLock, RunMode},
};

use crate::{plan::PlanPolicy, run::RunError};

pub struct CleanupConfig {
    pub timeout: Duration,
}

pub struct CleanupPorts<'a> {
    pub github: &'a dyn CleanupForgePort,
    pub herdr: &'a dyn HerdrWorkspacePort,
    pub git: &'a dyn GitRepositoryPort,
}

pub struct CleanupInputs<'a> {
    pub policy: &'a PlanPolicy,
    pub snapshot: &'a HerdrSnapshot,
    pub adapters: &'a [AdapterResult],
    pub sources: &'a [&'a dyn crate::run::AdapterSource],
}

/// Closes eligible supervisor workspaces and saves the observed result.
///
/// # Errors
/// Returns an error if the cleanup state or operator controls cannot be read or saved.
pub(crate) fn run(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    inputs: &CleanupInputs<'_>,
) -> Result<Vec<DecisionId>, RunError> {
    run_with_ports(
        lock,
        state,
        inputs,
        &CleanupPorts {
            github: &GithubCleanupAdapter {
                timeout: config.timeout,
            },
            herdr: &SystemHerdrWorkspaceAdapter {
                timeout: config.timeout,
            },
            git: &SystemGitAdapter {
                timeout: config.timeout,
            },
        },
    )
}

/// Runs workspace closure with explicit adapters.
///
/// # Errors
/// Returns an error if the cleanup state or operator controls cannot be read or saved.
pub fn run_with_ports(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &CleanupInputs<'_>,
    ports: &CleanupPorts<'_>,
) -> Result<Vec<DecisionId>, RunError> {
    if lock.mode() == RunMode::DryRun
        || crate::control::is_paused(lock.paths()).map_err(RunError::Store)?
    {
        return Ok(Vec::new());
    }

    let candidates = collect_candidates(state);
    let pending: Vec<_> = state
        .planning()
        .session_cleanups
        .iter()
        .filter(|(_, record)| !record.closed && record.request.is_some())
        .map(|(terminal, _)| terminal.clone())
        .collect();
    if candidates.is_empty() && pending.is_empty() {
        return Ok(Vec::new());
    }
    let mut obsoleted = Vec::new();
    for terminal in pending {
        recover_close(lock, state, ports, &terminal, None)?;
    }
    for (work, terminal) in candidates {
        if crate::lifecycle::legacy_cleanup_excluded_by_pilot(&work, inputs.policy) {
            continue;
        }
        let Some(mut record) = state.planning().session_cleanups.get(&terminal).cloned() else {
            continue;
        };
        if record.closed || record.request.is_some() {
            continue;
        }
        let ignored = crate::control::ignored(lock.paths()).map_err(RunError::Store)?;
        let result = prepare::prepare(
            state,
            inputs,
            ports,
            &work,
            &terminal,
            &mut record,
            &ignored,
        );
        let prepared = match result {
            Ok(ready) => ready,
            Err(reason) => {
                record.event(state.updated_at(), format!("skipped:{reason}"));
                state
                    .planning_mut()
                    .session_cleanups
                    .insert(terminal, record);
                continue;
            }
        };
        if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
            record.event(state.updated_at(), "skipped:paused".to_owned());
            state
                .planning_mut()
                .session_cleanups
                .insert(terminal, record);
            break;
        }
        let at = state.updated_at().clone();
        if let Some(event) = prepared.observed_review_event
            && let Some(review) = state.planning_mut().direct_reviews.get_mut(&event)
        {
            review.verdict_observed = true;
        }
        for id in prepared.stale_decisions {
            state
                .mark_decision_obsolete(
                    &id,
                    at.clone(),
                    NonEmptyText::parse("Work already published or delivered")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
            obsoleted.push(id);
        }
        record.request = Some(prepared.request);
        state
            .planning_mut()
            .session_cleanups
            .insert(terminal.clone(), record);
        lock.save_state(state).map_err(RunError::Store)?;

        if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
            let at = state.updated_at().clone();
            if let Some(record) = state.planning_mut().session_cleanups.get_mut(&terminal) {
                record.request = None;
                record.event(&at, "skipped:paused".to_owned());
            }
            break;
        }
        let result = ports.herdr.close_workspace(&prepared.workspace);
        recover_close(lock, state, ports, &terminal, result.err().as_deref())?;
    }
    lock.save_state(state).map_err(RunError::Store)?;
    Ok(obsoleted)
}

fn collect_candidates(state: &mut MachineState) -> Vec<(String, String)> {
    let candidates_with_decisions: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.submitted && execution.verified)
        .map(|(work, execution)| {
            (
                work.clone(),
                execution.terminal_id.clone(),
                crate::run::ticket_event_for_decision(state, &execution.decision_id, work),
            )
        })
        .collect();
    let mut candidates = Vec::with_capacity(candidates_with_decisions.len());
    for (work, terminal, delivered_event) in candidates_with_decisions {
        state
            .planning_mut()
            .session_cleanups
            .entry(terminal.clone())
            .or_insert_with(|| {
                let mut cleanup = SessionCleanup::new(work.clone(), None);
                cleanup.delivered_event = delivered_event;
                cleanup
            });
        candidates.push((work, terminal));
    }
    let execution_terminals: BTreeSet<String> = state
        .planning()
        .executions
        .values()
        .map(|execution| execution.terminal_id.clone())
        .collect();
    for (terminal, record) in &state.planning().session_cleanups {
        if !record.closed
            && record.request.is_none()
            && record.retained.is_some()
            && !execution_terminals.contains(terminal)
        {
            candidates.push((record.work_id.clone(), terminal.clone()));
        }
    }
    candidates
}

fn recover_close(
    lock: &RunLock,
    state: &mut MachineState,
    ports: &CleanupPorts<'_>,
    terminal: &str,
    failure: Option<&str>,
) -> Result<(), RunError> {
    let at = state.updated_at().clone();
    let Some(record) = state.planning_mut().session_cleanups.get_mut(terminal) else {
        return Ok(());
    };
    let (Some(launch), Some(request)) = (&record.launch, &record.request) else {
        return Ok(());
    };
    match ports.herdr.list_workspaces() {
        Ok(workspaces)
            if workspaces
                .iter()
                .all(|workspace| workspace.id != launch.workspace) =>
        {
            record.closed = true;
            record.retained = None;
            record.event(&at, format!("closed:{}", request.reason));
        }
        Ok(_) => {
            record.request = None;
            let reason = failure.unwrap_or("workspace_close_unconfirmed");
            record.event(&at, format!("skipped:{reason}"));
        }
        Err(reason) => record.event(&at, format!("skipped:{reason}")),
    }
    lock.save_state(state).map_err(RunError::Store)
}
