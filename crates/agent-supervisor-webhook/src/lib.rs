mod config;
mod error;
mod payload;
mod sign;
mod transport;

use agent_supervisor_store::store::DecisionId;
use serde::{Deserialize, Serialize};

pub use config::{
    DEFAULT_WEBHOOK_TIMEOUT, DEFAULT_WEBHOOK_TIMEOUT_SECS, WEBHOOK_SECRET_ENV, WEBHOOK_URL_ENV,
    WebhookConfig, WebhookSecret, WebhookUrl, sanitize_diagnostic,
};
pub use error::WebhookError;
pub use payload::{
    WEBHOOK_SCHEMA_VERSION, WebhookBatch, WebhookBatchInput, WebhookDecisionMeta, WebhookPayload,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub status_code: u16,
    pub delivery_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<DecisionId>,
}

impl WebhookDelivery {
    #[must_use]
    pub fn with_route(
        mut self,
        context: impl Into<String>,
        destination: impl Into<String>,
    ) -> Self {
        self.context = Some(context.into());
        self.destination = Some(destination.into());
        self
    }

    #[must_use]
    pub fn destination_label(&self) -> &str {
        self.destination
            .as_deref()
            .unwrap_or("default (AGENT_SUPERVISOR_WEBHOOK_URL)")
    }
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
    pub fn send_batch<B: WebhookBatch + ?Sized>(
        &self,
        batch: &B,
    ) -> Result<WebhookDelivery, WebhookError> {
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
            destination: None,
            context: None,
            status_code: response.status_code,
            delivery_id: payload.delivery_id,
            decisions: payload.decisions.into_iter().map(|meta| meta.id).collect(),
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
            | WebhookError::MissingDestinationEnv { .. }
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
