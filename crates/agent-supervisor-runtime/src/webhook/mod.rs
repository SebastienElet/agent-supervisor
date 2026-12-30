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
    DEFAULT_SENT_ACK_TIMEOUT, SentReconcileSummary, WebhookRecoveryError, reconcile_decisions,
    reconcile_unacknowledged_sent,
};
pub use retry::{DEFAULT_MAX_DELIVERY_ATTEMPTS, DecisionRetryPolicy};
pub use routing::{RoutedWebhookDispatcher, WebhookRouteTarget, WebhookRoutingConfig};

use crate::run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome};

/// Projects a decision into outbound metadata with redacted context for blocked-agent questions.
///
/// # Errors
/// Returns [`WebhookError::InvalidConfig`] if the delivery attempt counter overflows `u64`.
pub(crate) fn decision_metadata(
    decision: &DecisionRecord,
) -> Result<WebhookDecisionMeta, WebhookError> {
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

    let context = decision.human_context().filter(|_| {
        matches!(
            decision.kind().as_str(),
            "agent_question" | "declared_blocked"
        )
    });
    let question = context
        .and_then(|context| context.question.as_ref())
        .map(|question| crate::run::redact_question(question.as_str()));
    Ok(WebhookDecisionMeta {
        id: decision.id().to_string(),
        kind: decision.kind().to_string(),
        created_at: decision.created_at().clone(),
        event_count: decision.event_ids().len(),
        attempt,
        last_claim_number: decision.last_claim_number(),
        work_id: context.map(|context| context.work_id.to_string()),
        question,
    })
}

fn send_supervisor_failure<T: WebhookTransport>(
    dispatcher: &WebhookWakeupDispatcher<T>,
    now: &agent_supervisor_domain::Timestamp,
) -> Result<WebhookDelivery, RunError> {
    let decisions = [WebhookDecisionMeta {
        id: format!("supervisor-pass-failure-{now}"),
        kind: "supervisor_pass_failure".to_owned(),
        created_at: now.clone(),
        event_count: 0,
        attempt: 1,
        last_claim_number: None,
        work_id: None,
        question: None,
    }];
    dispatcher
        .send_batch(&agent_supervisor_webhook::WebhookBatchInput {
            evaluated_at: now,
            recommended_agent: agent_supervisor_domain::Agent::None,
            decisions: &decisions,
        })
        .map_err(|error| RunError::WakeupDispatch {
            message: dispatcher.config().redact_diagnostic(&error.to_string()),
        })
}

fn send_self_update_failure<T: WebhookTransport>(
    dispatcher: &WebhookWakeupDispatcher<T>,
    now: &agent_supervisor_domain::Timestamp,
    report: &crate::self_update::SelfUpdateReport,
) -> Result<WebhookDelivery, RunError> {
    let reason = report.reason.as_deref().unwrap_or("failed");
    let summary = dispatcher
        .config()
        .redact_diagnostic(&crate::inspection::self_update_summary(report));
    let decisions = [WebhookDecisionMeta {
        id: format!("self-update-{reason}-{now}"),
        kind: "self_update_failure".to_owned(),
        created_at: now.clone(),
        event_count: 0,
        attempt: 1,
        last_claim_number: None,
        work_id: None,
        question: Some(summary),
    }];
    dispatcher
        .send_batch(&agent_supervisor_webhook::WebhookBatchInput {
            evaluated_at: now,
            recommended_agent: agent_supervisor_domain::Agent::None,
            decisions: &decisions,
        })
        .map_err(|error| RunError::WakeupDispatch {
            message: dispatcher.config().redact_diagnostic(&error.to_string()),
        })
}

impl<T: WebhookTransport> WakeupDispatcher for WebhookWakeupDispatcher<T> {
    fn accepts_planned_dispatch(&self) -> bool {
        false
    }

    fn dispatch_supervisor_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        send_supervisor_failure(self, now).map(Some)
    }

    fn dispatch_self_update_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
        report: &crate::self_update::SelfUpdateReport,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        send_self_update_failure(self, now, report).map(Some)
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
        Self::from_optional_config(WebhookConfig::optional_from_env()?, timeout)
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
        Self::from_optional_config(WebhookConfig::optional_from_env_with(lookup)?, timeout)
    }

    fn from_optional_config(
        config: Option<WebhookConfig>,
        timeout: Duration,
    ) -> Result<Self, WebhookError> {
        match config {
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
    fn accepts_planned_dispatch(&self) -> bool {
        false
    }

    fn dispatch_supervisor_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        match self {
            Self::Disabled => Ok(None),
            Self::Configured(dispatcher) => dispatcher.dispatch_supervisor_failure(now),
        }
    }

    fn dispatch_self_update_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
        report: &crate::self_update::SelfUpdateReport,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        match self {
            Self::Disabled => Ok(None),
            Self::Configured(dispatcher) => dispatcher.dispatch_self_update_failure(now, report),
        }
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
