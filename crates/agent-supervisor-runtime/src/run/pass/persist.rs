use super::{
    DispatchSources, PassInputs, RunError, RunPassOptions, WakeupDispatcher,
    advisories::{evaluate_advisories, evaluate_worktree_overlaps},
    blocked,
    delivery::stamp_decision_contexts,
};
use crate::{loop_detection::LoopDetectionReport, worktree_overlaps::WorktreeOverlapReport};
use agent_supervisor_store::store::{MachineState, RunLock, RunMode};

pub(in crate::run) fn publish_incidents(
    lock: &RunLock,
    state: &mut MachineState,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
    if let Some(config) = options.incidents.filter(|_| lock.mode() == RunMode::Live) {
        crate::incidents::publish_checkpoint(
            lock,
            state,
            config,
            options.planning,
            &agent_supervisor_forge::incidents::GithubIssues {
                commands: &agent_supervisor_process::command::SystemJsonCommandRunner {
                    timeout: std::time::Duration::from_secs(20),
                },
            },
        )
        .map_err(|message| RunError::SourceConfig { message })?;
    }
    Ok(())
}

pub(in crate::run) fn record_incidents(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    options: RunPassOptions<'_>,
    planned: &crate::plan::Plan,
    session_events: Option<&crate::run::SessionEventsPassReport>,
    had_partial_reads: bool,
) -> Result<
    (
        Option<LoopDetectionReport>,
        Option<agent_supervisor_store::outcome_metrics::AutonomousOutcomeMetrics>,
    ),
    RunError,
> {
    inputs.collect_incidents(state, planned)?;
    if options.incidents.is_some() && lock.mode() == RunMode::Live {
        lock.save_state(state).map_err(RunError::Store)?;
        publish_incidents(lock, state, options)?;
    }
    evaluate_advisories(
        state,
        inputs,
        planned,
        session_events,
        had_partial_reads,
        options,
    )
}

pub(super) fn persist_baseline(
    lock: &RunLock,
    baseline: &mut MachineState,
    consumed_session_events: &[std::path::PathBuf],
    blocked_baseline: &blocked::BlockedTrackerState,
    inputs: &PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<Option<WorktreeOverlapReport>, RunError> {
    crate::lifecycle::sync_github_pass_lifecycles(
        baseline,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        &inputs.degraded,
        options.planning,
        &inputs.now,
    );
    stamp_decision_contexts(
        baseline,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        dispatcher,
    )?;
    lock.save_state(baseline).map_err(RunError::Store)?;
    crate::run::session_events::acknowledge_after_commit(
        lock.paths(),
        consumed_session_events,
        options.session_events,
    )?;
    publish_incidents(lock, baseline, options)?;
    blocked::save_blocked_state(lock, blocked_baseline)?;
    Ok(evaluate_worktree_overlaps(lock, inputs, options))
}

pub(super) fn persist_diff_pass(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    prepared: &crate::run::PreparedPass,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
    crate::lifecycle::sync_github_pass_lifecycles(
        state,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        &inputs.degraded,
        options.planning,
        &inputs.now,
    );
    for record in &prepared.recovered_handled {
        lock.write_handled_record(record).map_err(RunError::Store)?;
    }
    lock.save_state(state).map_err(RunError::Store)?;
    crate::control::acknowledge(lock.paths(), &prepared.applied_controls)
        .map_err(RunError::Store)?;
    crate::run::session_events::acknowledge_after_commit(
        lock.paths(),
        &prepared.consumed_session_events,
        options.session_events,
    )?;
    blocked::save_blocked_state(lock, &prepared.blocked_state)?;
    Ok(())
}

pub(in crate::run) fn cleanup_finished_workspaces(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    sources: DispatchSources<'_>,
    options: RunPassOptions<'_>,
    dispatch: Option<&crate::run::DispatchResult>,
) -> Result<Vec<agent_supervisor_store::store::DecisionId>, RunError> {
    let Some(cleanup) = options.cleanup else {
        return Ok(Vec::new());
    };
    crate::cleanup::run(
        lock,
        state,
        cleanup,
        &crate::cleanup::CleanupInputs {
            policy: options.planning,
            snapshot: dispatch
                .and_then(|result| result.herdr.as_ref())
                .unwrap_or(&inputs.herdr_snapshot),
            adapters: dispatch
                .and_then(|result| result.adapters.as_deref())
                .unwrap_or(&inputs.adapter_results),
            sources: sources.adapters,
        },
    )
}
