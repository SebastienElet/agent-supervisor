use std::num::NonZeroU64;

use agent_supervisor_domain::{Agent, Timestamp};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus};
use serde::{Deserialize, Serialize};

use super::{WebhookError, sign::derive_delivery_id};

pub const WEBHOOK_SCHEMA_VERSION: u32 = 1;

pub trait WebhookBatch {
    fn evaluated_at(&self) -> &Timestamp;
    fn recommended_agent(&self) -> Agent;
    fn decisions(&self) -> &[DecisionRecord];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookBatchInput<'a> {
    pub evaluated_at: &'a Timestamp,
    pub recommended_agent: Agent,
    pub decisions: &'a [DecisionRecord],
}

impl WebhookBatch for WebhookBatchInput<'_> {
    fn evaluated_at(&self) -> &Timestamp {
        self.evaluated_at
    }

    fn recommended_agent(&self) -> Agent {
        self.recommended_agent
    }

    fn decisions(&self) -> &[DecisionRecord] {
        self.decisions
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookDecisionMeta {
    pub id: DecisionId,
    pub kind: DecisionKind,
    pub created_at: Timestamp,
    pub event_count: usize,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_claim_number: Option<NonZeroU64>,
}

impl WebhookDecisionMeta {
    /// Extracts minimal metadata from a [`DecisionRecord`], excluding summaries, raw event IDs,
    /// repository slugs, titles, code, and external identifiers.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if the delivery attempt counter overflows `u64`.
    pub fn from_record(decision: &DecisionRecord) -> Result<Self, WebhookError> {
        let prior_sends = decision
            .transitions()
            .iter()
            .filter(|transition| transition.to() == DecisionStatus::Sent)
            .count();
        let prior_sends_u64 =
            u64::try_from(prior_sends).map_err(|_| WebhookError::InvalidConfig {
                field: "attempt",
                reason: "prior send count exceeds u64",
            })?;
        let attempt = prior_sends_u64
            .checked_add(1)
            .ok_or(WebhookError::InvalidConfig {
                field: "attempt",
                reason: "delivery attempt count overflow",
            })?;

        Ok(Self {
            id: decision.id().clone(),
            kind: decision.kind().clone(),
            created_at: decision.created_at().clone(),
            event_count: decision.event_ids().len(),
            attempt,
            last_claim_number: decision.last_claim_number(),
        })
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
    /// Returns [`WebhookError::InvalidConfig`] if `batch.decisions()` is empty or metadata
    /// projection overflows.
    pub fn from_batch<B: WebhookBatch + ?Sized>(batch: &B) -> Result<Self, WebhookError> {
        Self::from_decisions(
            batch.evaluated_at(),
            batch.recommended_agent(),
            batch.decisions(),
        )
    }

    /// Builds a minimal metadata-only webhook payload from decision records.
    ///
    /// # Errors
    /// Returns [`WebhookError::InvalidConfig`] if `decisions` is empty or metadata projection
    /// overflows.
    pub fn from_decisions(
        evaluated_at: &Timestamp,
        recommended_agent: Agent,
        records: &[DecisionRecord],
    ) -> Result<Self, WebhookError> {
        if records.is_empty() {
            return Err(WebhookError::InvalidConfig {
                field: "decisions",
                reason: "webhook batch must contain at least one decision",
            });
        }

        let mut decisions = Vec::with_capacity(records.len());
        for record in records {
            decisions.push(WebhookDecisionMeta::from_record(record)?);
        }
        decisions.sort_by(|left, right| left.id.cmp(&right.id));

        let id_refs: Vec<&DecisionId> = decisions.iter().map(|d| &d.id).collect();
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
