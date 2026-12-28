use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::ValidationError;

const MAX_SESSION_ID_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    /// Parses a bounded session identifier without path separators, whitespace or control chars.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the session identifier is empty, too long, or invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_SESSION_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "session",
                reason: "must be between 1 and 128 bytes",
            });
        }
        let Some(&first) = value.as_bytes().first() else {
            return Err(ValidationError::InvalidField {
                field: "session",
                reason: "must not be empty",
            });
        };
        if !first.is_ascii_alphanumeric() {
            return Err(ValidationError::InvalidField {
                field: "session",
                reason: "must start with an ASCII letter or digit",
            });
        }
        if value.contains("..") {
            return Err(ValidationError::InvalidField {
                field: "session",
                reason: "must not contain `..`",
            });
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
        {
            return Err(ValidationError::InvalidField {
                field: "session",
                reason: "may only contain ASCII letters, digits, `-`, `_`, `.`, and `:`",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<SessionId> for String {
    fn from(value: SessionId) -> Self {
        value.0
    }
}

impl FromStr for SessionId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SafeErrorClass {
    #[default]
    None,
    RateLimit,
    AuthenticationFailed,
    BillingError,
    ProviderOutage,
    InvalidRequest,
    ModelNotFound,
    ContextLimit,
    ToolExecutionFailed,
    PermissionDenied,
    Timeout,
    NetworkError,
    Unknown,
}

impl SafeErrorClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RateLimit => "rate_limit",
            Self::AuthenticationFailed => "authentication_failed",
            Self::BillingError => "billing_error",
            Self::ProviderOutage => "provider_outage",
            Self::InvalidRequest => "invalid_request",
            Self::ModelNotFound => "model_not_found",
            Self::ContextLimit => "context_limit",
            Self::ToolExecutionFailed => "tool_execution_failed",
            Self::PermissionDenied => "permission_denied",
            Self::Timeout => "timeout",
            Self::NetworkError => "network_error",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for SafeErrorClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
