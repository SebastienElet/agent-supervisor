mod circuit;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::profile::identifier;

pub use circuit::{CircuitStatus, ProviderCircuit};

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

#[must_use]
pub fn is_measured_provider_pool(pool: &str) -> bool {
    MEASURED_PROVIDER_POOLS.contains(&pool)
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
