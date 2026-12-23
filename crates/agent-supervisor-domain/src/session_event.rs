use std::{fmt, num::NonZeroU32, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{HerdrId, ReportedTokenUsage, Timestamp, ValidationError};

pub const SESSION_EVENT_SCHEMA_VERSION: u32 = 1;
pub const MAX_SESSION_EVENT_BYTES: usize = 2048;

const MAX_EVENT_ID_BYTES: usize = 128;
const MAX_SESSION_ID_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NativeEventId(String);

impl NativeEventId {
    /// Parses a filename-safe native event identifier (`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`, no `..`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the identifier is empty, too long, starts with a
    /// non-alphanumeric character, contains `..`, or uses unsafe characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_EVENT_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "event_id",
                reason: "must be between 1 and 128 bytes",
            });
        }
        let Some(&first) = value.as_bytes().first() else {
            return Err(ValidationError::InvalidField {
                field: "event_id",
                reason: "must not be empty",
            });
        };
        if !first.is_ascii_alphanumeric() {
            return Err(ValidationError::InvalidField {
                field: "event_id",
                reason: "must start with an ASCII letter or digit",
            });
        }
        if value.contains("..") {
            return Err(ValidationError::InvalidField {
                field: "event_id",
                reason: "must not contain `..`",
            });
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(ValidationError::InvalidField {
                field: "event_id",
                reason: "may only contain ASCII letters, digits, `-`, `_`, and `.`",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NativeEventId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<NativeEventId> for String {
    fn from(value: NativeEventId) -> Self {
        value.0
    }
}

impl FromStr for NativeEventId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for NativeEventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventSource {
    ClaudeCode,
}

impl SessionEventSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
        }
    }
}

impl fmt::Display for SessionEventSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventKind {
    Start,
    PermissionWait,
    ToolFailure,
    ApiError,
    Stop,
}

impl SessionEventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::PermissionWait => "permission_wait",
            Self::ToolFailure => "tool_failure",
            Self::ApiError => "api_error",
            Self::Stop => "stop",
        }
    }

    #[must_use]
    pub const fn requires_error_class(self) -> bool {
        matches!(self, Self::ToolFailure | Self::ApiError)
    }
}

impl fmt::Display for SessionEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEventRecordInput {
    pub schema_version: u32,
    pub event_id: NativeEventId,
    pub source: SessionEventSource,
    pub session: SessionId,
    #[serde(default)]
    pub terminal_id: Option<HerdrId>,
    pub attempt: NonZeroU32,
    pub timestamp: Timestamp,
    pub kind: SessionEventKind,
    #[serde(default)]
    pub error_class: SafeErrorClass,
    #[serde(default)]
    pub token_usage: Option<ReportedTokenUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SessionEventRecordInput")]
pub struct SessionEventRecord {
    schema_version: u32,
    event_id: NativeEventId,
    source: SessionEventSource,
    session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_id: Option<HerdrId>,
    attempt: NonZeroU32,
    timestamp: Timestamp,
    kind: SessionEventKind,
    error_class: SafeErrorClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_usage: Option<ReportedTokenUsage>,
}

impl SessionEventRecord {
    /// Validates and constructs a bounded local session event record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `schema_version` is unsupported or `error_class`
    /// contradicts `kind`.
    pub fn new(input: SessionEventRecordInput) -> Result<Self, ValidationError> {
        if input.schema_version != SESSION_EVENT_SCHEMA_VERSION {
            return Err(ValidationError::UnsupportedSchemaVersion {
                found: input.schema_version,
                expected: SESSION_EVENT_SCHEMA_VERSION,
            });
        }
        if input.kind.requires_error_class() && input.error_class == SafeErrorClass::None {
            return Err(ValidationError::InvalidCombination {
                reason: "tool_failure and api_error events require a non-none safe error_class",
            });
        }
        if !input.kind.requires_error_class() && input.error_class != SafeErrorClass::None {
            return Err(ValidationError::InvalidCombination {
                reason: "start, permission_wait and stop events must use error_class `none`",
            });
        }
        if let Some(usage) = input.token_usage {
            usage.validate()?;
        }
        Ok(Self {
            schema_version: input.schema_version,
            event_id: input.event_id,
            source: input.source,
            session: input.session,
            terminal_id: input.terminal_id,
            attempt: input.attempt,
            timestamp: input.timestamp,
            kind: input.kind,
            error_class: input.error_class,
            token_usage: input.token_usage,
        })
    }

    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub const fn event_id(&self) -> &NativeEventId {
        &self.event_id
    }

    #[must_use]
    pub const fn source(&self) -> SessionEventSource {
        self.source
    }

    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    #[must_use]
    pub const fn terminal_id(&self) -> Option<&HerdrId> {
        self.terminal_id.as_ref()
    }

    #[must_use]
    pub const fn attempt(&self) -> NonZeroU32 {
        self.attempt
    }

    #[must_use]
    pub const fn timestamp(&self) -> &Timestamp {
        &self.timestamp
    }

    #[must_use]
    pub const fn kind(&self) -> SessionEventKind {
        self.kind
    }

    #[must_use]
    pub const fn error_class(&self) -> SafeErrorClass {
        self.error_class
    }

    #[must_use]
    pub const fn token_usage(&self) -> Option<ReportedTokenUsage> {
        self.token_usage
    }
}

impl TryFrom<SessionEventRecordInput> for SessionEventRecord {
    type Error = ValidationError;

    fn try_from(input: SessionEventRecordInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
