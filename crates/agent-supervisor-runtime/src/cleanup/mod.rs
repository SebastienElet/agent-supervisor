mod binding;
mod decisions;
mod prepare;
mod pull_requests;
mod review;
mod review_followup;
mod workspace;
mod worktree;

use std::{collections::BTreeSet, time::Duration};

use agent_supervisor_domain::{AdapterResult, HerdrId, HerdrRuntime, NonEmptyText};
use agent_supervisor_forge::cleanup::{CleanupForgePort, GithubCleanupAdapter};
use agent_supervisor_process::{
    git::{GitRepositoryPort, SystemGitAdapter},
    herdr::{HerdrSnapshot, HerdrWorkspacePort, MultiRuntimeHerdrWorkspaceAdapter},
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
    let (use_tui, use_core) = cleanup_runtimes(state);
    let herdr = MultiRuntimeHerdrWorkspaceAdapter::for_runtimes(config.timeout, use_tui, use_core);
    run_with_ports(
        lock,
        state,
        inputs,
        &CleanupPorts {
            github: &GithubCleanupAdapter {
                timeout: config.timeout,
            },
            herdr: &herdr,
            git: &SystemGitAdapter {
                timeout: config.timeout,
            },
        },
    )
}

fn cleanup_runtimes(state: &MachineState) -> (bool, bool) {
    let mut use_tui = false;
    let mut use_core = false;
    for execution in state.planning().executions.values() {
        if execution.submitted && execution.verified {
            match execution.runtime {
                HerdrRuntime::Tui => use_tui = true,
                HerdrRuntime::Core => use_core = true,
            }
        }
    }
    for (terminal, record) in &state.planning().session_cleanups {
        if record.closed {
            continue;
        }
        let runtime = record.launch.as_ref().map_or_else(
            || HerdrId::parse(terminal).map_or(HerdrRuntime::Tui, |id| id.runtime()),
            |launch| launch.runtime,
        );
        match runtime {
            HerdrRuntime::Tui => use_tui = true,
            HerdrRuntime::Core => use_core = true,
        }
    }
    if !use_tui && !use_core {
        use_tui = true;
    }
    (use_tui, use_core)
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
        recover_close(lock, state, ports, &terminal, None, &mut obsoleted)?;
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
        let descendant_verdict_event =
            apply_observed_review(state, &work, prepared.observed_review);
        if let Some(origin_id) = prepared.clear_origin_question {
            let _ = state.take_agent_question(&origin_id);
        }
        retire_prepared_decisions(
            state,
            prepared.stale_decisions,
            descendant_verdict_event.as_ref(),
            &at,
            &mut obsoleted,
        )?;
        record.delivered_event = prepared.delivered_event.or(record.delivered_event);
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
        recover_close(
            lock,
            state,
            ports,
            &terminal,
            result.err().as_deref(),
            &mut obsoleted,
        )?;
    }
    lock.save_state(state).map_err(RunError::Store)?;
    Ok(obsoleted)
}

fn apply_observed_review(
    state: &mut MachineState,
    work: &str,
    observed: Option<review::ObservedReviewVerdict>,
) -> Option<agent_supervisor_domain::EventId> {
    let observed = observed?;
    let descendant =
        (observed.verdict_event != observed.launch_event).then(|| observed.verdict_event.clone());
    let settled = state
        .planning_mut()
        .direct_reviews
        .get_mut(&observed.launch_event)
        .map(|review| {
            review.verdict_observed = true;
            review.stopped = None;
            (
                review.reviewer.clone(),
                review.step_result.clone(),
                review.recovery_attempts,
            )
        });
    if let Some((reviewer, step_result, recovery_attempts)) = settled {
        state
            .planning_mut()
            .step_results
            .entry(work.to_owned())
            .or_default()
            .insert(step_result.clone(), "completed".to_owned());
        if observed.verdict_event != observed.launch_event {
            let entry = state
                .planning_mut()
                .direct_reviews
                .entry(observed.verdict_event)
                .or_insert_with(|| agent_supervisor_store::planning::DirectReview {
                    reviewer,
                    attempts: 1,
                    step_result,
                    verdict_observed: true,
                    recovery_attempts,
                    continuation: None,
                    stopped: None,
                    disposition: None,
                });
            entry.verdict_observed = true;
            entry.recovery_attempts = entry.recovery_attempts.max(recovery_attempts);
            entry.stopped = None;
        }
    }
    descendant
}

fn retire_prepared_decisions(
    state: &mut MachineState,
    stale_decisions: Vec<DecisionId>,
    descendant_verdict_event: Option<&agent_supervisor_domain::EventId>,
    at: &agent_supervisor_domain::Timestamp,
    obsoleted: &mut Vec<DecisionId>,
) -> Result<(), RunError> {
    for id in stale_decisions {
        let is_settled_verdict_request = descendant_verdict_event.is_some_and(|event| {
            state.active_decision(&id).is_some_and(|decision| {
                decision.kind().as_str() == crate::run::REVIEW_REQUESTED
                    && decision.event_ids() == std::slice::from_ref(event)
                    && decision.delivery_channel()
                        != Some(agent_supervisor_store::store::DeliveryChannel::Webhook)
                    && decision.webhook_route().is_none()
            })
        });
        if is_settled_verdict_request {
            state
                .mark_direct_decision_completed(
                    &id,
                    at.clone(),
                    NonEmptyText::parse("Review verdict observed on the reviewed head")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        } else {
            state
                .mark_decision_obsolete(
                    &id,
                    at.clone(),
                    NonEmptyText::parse("Work already published or delivered")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        }
        obsoleted.push(id);
    }
    Ok(())
}

fn collect_candidates(state: &mut MachineState) -> Vec<(String, String)> {
    let candidates_with_decisions: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.submitted && execution.verified)
        .map(|(work, execution)| (work.clone(), execution.terminal_id.clone()))
        .collect();
    let mut candidates = Vec::with_capacity(candidates_with_decisions.len());
    for (work, terminal) in candidates_with_decisions {
        state
            .planning_mut()
            .session_cleanups
            .entry(terminal.clone())
            .or_insert_with(|| SessionCleanup::new(work.clone(), None));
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
    obsoleted: &mut Vec<DecisionId>,
) -> Result<(), RunError> {
    let at = state.updated_at().clone();
    let mut absorbed_event = None;
    {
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
                let cleanup_result = if launch.runtime.is_core() {
                    if worktree::checkout_shared_with_live_workspace(
                        &workspaces,
                        &launch.workspace,
                        &launch.checkout,
                    ) {
                        Err("checkout_shared_with_workspace".to_owned())
                    } else {
                        worktree::remove_core_worktree(ports.git, launch, request)
                    }
                } else {
                    Ok(())
                };
                match cleanup_result {
                    Ok(()) => {
                        record.closed = true;
                        record.retained = None;
                        record.event(&at, format!("closed:{}", request.reason));
                        absorbed_event.clone_from(&record.delivered_event);
                    }
                    Err(reason) => record.event(&at, format!("skipped:{reason}")),
                }
            }
            Ok(_) => {
                record.request = None;
                let reason = failure.unwrap_or("workspace_close_unconfirmed");
                record.event(&at, format!("skipped:{reason}"));
            }
            Err(reason) => record.event(&at, format!("skipped:{reason}")),
        }
    }
    if let Some(event) = absorbed_event {
        obsoleted.extend(crate::run::retire_absorbed_ticket_decisions(
            state, &event, &at,
        )?);
    }
    lock.save_state(state).map_err(RunError::Store)
}
