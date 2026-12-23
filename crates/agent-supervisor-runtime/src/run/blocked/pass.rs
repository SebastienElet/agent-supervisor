use super::{
    BlockedConfig, BlockedScope, BlockedTrackerState, DegradedScopes, RunError, WorkKey,
    WorkObservation, should_reevaluate_decision,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, NonEmptyText, PullRequestState, Timestamp,
};
use agent_supervisor_process::herdr::{ActiveWorktree, AgentStatus, HerdrSnapshot};
use agent_supervisor_store::{
    planning::Execution,
    store::{DecisionId, DecisionRecord, MachineState},
};
use std::collections::BTreeMap;

pub(in crate::run) struct BlockedPassContext<'a> {
    pub herdr: &'a HerdrSnapshot,
    pub worktrees: &'a [ActiveWorktree],
    pub scope: &'a BlockedScope,
    pub refreshed: &'a BTreeMap<AdapterId, DegradedScopes>,
    pub now: &'a Timestamp,
    pub config: BlockedConfig,
}

pub(in crate::run) fn baseline_state(
    baseline: &MachineState,
    ctx: &BlockedPassContext<'_>,
) -> Result<(BlockedTrackerState, Vec<DecisionRecord>), RunError> {
    let mut blocked_state = BlockedTrackerState::empty(baseline.mode(), ctx.now.clone());
    let observations = collect_pass_observations(
        ctx.herdr,
        ctx.worktrees,
        ctx.scope,
        &baseline.planning().executions,
        baseline.adapters(),
        ctx.refreshed,
    );
    blocked_state.seed_baseline(ctx.now.clone(), observations.clone())?;
    let evaluation = blocked_state.evaluate_observations(
        ctx.now.clone(),
        ctx.config,
        observations,
        |key| is_work_deferred(key, ctx.refreshed),
        |_| None,
    )?;
    Ok((blocked_state, evaluation.new_decisions))
}

pub(in crate::run) fn evaluate_pass_and_apply_obsoletions(
    blocked_state: &mut BlockedTrackerState,
    state: &mut MachineState,
    ctx: &BlockedPassContext<'_>,
    obsoleted_decisions: &mut Vec<DecisionId>,
) -> Result<Vec<DecisionRecord>, RunError> {
    let observations = collect_pass_observations(
        ctx.herdr,
        ctx.worktrees,
        ctx.scope,
        &state.planning().executions,
        state.adapters(),
        ctx.refreshed,
    );
    let eval = blocked_state.evaluate_observations(
        ctx.now.clone(),
        ctx.config,
        observations,
        |key| is_work_deferred(key, ctx.refreshed),
        |id| state.find_decision(id).map(DecisionRecord::status),
    )?;
    for (id, reason_raw) in eval.obsolete_decisions {
        if state
            .active_decision(&id)
            .is_some_and(|decision| should_reevaluate_decision(decision.status(), state.mode()))
        {
            let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
            state
                .mark_decision_obsolete(&id, ctx.now.clone(), reason)
                .map_err(RunError::Store)?;
            obsoleted_decisions.push(id);
        }
    }
    Ok(eval.new_decisions)
}

pub(in crate::run) fn collect_pass_observations(
    herdr: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    scope: &BlockedScope,
    executions: &BTreeMap<String, Execution>,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> Vec<WorkObservation> {
    let mut observations = Vec::new();

    for adapter in adapters.values() {
        for pr in adapter.pull_requests() {
            let key = pr.key();
            if is_work_deferred(&WorkKey::PullRequest(key.clone()), refreshed) {
                continue;
            }
            if pr.state() == PullRequestState::Open {
                observations.push(WorkObservation::from_pull_request(pr));
            }
        }
    }

    for agent in herdr.agents() {
        if agent.agent().is_some()
            && agent.status() != AgentStatus::Done
            && scope.matches_herdr_agent(agent, worktrees, executions)
        {
            observations.push(WorkObservation::from_herdr_agent(agent));
        }
    }

    observations
}

pub(in crate::run) fn is_work_deferred(
    key: &WorkKey,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> bool {
    match key {
        WorkKey::PullRequest(pr_key) => refreshed
            .iter()
            .find(|(adapter, _)| adapter.supports_forge(pr_key.forge()))
            .is_none_or(|(_, degraded)| degraded.covers_pr(pr_key)),
        WorkKey::HerdrAgent(_) => false,
    }
}
