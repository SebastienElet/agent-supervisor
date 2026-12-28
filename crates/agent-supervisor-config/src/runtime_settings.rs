use std::{num::NonZeroU32, time::Duration};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::{
    claims::{ClaimError, add_duration},
    store::{DecisionRecord, DecisionStatus},
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SENT_ACK_TIMEOUT_SECS: u64 = 1800;
pub const DEFAULT_MAX_DELIVERY_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionRetryPolicy {
    pub ack_timeout_secs: NonZeroU32,
    pub max_attempts: NonZeroU32,
}

impl Default for DecisionRetryPolicy {
    fn default() -> Self {
        Self {
            ack_timeout_secs: NonZeroU32::new(
                u32::try_from(DEFAULT_SENT_ACK_TIMEOUT_SECS).unwrap_or(u32::MAX),
            )
            .unwrap_or(NonZeroU32::MIN),
            max_attempts: NonZeroU32::new(DEFAULT_MAX_DELIVERY_ATTEMPTS).unwrap_or(NonZeroU32::MIN),
        }
    }
}

impl DecisionRetryPolicy {
    #[must_use]
    pub fn exhausted(self, decision: &DecisionRecord) -> bool {
        decision
            .transitions()
            .iter()
            .filter(|transition| transition.to() == DecisionStatus::Sent)
            .count()
            >= usize::try_from(self.max_attempts.get()).unwrap_or(usize::MAX)
    }

    /// Returns the next acknowledgement deadline, or no deadline once retries are exhausted.
    ///
    /// # Errors
    /// Returns an error if the timestamp cannot represent the configured deadline.
    pub fn retry_at(self, decision: &DecisionRecord) -> Result<Option<Timestamp>, ClaimError> {
        if self.exhausted(decision) || decision.status() != DecisionStatus::Sent {
            return Ok(None);
        }
        let sent_at = decision
            .transitions()
            .iter()
            .rev()
            .find(|transition| transition.to() == DecisionStatus::Sent)
            .map_or_else(|| decision.updated_at(), |transition| transition.at());
        Ok(Some(add_duration(
            sent_at,
            Duration::from_secs(u64::from(self.ack_timeout_secs.get())),
        )?))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeOverlapConfig;

impl<'de> Deserialize<'de> for WorktreeOverlapConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let _ = serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}
