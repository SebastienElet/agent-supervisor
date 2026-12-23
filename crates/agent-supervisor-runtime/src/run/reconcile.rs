use super::{
    BlockedTrackerState, DegradedScopes, PassInputs, PreparedPass, ReevaluationOutcome, RunError,
    blocked, evaluate, evaluate_pending_decision, personal, planning,
};
use agent_supervisor_domain::{AdapterId, AdapterResult, EventId, NonEmptyText, Timestamp};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, MachineState, RunMode, StatePaths,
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
    if inputs.mode == RunMode::Live {
        reconcile_sent_decisions(state, paths, &inputs.now, policy.webhook_retry)?;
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
    candidates.extend(blocked_decisions);

    let mut created_decisions = queue_new_decisions(state, candidates, paths, &mut event_reasons)?;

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
        inputs.plan(&paused_state, policy)?
    } else {
        inputs.plan(state, policy)?
    };

    Ok(PreparedPass {
        blocked_state,
        new_events,
        obsoleted_decisions,
        created_decisions,
        event_reasons,
        applied_controls,
        consumed_session_events: prepared_session_events.consumed,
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
    paths: &StatePaths,
    now: &Timestamp,
    policy: crate::webhook::DecisionRetryPolicy,
) -> Result<(), RunError> {
    crate::webhook::reconcile_decisions(state, paths, now, policy)
        .map(|_| ())
        .map_err(|err| RunError::WakeupDispatch {
            message: err.to_string(),
        })
}

pub(super) fn should_reevaluate_decision(status: DecisionStatus, mode: RunMode) -> bool {
    status == DecisionStatus::Pending || (mode == RunMode::DryRun && status == DecisionStatus::Sent)
}

pub(super) fn obsolete_unjustified_decisions(
    state: &mut MachineState,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let to_obsolete: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter(|d| should_reevaluate_decision(d.status(), state.mode()))
        .filter_map(|decision| {
            match evaluate_pending_decision(decision, refreshed_adapter, degraded, state.adapters())
            {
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
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> (Vec<DecisionRecord>, usize) {
    let mut justified = Vec::new();
    let mut deferred: usize = 0;

    for decision in state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Pending)
    {
        match refreshed
            .iter()
            .map(|(adapter, degraded)| {
                evaluate_pending_decision(decision, *adapter, degraded, state.adapters())
            })
            .find(|outcome| *outcome != ReevaluationOutcome::DeferredDegraded)
            .unwrap_or(ReevaluationOutcome::DeferredDegraded)
        {
            ReevaluationOutcome::Justified => {
                if personal::may_dispatch(decision, state) {
                    justified.push(decision.clone());
                }
            }
            ReevaluationOutcome::DeferredDegraded => deferred = deferred.saturating_add(1),
            ReevaluationOutcome::Obsolete { .. } => {}
        }
    }

    (justified, deferred)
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
                evaluate::closed_pr_reason(decision, *adapter, degraded, state.adapters())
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
        state
            .planning_mut()
            .executions
            .retain(|_, execution| execution.decision_id != id.as_str());
        ids.push(id);
    }
    Ok(ids)
}
