use std::collections::BTreeMap;

use agent_supervisor_domain::{AdapterId, EventId, NonEmptyText, Timestamp, Tracker};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    derive_hashed_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunMode, StatePaths,
    },
};

use crate::{
    plan::PlanPolicy,
    run::{
        DegradedScopes, KIND_CLEANUP_REVISION_AMBIGUOUS, KIND_FINISHED_WITHOUT_PR,
        ReevaluationOutcome, RunError, evaluate_pending_decision_with_herdr, personal,
    },
};

pub(in crate::run) fn pending_decision_ids(state: &MachineState) -> Vec<DecisionId> {
    state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .map(|decision| decision.id().clone())
        .collect()
}

pub(in crate::run) fn queue_new_decisions(
    state: &mut MachineState,
    candidates: Vec<DecisionRecord>,
    paths: &StatePaths,
    event_reasons: &mut BTreeMap<EventId, String>,
) -> Result<Vec<DecisionId>, RunError> {
    let mut created_decisions = Vec::new();
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    for candidate in candidates {
        if crate::run::human::is_inactive_pr_decision(&candidate) {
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

pub(in crate::run) fn should_reevaluate_decision(status: DecisionStatus, mode: RunMode) -> bool {
    status == DecisionStatus::Pending || (mode == RunMode::DryRun && status == DecisionStatus::Sent)
}

pub(in crate::run) fn mark_decisions_obsolete(
    state: &mut MachineState,
    now: &Timestamp,
    entries: impl IntoIterator<Item = (DecisionId, String)>,
) -> Result<Vec<DecisionId>, RunError> {
    let mut ids = Vec::new();
    for (id, reason_raw) in entries {
        let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
        state
            .mark_decision_obsolete(&id, now.clone(), reason)
            .map_err(RunError::Store)?;
        ids.push(id);
    }
    Ok(ids)
}

pub(in crate::run) fn hashed_decision_id(
    prefix: &str,
    payload: &[u8],
) -> Result<DecisionId, RunError> {
    derive_hashed_decision_id(prefix, payload).map_err(RunError::Store)
}

pub(in crate::run) fn build_derived_decision(
    id: DecisionId,
    kind_raw: &str,
    origin: &DecisionRecord,
    summary_raw: &str,
    now: &Timestamp,
) -> Result<DecisionRecord, RunError> {
    let kind = DecisionKind::parse(kind_raw).map_err(RunError::Store)?;
    let mut decision = DecisionRecord::new_pending(
        id,
        kind,
        origin.event_ids().to_vec(),
        NonEmptyText::parse(summary_raw).map_err(RunError::Validation)?,
        now.clone(),
    )
    .map_err(RunError::Store)?;
    if let Some(origin_context) = origin.origin_context() {
        decision
            .set_origin_context(origin_context.clone())
            .map_err(RunError::Store)?;
    }
    Ok(decision)
}

pub(in crate::run) fn has_linear_ticket_event(decision: &DecisionRecord) -> bool {
    decision.event_ids().iter().any(|event| {
        matches!(
            event,
            EventId::Ticket {
                tracker: Tracker::Linear,
                ..
            } | EventId::TicketComment {
                tracker: Tracker::Linear,
                ..
            }
        )
    })
}

pub(in crate::run) fn obsolete_unjustified_decisions(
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
                || (matches!(
                    d.kind().as_str(),
                    KIND_FINISHED_WITHOUT_PR | KIND_CLEANUP_REVISION_AMBIGUOUS
                ) && d.status().is_active())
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

    mark_decisions_obsolete(state, now, to_obsolete)
}

pub(in crate::run) fn classify_pending_decisions(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> (Vec<DecisionRecord>, usize) {
    let mut justified = Vec::new();
    let mut deferred: usize = 0;

    for decision in state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Pending && !d.has_unverified_direct_submission())
    {
        if decision.kind().as_str() == crate::run::human::REVIEW_REQUESTED {
            if crate::run::human::review_is_justified(state, refreshed, decision, policy)
                && !crate::run::dispatch::review_yield::is_blocked_by_yield_policy(
                    state, decision, policy,
                )
            {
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
                if (decision.kind().as_str() != crate::run::KIND_POST_MERGE_VALIDATION
                    || personal::decision_matches_post_merge_request(decision, state, policy))
                    && personal::may_dispatch_for_policy(decision, state, policy)
                {
                    justified.push(decision.clone());
                }
            }
            ReevaluationOutcome::DeferredDegraded => deferred = deferred.saturating_add(1),
            ReevaluationOutcome::Obsolete { .. } => {}
        }
    }

    (justified, deferred)
}
