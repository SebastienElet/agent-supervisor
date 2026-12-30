mod decisions;

pub(super) use decisions::{
    build_derived_decision, classify_pending_decisions, has_linear_ticket_event,
    hashed_decision_id, mark_decisions_obsolete, obsolete_unjustified_decisions,
    pending_decision_ids, queue_new_decisions, should_reevaluate_decision,
};

use std::collections::BTreeSet;

use agent_supervisor_domain::{AdapterResult, EventId, NonEmptyText};
use agent_supervisor_store::store::{
    DecisionId, DecisionStatus, MachineState, RunMode, StatePaths,
};

use super::{
    BlockedTrackerState, PassInputs, PreparedPass, RunError, blocked, evaluate, personal, planning,
};
use crate::plan::PlanPolicy;

pub(super) fn prepare_pass(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: &PlanPolicy,
    completion_confirm_secs: u64,
) -> Result<PreparedPass, RunError> {
    let mut blocked_state = blocked::load_blocked_state(paths)?
        .unwrap_or_else(|| BlockedTrackerState::empty(inputs.mode, inputs.now.clone()));

    state
        .set_updated_at(inputs.now.clone())
        .map_err(RunError::Store)?;

    let new_events = collect_new_events(state, &inputs.adapter_results);
    state.set_live_adapters(&inputs.adapter_results);
    let mut obsoleted_decisions = obsolete_closed_pr_decisions(state, inputs)?;
    personal::preserve_uncertain_ticket_submissions(state, inputs)?;
    let pre_prune_works: BTreeSet<String> = state.planning().executions.keys().cloned().collect();
    obsoleted_decisions.extend(super::dispatch::prune_bindings(
        state,
        &inputs.herdr_snapshot,
        &inputs.now,
    )?);
    let pruned_works: Vec<String> = pre_prune_works
        .into_iter()
        .filter(|work| !state.planning().executions.contains_key(work))
        .collect();
    obsoleted_decisions.extend(super::human::reconcile(state, inputs, policy)?);
    let operator_questions = super::human::surface_questions(state, inputs, paths, policy)?;
    if inputs.mode == RunMode::Live {
        reconcile_sent_decisions(state, inputs, paths, policy.webhook_retry)?;
    }
    let evaluate::DecisionDerivation {
        decisions: mut candidates,
        reasons: mut event_reasons,
    } = inputs.derive_decisions(state, &new_events, &mut obsoleted_decisions)?;
    let blocked_decisions = blocked::evaluate_pass_and_apply_obsoletions(
        &mut blocked_state,
        state,
        &inputs.blocked_context(),
        &mut obsoleted_decisions,
    )?;
    candidates.extend(
        blocked_decisions
            .into_iter()
            .filter(|decision| !super::human::terminal_linear_stall(decision, inputs, policy)),
    );

    let candidates = planning::filter_resolved_candidates(
        candidates,
        state,
        &inputs.herdr_snapshot,
        policy,
        &mut event_reasons,
    );
    let mut created_decisions = queue_new_decisions(state, candidates, paths, &mut event_reasons)?;
    created_decisions.extend(operator_questions);

    let applied_controls =
        crate::control::apply(state, paths, &inputs.now).map_err(RunError::Store)?;
    super::provider_circuits::reconcile_circuits(
        state,
        &inputs.herdr_snapshot,
        policy,
        &inputs.now,
        &pruned_works,
    )?;
    obsoleted_decisions.extend(personal::reconcile_post_merge_validations(
        state,
        &inputs.degraded,
        &inputs.now,
        policy,
    )?);
    obsoleted_decisions.extend(planning::discard_ineligible_pending(
        state,
        &inputs.herdr_snapshot,
        policy,
        &inputs.now,
    )?);
    created_decisions.extend(inputs.enqueue(state, paths, policy)?);
    planning::refresh_ignored(state, &inputs.herdr_snapshot, paths)?;
    crate::lifecycle::sync_github_pass_lifecycles(
        state,
        &inputs.herdr_snapshot,
        &inputs.active_worktrees,
        &inputs.degraded,
        inputs.github_scope.as_ref(),
        policy,
        &inputs.now,
        completion_confirm_secs,
    );
    let planned = if crate::control::is_paused(paths).map_err(RunError::Store)? {
        let mut paused_state = state.clone();
        paused_state
            .planning_mut()
            .paused_repositories
            .extend(policy.repositories.keys().cloned());
        inputs.plan(&paused_state, policy, paths)?
    } else {
        inputs.plan(state, policy, paths)?
    };

    Ok(PreparedPass {
        blocked_state,
        new_events,
        obsoleted_decisions,
        created_decisions,
        event_reasons,
        applied_controls,
        planned,
    })
}

pub(super) fn collect_new_events(
    state: &mut MachineState,
    results: &[AdapterResult],
) -> Vec<EventId> {
    let mut new_events = Vec::new();
    for result in results {
        new_events.extend(state.collect_events(result));
    }
    let mut seen = BTreeSet::new();
    new_events.retain(|event| seen.insert(event.clone()));
    new_events
}

fn reconcile_sent_decisions(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: crate::webhook::DecisionRetryPolicy,
) -> Result<(), RunError> {
    let summary =
        crate::webhook::reconcile_decisions(state, paths, &inputs.now, policy).map_err(|err| {
            RunError::WakeupDispatch {
                message: err.to_string(),
            }
        })?;
    for id in summary.requeued_decisions {
        let _ = escalate_if_unmarked_trace(state, inputs, &id)?;
    }
    Ok(())
}

fn escalate_if_unmarked_trace(
    state: &mut MachineState,
    inputs: &PassInputs,
    id: &DecisionId,
) -> Result<bool, RunError> {
    let Some(decision) = state.active_decision(id).cloned() else {
        return Ok(false);
    };
    if decision.status() != DecisionStatus::Pending
        || decision.kind().as_str() != evaluate::KIND_ISSUE_START
    {
        return Ok(false);
    }
    let Some(work_id) = planning::decision_work_id(&decision, state, &inputs.herdr_snapshot) else {
        return Ok(false);
    };
    if inputs
        .herdr_snapshot
        .active_issue_sessions()
        .iter()
        .any(|key| key.as_str() == work_id)
    {
        return Ok(false);
    }
    let has_agent_or_worktree = inputs
        .herdr_snapshot
        .agents()
        .iter()
        .any(|agent| agent.issue_key().is_some_and(|key| key.as_str() == work_id))
        || inputs.active_worktrees.iter().any(|worktree| {
            worktree
                .issue_key
                .as_ref()
                .is_some_and(|key| key.as_str() == work_id)
        });
    if has_agent_or_worktree {
        let reason = NonEmptyText::parse(format!(
            "Observed session or worktree trace for {work_id} after delivery timeout; previous result is uncertain; inspect existing session before relaunch"
        ))
        .map_err(RunError::Validation)?;
        state
            .await_decision_human(id, inputs.now.clone(), reason)
            .map_err(RunError::Store)?;
        return Ok(true);
    }
    Ok(false)
}

fn obsolete_closed_pr_decisions(
    state: &mut MachineState,
    inputs: &PassInputs,
) -> Result<Vec<DecisionId>, RunError> {
    let obsolete: Vec<_> = state
        .decisions()
        .iter()
        .filter_map(|decision| {
            inputs.degraded.iter().find_map(|(adapter, degraded)| {
                evaluate::closed_work_reason(decision, *adapter, degraded, state.adapters())
                    .map(|reason| (decision.id().clone(), reason))
            })
        })
        .collect();
    let mut ids = Vec::new();
    for (id, reason) in obsolete {
        state
            .mark_decision_obsolete(
                &id,
                inputs.now.clone(),
                NonEmptyText::parse(reason).map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
        retire_obsoleted_execution(state, id.as_str());
        ids.push(id);
    }
    Ok(ids)
}

pub(in crate::run) fn retire_obsoleted_execution(state: &mut MachineState, decision_id: &str) {
    retain_obsoleted_cleanup_evidence(state, decision_id);
    state
        .planning_mut()
        .executions
        .retain(|_, execution| execution.decision_id != decision_id);
}

fn retain_obsoleted_cleanup_evidence(state: &mut MachineState, decision_id: &str) {
    let retained: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            execution.decision_id == decision_id && execution.submitted && execution.verified
        })
        .map(|(work, execution)| {
            (
                work.clone(),
                execution.terminal_id.clone(),
                crate::run::ticket_event_for_decision(state, &execution.decision_id, work),
                agent_supervisor_store::cleanup::RetainedExecution {
                    decision_id: execution.decision_id.clone(),
                    before_completion: execution.before_completion,
                    completion: execution.completion.clone(),
                },
            )
        })
        .collect();
    for (work, terminal, delivered_event, evidence) in retained {
        let record = state
            .planning_mut()
            .session_cleanups
            .entry(terminal)
            .or_insert_with(|| {
                let mut cleanup =
                    agent_supervisor_store::cleanup::SessionCleanup::new(work.clone(), None);
                cleanup.delivered_event.clone_from(&delivered_event);
                cleanup
            });
        if !record.closed && record.work_id == work {
            if record.delivered_event.is_none() {
                record.delivered_event = delivered_event;
            }
            record.retained = Some(evidence);
        }
    }
}
