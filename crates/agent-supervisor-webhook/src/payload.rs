use std::num::NonZeroU64;

use agent_supervisor_domain::{Agent, Timestamp};
use serde::{Deserialize, Serialize};

use super::{WebhookError, sign::derive_delivery_id};

pub const WEBHOOK_SCHEMA_VERSION: u32 = 1;

pub trait WebhookBatch {
    fn evaluated_at(&self) -> &Timestamp;
    fn recommended_agent(&self) -> Agent;

    /// Returns minimal decision metadata entries for this batch.
    ///
    /// # Errors
    /// Returns [`WebhookError`] if decision metadata cannot be constructed.
    fn decision_metadata(&self) -> Result<Vec<WebhookDecisionMeta>, WebhookError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookBatchInput<'a> {
    pub evaluated_at: &'a Timestamp,
    pub recommended_agent: Agent,
    pub decisions: &'a [WebhookDecisionMeta],
}

impl WebhookBatch for WebhookBatchInput<'_> {
    fn evaluated_at(&self) -> &Timestamp {
        self.evaluated_at
    }

    fn recommended_agent(&self) -> Agent {
        self.recommended_agent
    }

    fn decision_metadata(&self) -> Result<Vec<WebhookDecisionMeta>, WebhookError> {
        Ok(self.decisions.to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookDecisionMeta {
    pub id: String,
    pub kind: String,
    pub created_at: Timestamp,
    pub event_count: usize,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_claim_number: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
}

impl WebhookDecisionMeta {
    fn validate(&self) -> Result<(), WebhookError> {
        if self.id.is_empty() || self.id.trim() != self.id || self.id.chars().any(char::is_control)
        {
            return Err(WebhookError::InvalidConfig {
                field: "decision.id",
                reason: "decision id must be non-empty without surrounding whitespace or control characters",
            });
        }
        if self.kind.is_empty()
            || self.kind.trim() != self.kind
            || self.kind.chars().any(char::is_control)
        {
            return Err(WebhookError::InvalidConfig {
                field: "decision.kind",
                reason: "decision kind must be non-empty without surrounding whitespace or control characters",
            });
        }
        if self.attempt == 0 {
            return Err(WebhookError::InvalidConfig {
                field: "attempt",
                reason: "delivery attempt must be >= 1",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookPayload {
    pub schema_version: u32,
    pub delivery_id: String,
    pub evaluated_at: Timestamp,
    pub recommended_agent: Agent,
    pub decision_count: usize,
    pub decisions: Vec<WebhookDecisionMeta>,
}

impl WebhookPayload {
    /// Builds a minimal metadata-only webhook payload from any [`WebhookBatch`].
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if the batch has no decisions or invalid metadata.
    pub fn from_batch<B: WebhookBatch + ?Sized>(batch: &B) -> Result<Self, WebhookError> {
        Self::from_decisions(
            batch.evaluated_at(),
            batch.recommended_agent(),
            batch.decision_metadata()?,
        )
    }

    /// Builds a minimal metadata-only webhook payload from decision metadata entries.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if `decisions` is empty or any entry is invalid.
    pub fn from_decisions(
        evaluated_at: &Timestamp,
        recommended_agent: Agent,
        mut decisions: Vec<WebhookDecisionMeta>,
    ) -> Result<Self, WebhookError> {
        if decisions.is_empty() {
            return Err(WebhookError::InvalidConfig {
                field: "decisions",
                reason: "webhook batch must contain at least one decision",
            });
        }

        for meta in &decisions {
            meta.validate()?;
        }
        decisions.sort_by(|left, right| {
            (left.kind != "review_requested", &left.id)
                .cmp(&(right.kind != "review_requested", &right.id))
        });

        let id_refs: Vec<&str> = decisions.iter().map(|d| d.id.as_str()).collect();
        let delivery_id = derive_delivery_id(evaluated_at, &id_refs);

        Ok(Self {
            schema_version: WEBHOOK_SCHEMA_VERSION,
            delivery_id,
            evaluated_at: evaluated_at.clone(),
            recommended_agent,
            decision_count: decisions.len(),
            decisions,
        })
    }

    /// Serializes the payload to compact JSON bytes.
    ///
    /// # Errors
    /// Returns [`WebhookError::Serialization`] if JSON encoding fails.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, WebhookError> {
        serde_json::to_vec(self).map_err(|err| WebhookError::Serialization {
            message: err.to_string(),
        })
    }
}
