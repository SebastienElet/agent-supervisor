use std::{collections::BTreeSet, time::Duration};

use agent_supervisor_domain::{
    ErrorCode, NonEmptyText, PR_HEAD_CHANGED_CODE, PartialError, PartialErrorScope, Timestamp,
    add_duration,
};
use agent_supervisor_planning::{Candidate, CandidateKind, Reason, Workload};
use agent_supervisor_process::{herdr::HerdrSnapshot, route::RouteDecision};
use agent_supervisor_store::store::{
    DecisionRecord, DeliveryChannel, MachineState, RunLock, StatePaths,
};

use super::{
    DispatchResult, RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome,
    extract_wakeup_timestamps, record_sent_items, unsubmitted, verify::select_dispatch_batch,
};
use crate::{
    plan::{Plan, PlanPolicy, PlanSnapshot, PlannedItem},
    run::planning,
};

const CANDIDATE_DISPATCH_BACKOFF: Duration = Duration::from_secs(300);

pub(in crate::run) fn schedule_dispatch_backoff(
    state: &mut MachineState,
    candidate_id: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    let until = add_duration(now, CANDIDATE_DISPATCH_BACKOFF).map_err(RunError::Validation)?;
    state
        .planning_mut()
        .retry_after
        .insert(candidate_id.to_owned(), until);
    Ok(())
}

fn sanitize_diagnostic(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "wakeup dispatch failed".to_owned();
    }
    if trimmed.chars().any(char::is_control) {
        trimmed
            .chars()
            .flat_map(char::escape_default)
            .collect::<String>()
    } else {
        trimmed.to_owned()
    }
}

fn record_candidate_dispatch_error(
    diagnostics: &mut Vec<PartialError>,
    candidate: &Candidate,
    message: &str,
) {
    let detail = format!(
        "dispatch failed for {}: {}",
        sanitize_diagnostic(&candidate.work_id),
        sanitize_diagnostic(message),
    );
    if let (Ok(code), Ok(text)) = (
        ErrorCode::parse("dispatch_failed"),
        NonEmptyText::parse(detail),
    ) {
        let entry = PartialError::new(PartialErrorScope::Adapter, Some(code), text);
        if !diagnostics.contains(&entry) {
            diagnostics.push(entry);
        }
    }
}

enum CandidateDispatch {
    Sent,
    Skipped { pr_head_changed: bool },
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-candidate dispatch handles rollback, diagnostics and persistence atomically"
)]
fn dispatch_direct_candidate(
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
    route: &RouteDecision,
    item: &PlannedItem,
    candidate: &Candidate,
    decision: &DecisionRecord,
    dispatcher: &dyn WakeupDispatcher,
    policy: &PlanPolicy,
    result: &mut DispatchResult,
) -> Result<CandidateDispatch, RunError> {
    let previous = state.clone();
    let partial_errors_before = result.partial_errors.len();
    let batch = WakeupBatch {
        evaluated_at: now.clone(),
        route: route.clone(),
        decisions: vec![decision.clone()],
    };
    let (outcome, receipt) = match dispatcher.dispatch_planned_with_diagnostics(
        lock,
        state,
        &batch,
        std::slice::from_ref(candidate),
        policy,
        &mut result.partial_errors,
    ) {
        Ok(delivery) => delivery,
        Err(RunError::WakeupDispatch { message }) => {
            if unsubmitted(state, candidate) {
                *state = previous;
            }
            let submitted = state
                .planning()
                .executions
                .get(&candidate.work_id)
                .is_some_and(|execution| {
                    execution.decision_id == candidate.id && execution.submitted
                });
            if !submitted {
                schedule_dispatch_backoff(state, &candidate.id, now)?;
            }
            record_candidate_dispatch_error(&mut result.partial_errors, candidate, &message);
            lock.save_state(state).map_err(RunError::Store)?;
            return Ok(CandidateDispatch::Skipped {
                pr_head_changed: false,
            });
        }
        Err(error) => {
            if matches!(
                error,
                RunError::WebhookRejected {
                    status_code: 300..=599
                }
            ) {
                *state = previous;
                lock.save_state(state).map_err(RunError::Store)?;
            }
            return Err(error);
        }
    };
    if let Some(receipt) = receipt {
        result.webhook_deliveries.push(receipt);
    }
    crate::run::dispatch::collect_new_log_partial_errors(
        &previous,
        state,
        decision,
        &mut result.partial_errors,
    )?;
    match outcome {
        WakeupOutcome::Sent => {
            record_sent_items(
                state,
                std::slice::from_ref(decision),
                std::slice::from_ref(item),
                now,
                DeliveryChannel::Direct,
                result,
            )?;
            lock.save_state(state).map_err(RunError::Store)?;
            Ok(CandidateDispatch::Sent)
        }
        WakeupOutcome::Skipped => {
            lock.save_state(state).map_err(RunError::Store)?;
            let pr_head_changed = result
                .partial_errors
                .get(partial_errors_before..)
                .is_some_and(|added| {
                    added
                        .iter()
                        .any(|err| err.code().map(ErrorCode::as_str) == Some(PR_HEAD_CHANGED_CODE))
                });
            Ok(CandidateDispatch::Skipped { pr_head_changed })
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "direct dispatch iterates planned launches with per-candidate rollback, persistence and moved-head slot backfill"
)]
pub(super) fn dispatch_direct_batch(
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
    route: &RouteDecision,
    initial_plan: &Plan,
    verified_snapshot: &PlanSnapshot,
    fresh_herdr: &HerdrSnapshot,
    justified_pending: &[DecisionRecord],
    dispatcher: &dyn WakeupDispatcher,
    policy: &PlanPolicy,
    paths: &StatePaths,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    let mut any_sent = false;
    let mut any_skipped = false;
    let mut sent_count = 0usize;
    let limit = dispatcher.batch_limit();
    let mut attempted_ids = BTreeSet::new();
    let mut backfill_snapshot = verified_snapshot.clone();
    let mut backfill_plan: Option<Plan> = None;
    let mut round_limit = limit;

    loop {
        if round_limit == 0 {
            break;
        }
        let current_plan = backfill_plan.as_ref().unwrap_or(initial_plan);
        let (selected_items, selected, decisions) =
            select_dispatch_batch(current_plan, justified_pending, round_limit);
        if decisions.is_empty() {
            break;
        }
        let mut freed_head_changed_slots = 0usize;
        for ((item, candidate), decision) in selected_items
            .iter()
            .zip(selected.iter())
            .zip(decisions.iter())
        {
            attempted_ids.insert(candidate.id.clone());
            match dispatch_direct_candidate(
                lock, state, now, route, item, candidate, decision, dispatcher, policy, result,
            )? {
                CandidateDispatch::Sent => {
                    any_sent = true;
                    sent_count += 1;
                    if item.candidate.kind != CandidateKind::Cleanup {
                        backfill_snapshot.workload.push(Workload {
                            work_id: item.candidate.work_id.clone(),
                            repository: item.candidate.repository.clone(),
                            active_slots: 1,
                            manual_slots: 0,
                            provider_pool: item.provider_pool.clone(),
                        });
                    }
                }
                CandidateDispatch::Skipped { pr_head_changed } => {
                    any_skipped = true;
                    if pr_head_changed {
                        freed_head_changed_slots += 1;
                    }
                }
            }
        }
        let has_capacity_waiting = current_plan.items.iter().any(|item| {
            matches!(
                item.reason,
                Reason::ActiveCapacity
                    | Reason::RepositoryCapacity
                    | Reason::OpenTaskCapacity
                    | Reason::ProviderCapacity
            ) && !attempted_ids.contains(&item.candidate.id)
        });
        let remaining_limit = limit.saturating_sub(sent_count);
        if freed_head_changed_slots == 0 || !has_capacity_waiting || remaining_limit == 0 {
            break;
        }
        backfill_snapshot
            .candidates
            .retain(|candidate| !attempted_ids.contains(&candidate.id));
        backfill_plan = Some(planning::evaluate_snapshot(
            state,
            fresh_herdr,
            policy,
            now,
            paths,
            &backfill_snapshot,
        )?);
        round_limit = remaining_limit.min(freed_head_changed_slots);
    }
    if any_sent {
        result.wakeups += 1;
        state.planning_mut().wakeups = extract_wakeup_timestamps(state)?;
        lock.save_state(state).map_err(RunError::Store)?;
    } else if any_skipped {
        result.skipped = true;
    }
    Ok(())
}
