use super::{
    DispatchSources, PassInputs, RunError, RunPassOptions, WakeupDispatcher, blocked,
    delivery::stamp_decision_contexts,
};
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
) -> Result<(), RunError> {
    inputs.collect_incidents(state, planned)?;
    if options.incidents.is_some() && lock.mode() == RunMode::Live {
        lock.save_state(state).map_err(RunError::Store)?;
        publish_incidents(lock, state, options)?;
    }
    Ok(())
}

pub(super) fn persist_baseline(
    lock: &RunLock,
    baseline: &mut MachineState,
    consumed_session_events: &[std::path::PathBuf],
    blocked_baseline: &blocked::BlockedTrackerState,
    inputs: &PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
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
    Ok(())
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

#[expect(
    clippy::too_many_arguments,
    reason = "runs opt-in pilot and shadow GitHub lifecycle stages under the active pass lock"
)]
pub(super) fn run_github_lifecycle_stages(
    lock: &RunLock,
    state: &mut MachineState,
    observed_herdr: &agent_supervisor_process::herdr::HerdrSnapshot,
    inputs: &PassInputs,
    legacy_plan: &crate::plan::Plan,
    sent_decisions: &[agent_supervisor_store::store::DecisionId],
    github_lifecycle: Option<&crate::lifecycle::GithubLifecycleRuntime<'_>>,
    options: RunPassOptions<'_>,
) -> Result<
    (
        Option<crate::lifecycle::GithubLifecycleShadowReport>,
        Option<crate::lifecycle::GithubLifecyclePilotReport>,
    ),
    RunError,
> {
    let github_adapter = state
        .adapter(agent_supervisor_domain::AdapterId::Github)
        .cloned();
    let pilot = crate::lifecycle::execute_github_pilot_pass(
        lock,
        state,
        github_adapter.as_ref(),
        observed_herdr,
        &inputs.active_worktrees,
        &inputs.degraded,
        options.planning,
        &inputs.now,
        github_lifecycle,
    )?;
    let shadow = crate::lifecycle::evaluate_github_shadow_pass(
        state,
        github_adapter.as_ref(),
        observed_herdr,
        &inputs.active_worktrees,
        &inputs.degraded,
        legacy_plan,
        sent_decisions,
        options.planning,
        &inputs.now,
        github_lifecycle,
    );
    Ok((shadow, pilot))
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
