use std::{num::NonZeroU32, time::Duration};

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::{
    claims::ClaimStore,
    store::{DecisionId, DecisionStatus, MachineState, StatePaths, StateStore},
};
use agent_supervisor_webhook::WebhookError;

use super::DecisionRetryPolicy;

pub const DEFAULT_SENT_ACK_TIMEOUT_SECS: u64 = 30 * 60;
pub const DEFAULT_SENT_ACK_TIMEOUT: Duration = Duration::from_secs(DEFAULT_SENT_ACK_TIMEOUT_SECS);

const REQUEUE_REASON_UNACKNOWLEDGED: &str =
    "sent decision unacknowledged without claim or handled record after timeout";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SentReconcileSummary {
    pub handled_decisions: Vec<DecisionId>,
    pub requeued_decisions: Vec<DecisionId>,
    pub claimed_decisions: Vec<DecisionId>,
    pub waiting_decisions: Vec<DecisionId>,
    pub exhausted_decisions: Vec<DecisionId>,
}

/// Reconciles acknowledgements and retries using the default delivery limit.
///
/// # Errors
/// Returns an error on invalid timeout, clock regression, corrupt records or invalid transitions.
pub fn reconcile_unacknowledged_sent(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
    timeout: Duration,
) -> Result<SentReconcileSummary, WebhookError> {
    let ack_timeout_secs = u32::try_from(timeout.as_secs())
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or(WebhookError::InvalidConfig {
            field: "sent_ack_timeout",
            reason: "timeout must be positive and fit in u32 seconds",
        })?;
    reconcile_decisions(
        state,
        paths,
        now,
        DecisionRetryPolicy {
            ack_timeout_secs,
            ..DecisionRetryPolicy::default()
        },
    )
}

/// Reconciles handled records for all active decisions and bounds unclaimed webhook retries.
///
/// Claims, including expired leases, prevent automatic retries. Exhausted decisions wait for
/// human input and remain eligible for acknowledgement and PR-lifecycle obsoletion.
///
/// # Errors
/// Returns an error on corrupt records, clock regression or invalid state transitions.
pub fn reconcile_decisions(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
    policy: DecisionRetryPolicy,
) -> Result<SentReconcileSummary, WebhookError> {
    let store = StateStore::new(paths.root(), paths.mode());
    let claims = ClaimStore::new(paths.clone());
    let ids: Vec<_> = state
        .decisions()
        .iter()
        .map(|decision| decision.id().clone())
        .collect();
    let mut summary = SentReconcileSummary::default();

    for id in ids {
        let Some(decision) = state.active_decision(&id).cloned() else {
            continue;
        };
        if now < decision.updated_at() {
            return Err(WebhookError::ClockRegression {
                previous: decision.updated_at().clone(),
                current: now.clone(),
            });
        }
        if let Some(handled) = store.read_handled_record(&id)? {
            state.mark_decision_handled(
                &id,
                now.clone(),
                handled.claim_number(),
                handled.summary().cloned(),
            )?;
            summary.handled_decisions.push(id);
            continue;
        }
        if claims.read_lease(&id)?.is_some() {
            summary.claimed_decisions.push(id);
            continue;
        }
        if state
            .planning()
            .executions
            .values()
            .any(|execution| execution.submitted && execution.decision_id == id.as_str())
            || decision.status() == DecisionStatus::Claimed
        {
            continue;
        }
        if decision.status() == DecisionStatus::AwaitingHuman {
            summary.exhausted_decisions.push(id);
        } else if policy.exhausted(&decision) {
            state.await_decision_human(
                &id,
                now.clone(),
                text("Webhook delivery limit reached; awaiting human input")?,
            )?;
            summary.exhausted_decisions.push(id);
        } else if let Some(deadline) = policy.retry_at(&decision)? {
            if now >= &deadline {
                state.requeue_decision_pending(
                    &id,
                    now.clone(),
                    text(REQUEUE_REASON_UNACKNOWLEDGED)?,
                )?;
                summary.requeued_decisions.push(id);
            } else {
                summary.waiting_decisions.push(id);
            }
        }
    }
    Ok(summary)
}

fn text(value: &str) -> Result<NonEmptyText, WebhookError> {
    NonEmptyText::parse(value).map_err(|_| WebhookError::InvalidConfig {
        field: "retry_reason",
        reason: "retry reason failed text validation",
    })
}
