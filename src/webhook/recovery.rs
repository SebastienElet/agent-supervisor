use std::time::Duration;

use crate::{
    claims::{ClaimStore, add_duration},
    state::{NonEmptyText, Timestamp},
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState, StatePaths, StateStore},
};

use super::WebhookError;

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
}

/// Reconciles active `sent` decisions against `handled/` and `claims/`.
///
/// - If `handled/<id>` exists, marks the decision `handled` and archives it into `history`.
/// - If `claims/<id>` exists (active, renewed, or expired awaiting trace-checked recovery), leaves
///   the decision untouched so no duplicate wake-up is sent.
/// - If neither `handled/<id>` nor `claims/<id>` exists and at least `timeout` (default 30 min)
///   has elapsed since the latest `sent` transition, requeues the decision back to `pending` so
///   the caller re-evaluates it against current state before resending.
///
/// Fails closed if `handled/` or `claims/` records are unreadable or corrupt, or if `now`
/// precedes a `sent` decision's timestamp.
///
/// # Errors
/// Returns [`WebhookError`] on invalid timeout, clock regression, corrupt claim/handled files, or
/// state transition failure.
pub fn reconcile_unacknowledged_sent(
    state: &mut MachineState,
    paths: &StatePaths,
    now: &Timestamp,
    timeout: Duration,
) -> Result<SentReconcileSummary, WebhookError> {
    if timeout.is_zero() {
        return Err(WebhookError::InvalidConfig {
            field: "sent_ack_timeout",
            reason: "sent acknowledgement timeout must be > 0",
        });
    }

    let store = StateStore::new(paths.root(), paths.mode());
    let claims = ClaimStore::new(paths.clone());

    let sent_ids: Vec<DecisionId> = state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Sent)
        .filter(|decision| {
            !state.planning().executions.values().any(|execution| {
                execution.submitted && execution.decision_id == decision.id().as_str()
            })
        })
        .map(|decision| decision.id().clone())
        .collect();

    let mut summary = SentReconcileSummary::default();

    for id in sent_ids {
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

        let sent_at = latest_sent_timestamp(&decision);
        let deadline = add_duration(sent_at, timeout)?;
        if now >= &deadline {
            let reason = NonEmptyText::parse(REQUEUE_REASON_UNACKNOWLEDGED).map_err(|_| {
                WebhookError::InvalidConfig {
                    field: "requeue_reason",
                    reason: "requeue reason failed text validation",
                }
            })?;
            state.requeue_decision_pending(&id, now.clone(), reason)?;
            summary.requeued_decisions.push(id);
        } else {
            summary.waiting_decisions.push(id);
        }
    }

    Ok(summary)
}

fn latest_sent_timestamp(decision: &DecisionRecord) -> &Timestamp {
    decision
        .transitions()
        .iter()
        .rev()
        .find(|transition| transition.to() == DecisionStatus::Sent)
        .map_or_else(|| decision.updated_at(), |transition| transition.at())
}
