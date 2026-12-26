use super::{
    BlockedConfig, BlockedScope, BlockedTrackerState, DegradedScopes, KIND_DECLARED_BLOCKED,
    RunError, WorkKey, WorkObservation, should_reevaluate_decision,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, NonEmptyText, PullRequestState, Timestamp,
};
use agent_supervisor_process::herdr::{ActiveWorktree, AgentStatus, HerdrId, HerdrSnapshot};
use agent_supervisor_store::{
    planning::Execution,
    store::{DecisionId, DecisionRecord, MachineState, RunMode},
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
        |key| is_work_deferred(key, ctx.herdr, ctx.refreshed),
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
    if ctx.now >= blocked_state.updated_at() {
        restore_active_herdr_blocked_decisions(blocked_state, state, &observations, ctx.now);
    }
    let eval = blocked_state.evaluate_observations(
        ctx.now.clone(),
        ctx.config,
        observations,
        |key| is_work_deferred(key, ctx.herdr, ctx.refreshed),
        |id| state.find_decision(id).map(DecisionRecord::status),
    )?;
    for (id, reason_raw) in eval.obsolete_decisions {
        if state
            .active_decision(&id)
            .is_some_and(|decision| should_obsolete_blocked_decision(decision, state.mode()))
        {
            let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
            state
                .mark_decision_obsolete(&id, ctx.now.clone(), reason)
                .map_err(RunError::Store)?;
            obsoleted_decisions.push(id);
        }
    }
    let stale_herdr: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter_map(|decision| {
            stale_herdr_blocked_reason(decision, blocked_state, ctx, &state.planning().executions)
                .map(|reason| (decision.id().clone(), reason))
        })
        .collect();
    for (id, reason_raw) in stale_herdr {
        let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
        state
            .mark_decision_obsolete(&id, ctx.now.clone(), reason)
            .map_err(RunError::Store)?;
        obsoleted_decisions.push(id);
    }
    Ok(eval.new_decisions)
}

fn herdr_declared_blocked_event(decision: &DecisionRecord) -> Option<(&HerdrId, AgentStatus, u64)> {
    if decision.kind().as_str() != KIND_DECLARED_BLOCKED {
        return None;
    }
    let [event] = decision.event_ids() else {
        return None;
    };
    match event {
        EventId::Herdr {
            terminal_id,
            status,
            state_change_seq,
        } => Some((terminal_id, *status, *state_change_seq)),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. }
        | EventId::Ticket { .. }
        | EventId::TicketComment { .. } => None,
    }
}

fn should_obsolete_blocked_decision(decision: &DecisionRecord, mode: RunMode) -> bool {
    should_reevaluate_decision(decision.status(), mode)
        || herdr_declared_blocked_event(decision).is_some()
}

fn restore_active_herdr_blocked_decisions(
    blocked_state: &mut BlockedTrackerState,
    state: &MachineState,
    observations: &[WorkObservation],
    now: &Timestamp,
) {
    for obs in observations {
        let WorkKey::HerdrAgent(terminal_id) = &obs.key else {
            continue;
        };
        let Some(progress) = obs.progress.herdr.as_ref() else {
            continue;
        };
        if progress.status != AgentStatus::Blocked {
            continue;
        }
        if let Some(decision) = state.decisions().iter().find(|decision| {
            herdr_declared_blocked_event(decision).is_some_and(|(id, status, seq)| {
                id == terminal_id
                    && status == AgentStatus::Blocked
                    && seq == progress.state_change_seq
            })
        }) {
            let last_progress_at = if decision.created_at() <= now {
                decision.created_at().clone()
            } else {
                now.clone()
            };
            blocked_state.restore_herdr_tracked_decision(
                obs.key.clone(),
                obs.progress.clone(),
                last_progress_at,
                decision.id().clone(),
            );
        }
    }
}

fn stale_herdr_blocked_reason(
    decision: &DecisionRecord,
    blocked_state: &BlockedTrackerState,
    ctx: &BlockedPassContext<'_>,
    executions: &BTreeMap<String, Execution>,
) -> Option<String> {
    let (terminal_id, anchor_status, anchor_seq) = herdr_declared_blocked_event(decision)?;
    let key = WorkKey::HerdrAgent(terminal_id.clone());
    if blocked_state
        .works()
        .get(&key)
        .and_then(|tracked| tracked.declared_decision_id.as_ref())
        == Some(decision.id())
    {
        return None;
    }
    let Some(agent) = ctx
        .herdr
        .agents()
        .iter()
        .find(|agent| agent.terminal_id() == terminal_id)
    else {
        return Some(format!("Herdr terminal `{terminal_id}` no longer exists"));
    };
    if ctx.herdr.is_workspace_unresolved(agent.workspace_id()) {
        return None;
    }
    if agent.agent().is_none() || agent.status() == AgentStatus::Done {
        return Some(format!(
            "Herdr terminal `{terminal_id}` is no longer active"
        ));
    }
    if !ctx
        .scope
        .matches_herdr_agent(agent, ctx.worktrees, executions)
    {
        return Some(format!(
            "Herdr terminal `{terminal_id}` is outside the configured blocked scope"
        ));
    }
    if agent.status() != anchor_status || agent.state_change_seq() != anchor_seq {
        return Some(format!("work item `{key}` made progress"));
    }
    Some(format!("work item `{key}` is no longer tracked"))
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
            if is_work_deferred(&WorkKey::PullRequest(key.clone()), herdr, refreshed) {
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
            && !herdr.is_workspace_unresolved(agent.workspace_id())
            && scope.matches_herdr_agent(agent, worktrees, executions)
        {
            observations.push(WorkObservation::from_herdr_agent(agent));
        }
    }

    observations
}

pub(in crate::run) fn is_work_deferred(
    key: &WorkKey,
    herdr: &HerdrSnapshot,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> bool {
    match key {
        WorkKey::PullRequest(pr_key) => refreshed
            .iter()
            .find(|(adapter, _)| adapter.supports_forge(pr_key.forge()))
            .is_none_or(|(_, degraded)| degraded.covers_pr(pr_key)),
        WorkKey::HerdrAgent(terminal_id) => herdr.agents().iter().any(|agent| {
            agent.terminal_id() == terminal_id
                && herdr.is_workspace_unresolved(agent.workspace_id())
        }),
    }
}
