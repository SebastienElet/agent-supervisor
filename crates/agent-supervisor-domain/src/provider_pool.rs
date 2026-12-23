use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    SafeErrorClass, SessionEventKind, Timestamp, ValidationError, add_duration, profile::identifier,
};

pub const MAX_COOLDOWN_SECS: u64 = 7 * 24 * 60 * 60;
pub const MEASURED_PROVIDER_POOLS: [&str; 3] = ["codex", "antigravity", "cursor"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderPoolQuota {
    #[default]
    Measured,
    None,
}

impl ProviderPoolQuota {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::None => "none",
        }
    }

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde skip_serializing_if requires &T"
    )]
    const fn is_default(&self) -> bool {
        matches!(self, Self::Measured)
    }
}

impl fmt::Display for ProviderPoolQuota {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderPoolPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_agents: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "ProviderPoolQuota::is_default")]
    pub quota: ProviderPoolQuota,
}

impl ProviderPoolPolicy {
    #[must_use]
    pub const fn circuit_config(&self) -> Option<(u32, u64)> {
        match (self.failure_threshold, self.cooldown_secs) {
            (Some(threshold), Some(cooldown_secs)) if threshold > 0 && cooldown_secs > 0 => {
                Some((threshold, cooldown_secs))
            }
            _ => None,
        }
    }

    #[must_use]
    pub const fn requires_measured_quota(&self) -> bool {
        matches!(self.quota, ProviderPoolQuota::Measured)
    }
}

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
        matches!(self.status, CircuitStatus::Closed)
            && self.consecutive_failures == 0
            && self.last_failure_at.is_none()
            && self.last_failure_class.is_none()
            && self.opened_at.is_none()
            && self.cooldown_until.is_none()
            && self.probe_work_id.is_none()
            && self.probe_started_at.is_none()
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
            CircuitStatus::Closed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= threshold {
                    self.open(now, cooldown_secs)?;
                }
            }
            CircuitStatus::HalfOpen => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.open(now, cooldown_secs)?;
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
        for timestamp in [
            &self.last_failure_at,
            &self.opened_at,
            &self.probe_started_at,
        ]
        .into_iter()
        .flatten()
        {
            if timestamp > updated_at {
                return Err(ValidationError::InvalidCombination {
                    reason: "provider circuit timestamp cannot exceed machine state updated_at",
                });
            }
        }
        match self.status {
            CircuitStatus::Closed => {
                if self.opened_at.is_some()
                    || self.cooldown_until.is_some()
                    || self.probe_work_id.is_some()
                    || self.probe_started_at.is_some()
                {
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
                if self.probe_work_id.is_some() || self.probe_started_at.is_some() {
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

#[must_use]
pub fn is_measured_provider_pool(pool: &str) -> bool {
    MEASURED_PROVIDER_POOLS.contains(&pool)
}

#[must_use]
pub const fn is_provider_infrastructure_failure(
    kind: SessionEventKind,
    error_class: SafeErrorClass,
) -> bool {
    matches!(
        (kind, error_class),
        (
            SessionEventKind::ApiError,
            SafeErrorClass::ProviderOutage | SafeErrorClass::NetworkError | SafeErrorClass::Timeout
        )
    )
}

/// Validates a provider pool policy definition.
///
/// # Errors
/// Returns a diagnostic describing any invalid pool identifier, non-positive cap or circuit
/// parameter, partial circuit configuration, or disallowed quota bypass on a measured pool.
pub fn validate_pool_policy(
    name: &str,
    policy: &ProviderPoolPolicy,
    max_active_agents: Option<usize>,
) -> Result<(), String> {
    if !identifier(name) {
        return Err(format!("provider_pool {name:?}: invalid pool identity"));
    }
    if let Some(active_agents) = policy.active_agents {
        if active_agents == 0 {
            return Err(format!(
                "provider_pool {name:?}: active_agents must be positive"
            ));
        }
        if max_active_agents.is_some_and(|hard| active_agents > hard) {
            return Err(format!(
                "provider_pool {name:?}: active_agents ({active_agents}) cannot exceed global hard cap"
            ));
        }
    }
    match (policy.failure_threshold, policy.cooldown_secs) {
        (None, None) => {}
        (Some(threshold), Some(cooldown_secs)) => {
            if threshold == 0 {
                return Err(format!(
                    "provider_pool {name:?}: failure_threshold must be positive"
                ));
            }
            if cooldown_secs == 0 || cooldown_secs > MAX_COOLDOWN_SECS {
                return Err(format!(
                    "provider_pool {name:?}: cooldown_secs must be between 1 and {MAX_COOLDOWN_SECS}"
                ));
            }
        }
        _ => {
            return Err(format!(
                "provider_pool {name:?}: failure_threshold and cooldown_secs must be configured together"
            ));
        }
    }
    if policy.quota == ProviderPoolQuota::None && is_measured_provider_pool(name) {
        return Err(format!(
            "provider_pool {name:?}: measured provider pools cannot disable quota guards"
        ));
    }
    Ok(())
}
