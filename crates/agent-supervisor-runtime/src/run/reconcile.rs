use super::{
    BlockedTrackerState, DegradedScopes, KIND_FINISHED_WITHOUT_PR, PassInputs, PreparedPass,
    ReevaluationOutcome, RunError, blocked, evaluate, evaluate_pending_decision_with_herdr,
    personal, planning,
};
use agent_supervisor_domain::{AdapterId, AdapterResult, EventId, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    claims::{ActionTrace, ClaimStore},
    store::{
        DecisionId, DecisionRecord, DecisionStatus, HandledRecord, MachineState, RunMode,
        StatePaths,
    },
};
use std::collections::{BTreeMap, BTreeSet};

use crate::plan::PlanPolicy;
use agent_supervisor_store::session_events::SessionEventConfig;

pub(super) fn prepare_pass(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: &PlanPolicy,
    session_events_config: SessionEventConfig,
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
    let pre_prune_pools = super::provider_circuits::capture_terminal_pools(state);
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
    let (requeued_decisions, recovered_handled) = if inputs.mode == RunMode::Live {
        reconcile_sent_decisions(state, inputs, paths, policy.webhook_retry)?
    } else {
        (Vec::new(), Vec::new())
    };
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
    let prepared_session_events = super::session_events::ingest_and_reconcile(
        state,
        &inputs.herdr_snapshot,
        paths,
        &inputs.now,
        session_events_config,
        policy,
        &pre_prune_pools,
    )?;
    escalate_session_traced_requeued(state, inputs, &requeued_decisions)?;
    super::provider_circuits::reconcile_circuits(
        state,
        &inputs.herdr_snapshot,
        policy,
        &inputs.now,
        &pruned_works,
    )?;
    obsoleted_decisions.extend(planning::discard_ineligible_pending(
        state,
        &inputs.herdr_snapshot,
        policy,
        &inputs.now,
    )?);
    created_decisions.extend(inputs.enqueue(state, paths, policy)?);
    planning::refresh_ignored(state, &inputs.herdr_snapshot, paths)?;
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
        consumed_session_events: prepared_session_events.consumed,
        recovered_handled,
        session_events_report: prepared_session_events.report,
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

pub(super) fn pending_decision_ids(state: &MachineState) -> Vec<DecisionId> {
    state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .map(|decision| decision.id().clone())
        .collect()
}

pub(super) fn queue_new_decisions(
    state: &mut MachineState,
    candidates: Vec<DecisionRecord>,
    paths: &StatePaths,
    event_reasons: &mut BTreeMap<EventId, String>,
) -> Result<Vec<DecisionId>, RunError> {
    let mut created_decisions = Vec::new();
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    for candidate in candidates {
        if super::human::is_inactive_pr_decision(&candidate) {
            continue;
        }
        if candidate
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
        {
            for event in candidate.event_ids() {
                event_reasons.insert(event.clone(), "Work item ignored by operator".to_owned());
            }
            continue;
        }
        if state.find_decision(candidate.id()).is_none() {
            let id = candidate.id().clone();
            state
                .insert_pending_decision(candidate)
                .map_err(RunError::Store)?;
            created_decisions.push(id);
        }
    }

    Ok(created_decisions)
}

fn reconcile_sent_decisions(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: crate::webhook::DecisionRetryPolicy,
) -> Result<(Vec<DecisionId>, Vec<HandledRecord>), RunError> {
    let summary =
        crate::webhook::reconcile_decisions(state, paths, &inputs.now, policy).map_err(|err| {
            RunError::WakeupDispatch {
                message: err.to_string(),
            }
        })?;
    let mut recovered_handled = Vec::new();
    let mut still_requeued = Vec::new();
    for id in summary.requeued_decisions {
        if let Some(trace) = detect_marked_workspace_trace(inputs, &id) {
            let claim = trace
                .marker()
                .map(|marker| marker.claim_number().as_non_zero());
            let note = trace
                .summary_note()
                .map_err(|err| RunError::WakeupDispatch {
                    message: err.to_string(),
                })?;
            state
                .mark_decision_handled(&id, inputs.now.clone(), claim, Some(note.clone()))
                .map_err(RunError::Store)?;
            recovered_handled.push(HandledRecord::new(
                id,
                inputs.now.clone(),
                claim,
                Some(note),
            ));
            continue;
        }
        if escalate_if_unmarked_trace(state, inputs, &id)? {
            continue;
        }
        still_requeued.push(id);
    }
    Ok((still_requeued, recovered_handled))
}

fn detect_marked_workspace_trace(inputs: &PassInputs, id: &DecisionId) -> Option<ActionTrace> {
    for agent in inputs.herdr_snapshot.agents() {
        let Ok(workspace_id) = NonEmptyText::parse(agent.workspace_id().as_str()) else {
            continue;
        };
        if let Some(trace) =
            ActionTrace::detect_workspace(workspace_id.clone(), agent.workspace_id().as_str(), id)
                .or_else(|| {
                    ActionTrace::detect_workspace(workspace_id, agent.terminal_id().as_str(), id)
                })
        {
            return Some(trace);
        }
    }
    for worktree in &inputs.active_worktrees {
        let Ok(workspace_id) = NonEmptyText::parse(worktree.workspace_id.as_str()) else {
            continue;
        };
        let path_text = worktree.checkout_path.to_string_lossy();
        if let Some(trace) =
            ActionTrace::detect_workspace(workspace_id.clone(), worktree.workspace_id.as_str(), id)
                .or_else(|| ActionTrace::detect_workspace(workspace_id, &path_text, id))
        {
            return Some(trace);
        }
    }
    None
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
    if has_agent_or_worktree || has_session_event_trace(state, &decision, &work_id) {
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

fn escalate_session_traced_requeued(
    state: &mut MachineState,
    inputs: &PassInputs,
    requeued: &[DecisionId],
) -> Result<(), RunError> {
    for id in requeued {
        let _ = escalate_if_unmarked_trace(state, inputs, id)?;
    }
    Ok(())
}

fn has_session_event_trace(state: &MachineState, decision: &DecisionRecord, work_id: &str) -> bool {
    let last_sent = decision
        .transitions()
        .iter()
        .rev()
        .find(|transition| transition.to() == DecisionStatus::Sent)
        .map(agent_supervisor_store::store::DecisionTransition::at);
    state
        .planning()
        .session_events
        .sessions
        .values()
        .any(|obs| {
            obs.work_id.as_deref() == Some(work_id)
                && last_sent.is_none_or(|sent| &obs.last_ingested_at >= sent)
        })
}

pub(super) fn should_reevaluate_decision(status: DecisionStatus, mode: RunMode) -> bool {
    status == DecisionStatus::Pending || (mode == RunMode::DryRun && status == DecisionStatus::Sent)
}

pub(super) fn obsolete_unjustified_decisions(
    state: &mut MachineState,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    herdr: &HerdrSnapshot,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let to_obsolete: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter(|d| {
            should_reevaluate_decision(d.status(), state.mode())
                || (d.kind().as_str() == KIND_FINISHED_WITHOUT_PR && d.status().is_active())
        })
        .filter_map(|decision| {
            match evaluate_pending_decision_with_herdr(
                decision,
                refreshed_adapter,
                degraded,
                state,
                herdr,
            ) {
                ReevaluationOutcome::Obsolete { reason } => Some((decision.id().clone(), reason)),
                ReevaluationOutcome::Justified | ReevaluationOutcome::DeferredDegraded => None,
            }
        })
        .collect();

    let mut obsoleted_ids = Vec::with_capacity(to_obsolete.len());
    for (id, reason_raw) in to_obsolete {
        let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
        state
            .mark_decision_obsolete(&id, now.clone(), reason)
            .map_err(RunError::Store)?;
        obsoleted_ids.push(id);
    }
    Ok(obsoleted_ids)
}

pub(super) fn classify_pending_decisions(
    state: &MachineState,
    paths: &StatePaths,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Result<(Vec<DecisionRecord>, usize), RunError> {
    let claims = ClaimStore::new(paths.clone());
    let mut justified = Vec::new();
    let mut deferred: usize = 0;

    for decision in state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Pending && !d.has_unverified_direct_submission())
    {
        if claims
            .read_lease(decision.id())
            .map_err(|err| RunError::WakeupDispatch {
                message: err.to_string(),
            })?
            .is_some()
        {
            continue;
        }
        if decision.kind().as_str() == super::human::REVIEW_REQUESTED {
            if super::human::review_is_justified(state, refreshed, decision, policy) {
                justified.push(decision.clone());
            }
            continue;
        }
        match refreshed
            .iter()
            .map(|(adapter, degraded)| {
                evaluate_pending_decision_with_herdr(decision, *adapter, degraded, state, herdr)
            })
            .find(|outcome| *outcome != ReevaluationOutcome::DeferredDegraded)
            .unwrap_or(ReevaluationOutcome::DeferredDegraded)
        {
            ReevaluationOutcome::Justified => {
                if personal::may_dispatch_for_policy(decision, state, policy) {
                    justified.push(decision.clone());
                }
            }
            ReevaluationOutcome::DeferredDegraded => deferred = deferred.saturating_add(1),
            ReevaluationOutcome::Obsolete { .. } => {}
        }
    }

    Ok((justified, deferred))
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
        retain_obsoleted_cleanup_evidence(state, id.as_str());
        state
            .planning_mut()
            .executions
            .retain(|_, execution| execution.decision_id != id.as_str());
        ids.push(id);
    }
    Ok(ids)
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
                agent_supervisor_store::cleanup::RetainedExecution {
                    decision_id: execution.decision_id.clone(),
                    before_completion: execution.before_completion,
                    completion: execution.completion.clone(),
                },
            )
        })
        .collect();
    for (work, terminal, evidence) in retained {
        let record = state
            .planning_mut()
            .session_cleanups
            .entry(terminal)
            .or_insert_with(|| {
                agent_supervisor_store::cleanup::SessionCleanup::new(work.clone(), None)
            });
        if !record.closed && record.work_id == work {
            record.retained = Some(evidence);
        }
    }
}
