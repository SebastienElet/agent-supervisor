use super::{
    DispatchSources, PassInputs, RunError, RunPassOptions, WakeupDispatcher, blocked,
    delivery::stamp_decision_contexts,
};
use agent_supervisor_store::{
    retention::StoreRetentionPolicy,
    store::{MachineState, PassCommit, RunLock},
};

pub(super) fn persist_baseline(
    lock: &RunLock,
    baseline: &mut MachineState,
    blocked_baseline: &blocked::BlockedTrackerState,
    inputs: &PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
    completion_confirm_secs: u64,
) -> Result<(), RunError> {
    crate::lifecycle::sync_github_pass_lifecycles(
        baseline,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        &inputs.degraded,
        inputs.github_scope.as_ref(),
        options.planning,
        &inputs.now,
        completion_confirm_secs,
    );
    stamp_decision_contexts(
        baseline,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        dispatcher,
    )?;
    let retention = StoreRetentionPolicy::default();
    let _ = baseline.compact(&inputs.now, &retention);
    let commit = PassCommit::new()
        .with_state(baseline)
        .with_blocked(blocked_baseline.mode(), blocked_baseline)
        .map_err(RunError::Store)?
        .with_retention(retention)
        .with_now(inputs.now.clone());
    let _ = lock.commit_pass(commit).map_err(RunError::Store)?;
    Ok(())
}

pub(super) fn persist_diff_pass(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    prepared: &crate::run::PreparedPass,
    options: RunPassOptions<'_>,
    completion_confirm_secs: u64,
) -> Result<(), RunError> {
    crate::lifecycle::sync_github_pass_lifecycles(
        state,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        &inputs.degraded,
        inputs.github_scope.as_ref(),
        options.planning,
        &inputs.now,
        completion_confirm_secs,
    );
    let retention = StoreRetentionPolicy::default();
    let _ = state.compact(&inputs.now, &retention);
    let commit = PassCommit::new()
        .with_state(state)
        .with_blocked(prepared.blocked_state.mode(), &prepared.blocked_state)
        .map_err(RunError::Store)?
        .with_retention(retention)
        .with_now(inputs.now.clone());
    let _ = lock.commit_pass(commit).map_err(RunError::Store)?;
    crate::control::acknowledge(lock.paths(), &prepared.applied_controls)
        .map_err(RunError::Store)?;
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
        inputs.github_scope.as_ref(),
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
        inputs.github_scope.as_ref(),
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
