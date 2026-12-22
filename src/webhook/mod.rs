mod config;
mod error;
mod payload;
mod recovery;
mod retry;
pub use retry::{DEFAULT_MAX_DELIVERY_ATTEMPTS, DecisionRetryPolicy};
mod sign;
mod transport;

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome},
    store::RunMode,
};

pub use config::{
    DEFAULT_WEBHOOK_TIMEOUT, DEFAULT_WEBHOOK_TIMEOUT_SECS, WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV,
    WebhookConfig, WebhookSecret, WebhookUrl,
};
pub use error::WebhookError;
pub use payload::{WEBHOOK_SCHEMA_VERSION, WebhookDecisionMeta, WebhookPayload};
pub use recovery::{
    DEFAULT_SENT_ACK_TIMEOUT, DEFAULT_SENT_ACK_TIMEOUT_SECS, SentReconcileSummary,
    reconcile_decisions, reconcile_unacknowledged_sent,
};
pub use sign::{
    HEADER_SIGNATURE, SIGNATURE_PREFIX, derive_delivery_id, hmac_sha256, sign_payload,
    verify_signature,
};
pub use transport::{
    CurlWebhookTransport, WebhookHttpResponse, WebhookRequest, WebhookTransport,
    parse_http_status_code,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookDelivery {
    pub status_code: u16,
    pub delivery_id: String,
}

#[derive(Debug, Clone)]
pub struct WebhookWakeupDispatcher<T: WebhookTransport> {
    config: WebhookConfig,
    transport: T,
}

impl<T: WebhookTransport> WebhookWakeupDispatcher<T> {
    #[must_use]
    pub const fn new(config: WebhookConfig, transport: T) -> Self {
        Self { config, transport }
    }

    #[must_use]
    pub const fn config(&self) -> &WebhookConfig {
        &self.config
    }

    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Builds, authenticates, and sends a minimal metadata-only webhook POST for `batch`.
    ///
    /// Returns `Ok` only when the remote endpoint responds with an HTTP `2xx` status code.
    ///
    /// # Errors
    /// Returns [`WebhookError`] on payload validation, serialization, transport, timeout, or
    /// non-2xx HTTP responses, with secrets and URL query parameters redacted from diagnostics.
    pub fn send_batch(&self, batch: &WakeupBatch) -> Result<WebhookDelivery, WebhookError> {
        let payload = WebhookPayload::from_batch(batch)?;
        let body = payload.to_json_bytes()?;
        let request = WebhookRequest {
            url: self.config.url().clone(),
            secret: self.config.secret().clone(),
            body,
        };

        let response = self
            .transport
            .send(&request)
            .map_err(|err| self.redact_error(err))?;
        if !response.is_accepted() {
            return Err(WebhookError::HttpStatus {
                status_code: response.status_code,
            });
        }

        Ok(WebhookDelivery {
            status_code: response.status_code,
            delivery_id: payload.delivery_id,
        })
    }

    fn redact_error(&self, err: WebhookError) -> WebhookError {
        match err {
            WebhookError::Transport { exit_code, detail } => WebhookError::Transport {
                exit_code,
                detail: self.config.redact_diagnostic(&detail),
            },
            WebhookError::SpawnFailed { message } => WebhookError::SpawnFailed {
                message: self.config.redact_diagnostic(&message),
            },
            WebhookError::Serialization { message } => WebhookError::Serialization {
                message: self.config.redact_diagnostic(&message),
            },
            WebhookError::MissingUrl
            | WebhookError::MissingSecret
            | WebhookError::InvalidConfig { .. }
            | WebhookError::InvalidUrl { .. }
            | WebhookError::Io { .. }
            | WebhookError::Timeout { .. }
            | WebhookError::MalformedHttpResponse { .. }
            | WebhookError::HttpStatus { .. }
            | WebhookError::ClockRegression { .. }
            | WebhookError::Store(_)
            | WebhookError::Claim(_) => err,
        }
    }
}

impl WebhookWakeupDispatcher<CurlWebhookTransport> {
    /// Constructs an authenticated webhook dispatcher backed by [`CurlWebhookTransport`].
    ///
    /// # Errors
    /// Returns [`WebhookError`] if the configured timeout is invalid.
    pub fn with_curl(config: WebhookConfig) -> Result<Self, WebhookError> {
        let transport = CurlWebhookTransport::new(config.timeout())?;
        Ok(Self::new(config, transport))
    }

    /// Constructs an authenticated webhook dispatcher from process environment variables.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if required environment variables are missing or invalid.
    pub fn from_env() -> Result<Self, WebhookError> {
        Self::with_curl(WebhookConfig::from_env()?)
    }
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
                        message: self.config.redact_diagnostic(&err.to_string()),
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
