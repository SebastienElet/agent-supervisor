use std::{error::Error, fmt, num::NonZeroU32, time::Duration};

use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::{
    claims::{ClaimError, ClaimStore},
    store::{
        DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState, StatePaths,
        StateStore, StoreError,
    },
};

use super::DecisionRetryPolicy;

pub const DEFAULT_SENT_ACK_TIMEOUT_SECS: u64 = 30 * 60;
pub const DEFAULT_SENT_ACK_TIMEOUT: Duration = Duration::from_secs(DEFAULT_SENT_ACK_TIMEOUT_SECS);

const REQUEUE_REASON_UNACKNOWLEDGED: &str =
    "sent decision unacknowledged without claim or handled record after timeout";

#[derive(Debug)]
pub enum WebhookRecoveryError {
    InvalidConfig {
        field: &'static str,
        reason: &'static str,
    },
    ClockRegression {
        previous: Timestamp,
        current: Timestamp,
    },
    Store(StoreError),
    Claim(ClaimError),
}

impl fmt::Display for WebhookRecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { field, reason } => {
                write!(
                    f,
                    "invalid webhook recovery configuration for `{field}`: {reason}"
                )
            }
            Self::ClockRegression { previous, current } => write!(
                f,
                "webhook reconciliation timestamp `{current}` precedes decision timestamp `{previous}`"
            ),
            Self::Store(err) => write!(f, "webhook state store error: {err}"),
            Self::Claim(err) => write!(f, "webhook claim store error: {err}"),
        }
    }
}

impl Error for WebhookRecoveryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Claim(err) => Some(err),
            Self::InvalidConfig { .. } | Self::ClockRegression { .. } => None,
        }
    }
}

impl From<StoreError> for WebhookRecoveryError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

impl From<ClaimError> for WebhookRecoveryError {
    fn from(value: ClaimError) -> Self {
        Self::Claim(value)
    }
}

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
) -> Result<SentReconcileSummary, WebhookRecoveryError> {
    let ack_timeout_secs = u32::try_from(timeout.as_secs())
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or(WebhookRecoveryError::InvalidConfig {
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

pub fn is_direct_delivery(decision: &DecisionRecord, state: &MachineState) -> bool {
    match decision.delivery_channel() {
        Some(DeliveryChannel::Direct) => true,
        Some(DeliveryChannel::Webhook) => false,
        None => state.planning().executions.values().any(|execution| {
            execution.submitted && execution.decision_id == decision.id().as_str()
        }),
    }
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
) -> Result<SentReconcileSummary, WebhookRecoveryError> {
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
            return Err(WebhookRecoveryError::ClockRegression {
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
        if is_direct_delivery(&decision, state) || decision.status() == DecisionStatus::Claimed {
            continue;
        }
        if decision.status() == DecisionStatus::AwaitingHuman {
            summary.exhausted_decisions.push(id);
            continue;
        }
        if decision.is_operator_notification()
            && (decision.status() == DecisionStatus::Pending
                || policy.exhausted(&decision)
                || policy
                    .retry_at(&decision)?
                    .is_some_and(|deadline| now >= &deadline))
            && decision
                .transitions()
                .iter()
                .any(|transition| transition.to() == DecisionStatus::Sent)
        {
            state.await_decision_human(
                &id,
                now.clone(),
                text("Notification already delivered; awaiting the operator")?,
            )?;
            summary.waiting_decisions.push(id);
            continue;
        }
        if policy.exhausted(&decision) {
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

fn text(value: &str) -> Result<NonEmptyText, WebhookRecoveryError> {
    NonEmptyText::parse(value).map_err(|_| WebhookRecoveryError::InvalidConfig {
        field: "retry_reason",
        reason: "retry reason failed text validation",
    })
}
