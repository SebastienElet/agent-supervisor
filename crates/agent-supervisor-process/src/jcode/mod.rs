mod adapter;
mod claude;
mod resource;

use std::{path::PathBuf, time::Duration};

use agent_supervisor_domain::ReportedTokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::command::ProcessError;

pub use adapter::{run_jcode, verify_jcode_version};
pub use claude::run_claude_code;
pub use resource::{
    MeasuredCommandOutput, build_isolated_command, is_forbidden_env_var, run_measured_command,
};

pub const PINNED_JCODE_VERSION: &str = "1.11.7";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentHarness {
    ClaudeCode,
    Jcode,
}

impl ExperimentHarness {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Jcode => "jcode",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterStatus {
    Completed,
    Failed,
    CancelledTimeout,
    RefusedProviderDrift,
    RefusedVersionMismatch,
    RefusedUnsafePolicy,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResourceUsage {
    pub elapsed_ms: u64,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rss_kib: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionVerification {
    pub pinned: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
    pub matched: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCorrelation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub resumed: bool,
    pub correlated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterSafetyChecks {
    pub provider_verified: bool,
    pub approval_bypass_detected: bool,
    pub telemetry_disabled: bool,
}

#[derive(Debug, Clone)]
pub struct AdapterRequest {
    pub binary: PathBuf,
    pub worktree: PathBuf,
    pub isolated_home: PathBuf,
    pub provider: String,
    pub model: String,
    pub prompt: String,
    pub max_budget_usd: Option<String>,
    pub resume_session_id: Option<String>,
    pub settings_path: Option<PathBuf>,
    pub allowed_env_vars: Vec<String>,
    pub timeout: Duration,
    pub pinned_jcode_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRunResult {
    pub harness: ExperimentHarness,
    pub status: AdapterStatus,
    pub exit_code: Option<i32>,
    pub session: SessionCorrelation,
    pub requested_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_provider: Option<String>,
    pub requested_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_model: Option<String>,
    pub safety: AdapterSafetyChecks,
    pub interventions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<ReportedTokenUsage>,
    pub resource_usage: ResourceUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

impl AdapterRunResult {
    pub(super) fn refused(
        harness: ExperimentHarness,
        request: &AdapterRequest,
        status: AdapterStatus,
        diagnostic: String,
    ) -> Self {
        Self {
            harness,
            status,
            exit_code: None,
            session: SessionCorrelation {
                session_id: None,
                resumed: request.resume_session_id.is_some(),
                correlated: false,
            },
            requested_provider: request.provider.clone(),
            observed_provider: None,
            requested_model: request.model.clone(),
            observed_model: None,
            safety: AdapterSafetyChecks {
                provider_verified: false,
                approval_bypass_detected: false,
                telemetry_disabled: true,
            },
            interventions: 0,
            token_usage: None,
            resource_usage: ResourceUsage::default(),
            diagnostic: Some(diagnostic),
        }
    }
}

pub(super) fn validate_request(request: &AdapterRequest) -> Result<(), String> {
    if request.provider.trim().is_empty()
        || request.provider.eq_ignore_ascii_case("auto")
        || request.provider.starts_with('-')
        || !request
            .provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return Err(
            "provider must be an explicit non-auto ASCII identifier to prevent silent switching"
                .to_owned(),
        );
    }
    if request.model.trim().is_empty()
        || request.model.starts_with('-')
        || !request
            .model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte))
    {
        return Err("model must be an explicit valid identifier".to_owned());
    }
    if request.prompt.trim().is_empty() {
        return Err("prompt must not be empty".to_owned());
    }
    if request.timeout.is_zero() {
        return Err("timeout must be positive".to_owned());
    }
    if let Some(budget) = &request.max_budget_usd {
        let parsed = budget
            .parse::<f64>()
            .map_err(|_| "max_budget_usd must be a positive decimal number".to_owned())?;
        if !parsed.is_finite() || parsed <= 0.0 || budget.starts_with('-') {
            return Err("max_budget_usd must be a positive decimal number".to_owned());
        }
    }
    if let Some(session_id) = &request.resume_session_id
        && (session_id.trim().is_empty()
            || session_id.starts_with('-')
            || session_id.chars().any(char::is_control))
    {
        return Err("resume_session_id must be a safe non-empty identifier".to_owned());
    }
    Ok(())
}

pub(super) fn parse_last_json_object(stdout: &str) -> Option<Map<String, Value>> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(stdout.trim()) {
        return Some(map);
    }
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            return Some(map);
        }
    }
    None
}

pub(super) fn extract_token_usage(obj: &Map<String, Value>) -> Option<ReportedTokenUsage> {
    let usage = obj
        .get("token_usage")
        .or_else(|| obj.get("run_usage"))
        .or_else(|| obj.get("usage"))
        .and_then(Value::as_object)?;
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64)?;
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64)?;
    let cache_read_tokens = usage
        .get("cache_read_tokens")
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(Value::as_u64);
    let cache_write_tokens = usage
        .get("cache_write_tokens")
        .or_else(|| usage.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64);
    let total_tokens = usage.get("total_tokens").and_then(Value::as_u64);
    let candidate = ReportedTokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens,
    };
    candidate.validate().ok().map(|()| candidate)
}

pub(super) fn map_process_error(
    harness: ExperimentHarness,
    request: &AdapterRequest,
    err: &ProcessError,
    telemetry_disabled: bool,
) -> AdapterRunResult {
    let status = match err {
        ProcessError::TimedOut { .. } => AdapterStatus::CancelledTimeout,
        ProcessError::SpawnFailed(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            AdapterStatus::Unavailable
        }
        ProcessError::SpawnFailed(_)
        | ProcessError::OutputTooLarge { .. }
        | ProcessError::StdinWrite(_)
        | ProcessError::Io(_) => AdapterStatus::Failed,
    };
    let elapsed_ms = match err {
        ProcessError::TimedOut { timeout } => {
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
        }
        ProcessError::SpawnFailed(_)
        | ProcessError::OutputTooLarge { .. }
        | ProcessError::StdinWrite(_)
        | ProcessError::Io(_) => 0,
    };
    AdapterRunResult {
        harness,
        status,
        exit_code: None,
        session: SessionCorrelation {
            session_id: None,
            resumed: request.resume_session_id.is_some(),
            correlated: false,
        },
        requested_provider: request.provider.clone(),
        observed_provider: None,
        requested_model: request.model.clone(),
        observed_model: None,
        safety: AdapterSafetyChecks {
            provider_verified: false,
            approval_bypass_detected: false,
            telemetry_disabled,
        },
        interventions: 0,
        token_usage: None,
        resource_usage: ResourceUsage {
            elapsed_ms,
            stdout_bytes: 0,
            stderr_bytes: 0,
            peak_rss_kib: None,
        },
        diagnostic: Some(err.to_string()),
    }
}
