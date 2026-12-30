use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::route::RouteDecision;
use agent_supervisor_store::store::{DecisionRecord, DeliveryChannel, MachineState, RunLock};

use super::{
    DispatchResult, RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome,
    extract_wakeup_timestamps, record_sent_items, unsubmitted,
};
use crate::plan::PlanPolicy;

#[expect(
    clippy::too_many_arguments,
    reason = "direct dispatch iterates planned launches with per-candidate rollback and persistence"
)]
pub(super) fn dispatch_direct_batch(
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
    route: &RouteDecision,
    selected_items: &[crate::plan::PlannedItem],
    selected: &[Candidate],
    decisions: &[DecisionRecord],
    dispatcher: &dyn WakeupDispatcher,
    policy: &PlanPolicy,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    let mut any_sent = false;
    let mut any_skipped = false;
    for ((item, candidate), decision) in selected_items
        .iter()
        .zip(selected.iter())
        .zip(decisions.iter())
    {
        let previous = state.clone();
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
            Err(error) => {
                let rejected = matches!(
                    error,
                    RunError::WebhookRejected {
                        status_code: 300..=599
                    }
                );
                let failed_start = matches!(error, RunError::WakeupDispatch { .. })
                    && unsubmitted(state, candidate);
                if rejected || failed_start {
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
                any_sent = true;
                record_sent_items(
                    state,
                    std::slice::from_ref(decision),
                    std::slice::from_ref(item),
                    now,
                    DeliveryChannel::Direct,
                    result,
                )?;
                lock.save_state(state).map_err(RunError::Store)?;
            }
            WakeupOutcome::Skipped => {
                any_skipped = true;
                lock.save_state(state).map_err(RunError::Store)?;
            }
        }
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
