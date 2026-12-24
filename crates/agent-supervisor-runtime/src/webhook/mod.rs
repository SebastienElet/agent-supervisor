mod recovery;
mod resolve;
mod retry;
mod routing;

use std::time::Duration;

use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, RunMode};
use agent_supervisor_webhook::{
    CurlWebhookTransport, WebhookConfig, WebhookDecisionMeta, WebhookDelivery, WebhookError,
    WebhookTransport, WebhookWakeupDispatcher,
};
pub(crate) use recovery::is_direct_delivery;
pub use recovery::{
    DEFAULT_SENT_ACK_TIMEOUT, DEFAULT_SENT_ACK_TIMEOUT_SECS, SentReconcileSummary,
    WebhookRecoveryError, reconcile_decisions, reconcile_unacknowledged_sent,
};
pub use retry::{DEFAULT_MAX_DELIVERY_ATTEMPTS, DecisionRetryPolicy};
pub use routing::{RoutedWebhookDispatcher, WebhookRouteTarget, WebhookRoutingConfig};

use crate::run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome};

/// Projects a [`DecisionRecord`] into minimal metadata suitable for outbound webhooks, excluding
/// summaries, raw event IDs, repository slugs, titles, code, and external identifiers.
///
/// # Errors
/// Returns [`WebhookError::InvalidConfig`] if the delivery attempt counter overflows `u64`.
pub fn decision_metadata(decision: &DecisionRecord) -> Result<WebhookDecisionMeta, WebhookError> {
    let prior_sends = decision
        .transitions()
        .iter()
        .filter(|transition| transition.to() == DecisionStatus::Sent)
        .count();
    let prior_sends_u64 = u64::try_from(prior_sends).map_err(|_| WebhookError::InvalidConfig {
        field: "attempt",
        reason: "prior send count exceeds u64",
    })?;
    let attempt = prior_sends_u64
        .checked_add(1)
        .ok_or(WebhookError::InvalidConfig {
            field: "attempt",
            reason: "delivery attempt count overflow",
        })?;

    Ok(WebhookDecisionMeta {
        id: decision.id().to_string(),
        kind: decision.kind().to_string(),
        created_at: decision.created_at().clone(),
        event_count: decision.event_ids().len(),
        attempt,
        last_claim_number: decision.last_claim_number(),
    })
}

impl<T: WebhookTransport> WakeupDispatcher for WebhookWakeupDispatcher<T> {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.dispatch_with_receipt(batch)
            .map(|(outcome, _)| outcome)
    }

    fn dispatch_with_receipt(
        &self,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.send_batch(batch)
            .map(|receipt| (WakeupOutcome::Sent, Some(receipt)))
            .map_err(|err| {
                if let WebhookError::HttpStatus { status_code } = err {
                    RunError::WebhookRejected { status_code }
                } else {
                    RunError::WakeupDispatch {
                        message: self.config().redact_diagnostic(&err.to_string()),
                    }
                }
            })
    }
}

#[derive(Debug, Clone)]
pub enum EnvWebhookDispatcher {
    Disabled,
    Configured(WebhookWakeupDispatcher<CurlWebhookTransport>),
}

impl EnvWebhookDispatcher {
    /// Resolves the CLI wake-up dispatcher for `mode` from process environment variables.
    ///
    /// - In [`RunMode::DryRun`], always returns [`Self::Disabled`] without inspecting webhook
    ///   environment variables.
    /// - In [`RunMode::Live`], returns [`Self::Configured`] when both
    ///   `AGENT_SUPERVISOR_WEBHOOK_URL` and `AGENT_SUPERVISOR_WEBHOOK_SECRET` are valid,
    ///   [`Self::Disabled`] when neither is set, and fails closed if only one is set or invalid.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on partial or invalid webhook environment configuration.
    pub fn from_env_for_mode(mode: RunMode, timeout: Duration) -> Result<Self, WebhookError> {
        if mode == RunMode::DryRun {
            return Ok(Self::Disabled);
        }
        match WebhookConfig::optional_from_env()? {
            None => Ok(Self::Disabled),
            Some(config) => {
                let configured = config.with_timeout(timeout)?;
                Ok(Self::Configured(WebhookWakeupDispatcher::with_curl(
                    configured,
                )?))
            }
        }
    }

    /// Resolves the CLI wake-up dispatcher using an explicit environment reader.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on partial or invalid webhook environment configuration.
    pub fn from_env_for_mode_with<F>(
        mode: RunMode,
        timeout: Duration,
        lookup: F,
    ) -> Result<Self, WebhookError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        if mode == RunMode::DryRun {
            return Ok(Self::Disabled);
        }
        match WebhookConfig::optional_from_env_with(lookup)? {
            None => Ok(Self::Disabled),
            Some(config) => {
                let configured = config.with_timeout(timeout)?;
                Ok(Self::Configured(WebhookWakeupDispatcher::with_curl(
                    configured,
                )?))
            }
        }
    }

    #[must_use]
    pub const fn is_configured(&self) -> bool {
        matches!(self, Self::Configured(_))
    }
}

impl WakeupDispatcher for EnvWebhookDispatcher {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.dispatch_with_receipt(batch)
            .map(|(outcome, _)| outcome)
    }

    fn dispatch_with_receipt(
        &self,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        match self {
            Self::Disabled => Ok((WakeupOutcome::Skipped, None)),
            Self::Configured(dispatcher) => dispatcher.dispatch_with_receipt(batch),
        }
    }
}
