use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{SafeErrorClass, Timestamp, ValidationError, add_duration, profile::identifier};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitStatus {
    #[default]
    Closed,
    Open,
    HalfOpen,
}

impl CircuitStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

impl fmt::Display for CircuitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderCircuit {
    pub status: CircuitStatus,
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_class: Option<SafeErrorClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_started_at: Option<Timestamp>,
}

impl ProviderCircuit {
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        matches!(
            self,
            Self {
                status: CircuitStatus::Closed,
                consecutive_failures: 0,
                last_failure_at: None,
                last_failure_class: None,
                opened_at: None,
                cooldown_until: None,
                probe_work_id: None,
                probe_started_at: None,
            }
        )
    }

    #[must_use]
    pub fn is_in_cooldown(&self, now: &Timestamp) -> bool {
        self.status == CircuitStatus::Open
            && self
                .cooldown_until
                .as_ref()
                .is_some_and(|until| now < until)
    }

    #[must_use]
    pub fn is_probe_ready(&self, now: &Timestamp) -> bool {
        self.status == CircuitStatus::Open
            && self
                .cooldown_until
                .as_ref()
                .is_some_and(|until| now >= until)
    }

    /// Records a qualifying provider infrastructure failure, tripping or reopening the circuit
    /// according to the pool's configured threshold and cooldown.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `threshold == 0`, `cooldown_secs == 0`, or timestamp
    /// arithmetic overflows.
    pub fn record_infrastructure_failure(
        &mut self,
        now: &Timestamp,
        error_class: SafeErrorClass,
        threshold: u32,
        cooldown_secs: u64,
    ) -> Result<(), ValidationError> {
        if threshold == 0 || cooldown_secs == 0 {
            return Err(ValidationError::InvalidCombination {
                reason: "provider circuit threshold and cooldown_secs must be positive",
            });
        }
        self.last_failure_at = Some(now.clone());
        self.last_failure_class = Some(error_class);
        match self.status {
            CircuitStatus::Closed | CircuitStatus::HalfOpen => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.status == CircuitStatus::HalfOpen || self.consecutive_failures >= threshold
                {
                    self.open(now, cooldown_secs)?;
                }
            }
            CircuitStatus::Open => {}
        }
        Ok(())
    }

    /// Transitions an open circuit whose cooldown has elapsed into `half_open` for a single probe.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the circuit is not ready for a probe or `work_id` is blank.
    pub fn begin_probe(&mut self, work_id: String, now: &Timestamp) -> Result<(), ValidationError> {
        if work_id.trim().is_empty() {
            return Err(ValidationError::InvalidField {
                field: "probe_work_id",
                reason: "must not be empty",
            });
        }
        if !self.is_probe_ready(now) {
            return Err(ValidationError::InvalidCombination {
                reason: "provider circuit is not ready for a recovery probe",
            });
        }
        self.status = CircuitStatus::HalfOpen;
        self.probe_work_id = Some(work_id);
        self.probe_started_at = Some(now.clone());
        Ok(())
    }

    /// Reopens a `half_open` circuit whose probe vanished without completing.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the circuit is not `half_open`, `cooldown_secs == 0`,
    /// or timestamp arithmetic overflows.
    pub fn reopen_after_lost_probe(
        &mut self,
        now: &Timestamp,
        cooldown_secs: u64,
    ) -> Result<(), ValidationError> {
        if self.status != CircuitStatus::HalfOpen || cooldown_secs == 0 {
            return Err(ValidationError::InvalidCombination {
                reason: "only an active half-open probe can reopen after disappearing",
            });
        }
        self.open(now, cooldown_secs)
    }

    /// Marks the provider pool healthy after a clean completion, closing a `half_open` probe
    /// or resetting consecutive failures in `closed`.
    pub fn record_success(&mut self) {
        self.status = CircuitStatus::Closed;
        self.consecutive_failures = 0;
        self.last_failure_at = None;
        self.last_failure_class = None;
        self.opened_at = None;
        self.cooldown_until = None;
        self.probe_work_id = None;
        self.probe_started_at = None;
    }

    fn open(&mut self, now: &Timestamp, cooldown_secs: u64) -> Result<(), ValidationError> {
        let until = add_duration(now, Duration::from_secs(cooldown_secs))?;
        self.status = CircuitStatus::Open;
        self.opened_at = Some(now.clone());
        self.cooldown_until = Some(until);
        self.probe_work_id = None;
        self.probe_started_at = None;
        Ok(())
    }

    /// Validates persisted circuit invariants against the machine state's timestamp.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the pool name or persisted circuit fields are inconsistent.
    pub fn validate(&self, pool: &str, updated_at: &Timestamp) -> Result<(), ValidationError> {
        if !identifier(pool) {
            return Err(ValidationError::InvalidField {
                field: "provider_pool",
                reason: "invalid provider pool identifier",
            });
        }
        let has_future_timestamp = [
            &self.last_failure_at,
            &self.opened_at,
            &self.probe_started_at,
        ]
        .into_iter()
        .flatten()
        .any(|timestamp| timestamp > updated_at);
        if has_future_timestamp {
            return Err(ValidationError::InvalidCombination {
                reason: "provider circuit timestamp cannot exceed machine state updated_at",
            });
        }
        match self.status {
            CircuitStatus::Closed => {
                if !matches!(
                    (
                        &self.opened_at,
                        &self.cooldown_until,
                        &self.probe_work_id,
                        &self.probe_started_at
                    ),
                    (None, None, None, None)
                ) {
                    return Err(ValidationError::InvalidCombination {
                        reason: "closed provider circuit cannot carry open or probe metadata",
                    });
                }
            }
            CircuitStatus::Open => {
                let (Some(opened), Some(until)) = (&self.opened_at, &self.cooldown_until) else {
                    return Err(ValidationError::InvalidCombination {
                        reason: "open provider circuit requires opened_at and cooldown_until",
                    });
                };
                if until < opened {
                    return Err(ValidationError::InvalidCombination {
                        reason: "provider circuit cooldown_until cannot precede opened_at",
                    });
                }
                if !matches!((&self.probe_work_id, &self.probe_started_at), (None, None)) {
                    return Err(ValidationError::InvalidCombination {
                        reason: "open provider circuit cannot carry active probe metadata",
                    });
                }
            }
            CircuitStatus::HalfOpen => {
                if self
                    .probe_work_id
                    .as_ref()
                    .is_none_or(|work| work.trim().is_empty())
                    || self.probe_started_at.is_none()
                {
                    return Err(ValidationError::InvalidCombination {
                        reason: "half_open provider circuit requires probe_work_id and probe_started_at",
                    });
                }
            }
        }
        Ok(())
    }
}
