use super::{MAX_COORDINATOR_BYTES, MAX_TOKEN_BYTES, ValidationError};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Validates a canonical lowercase slug/token (`[a-z][a-z0-9_-]{0,63}`).
///
/// # Errors
/// Returns a static diagnostic reason if `value` is empty, exceeds 64 bytes, does not start
/// with a lowercase ASCII letter, or contains disallowed characters.
pub fn validate_lowercase_token(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.len() > MAX_TOKEN_BYTES {
        return Err("must be between 1 and 64 bytes");
    }
    let Some(&first) = value.as_bytes().first() else {
        return Err("must not be empty");
    };
    if !first.is_ascii_lowercase() {
        return Err("must start with a lowercase ASCII letter");
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err("may only contain lowercase ASCII letters, digits, `_`, and `-`");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TicketState(String);

impl TicketState {
    /// Parses a canonical lowercase ticket state token (e.g. `open`, `in_progress`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the state token is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        validate_lowercase_token(&value).map_err(|reason| ValidationError::InvalidField {
            field: "state",
            reason,
        })?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn is_open_for_work(&self) -> bool {
        matches!(self.as_str(), "open" | "backlog" | "todo" | "in_progress")
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TicketState {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<TicketState> for String {
    fn from(value: TicketState) -> Self {
        value.0
    }
}

impl FromStr for TicketState {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for TicketState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ErrorCode(String);

impl ErrorCode {
    /// Parses a canonical lowercase partial-error code (e.g. `graphql_partial`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the error code is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        validate_lowercase_token(&value).map_err(|reason| ValidationError::InvalidField {
            field: "code",
            reason,
        })?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ErrorCode {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ErrorCode> for String {
    fn from(value: ErrorCode) -> Self {
        value.0
    }
}

impl FromStr for ErrorCode {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CoordinatorId(String);

impl CoordinatorId {
    /// Parses a non-empty coordinator identifier without surrounding whitespace or control chars.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the coordinator identifier is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_COORDINATOR_BYTES {
            return Err(ValidationError::InvalidField {
                field: "coordinator",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if value.trim() != value || value.chars().any(char::is_control) {
            return Err(ValidationError::InvalidField {
                field: "coordinator",
                reason: "must not contain leading/trailing whitespace or control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CoordinatorId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CoordinatorId> for String {
    fn from(value: CoordinatorId) -> Self {
        value.0
    }
}

impl FromStr for CoordinatorId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for CoordinatorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NonEmptyText(String);

impl NonEmptyText {
    /// Parses non-empty single-line text without surrounding whitespace or control characters.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the text is empty, padded with whitespace, or contains
    /// control characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(ValidationError::InvalidField {
                field: "text",
                reason: "must not be empty",
            });
        }
        if value.trim() != value {
            return Err(ValidationError::InvalidField {
                field: "text",
                reason: "must not have leading or trailing whitespace",
            });
        }
        if value.chars().any(char::is_control) {
            return Err(ValidationError::InvalidField {
                field: "text",
                reason: "must not contain control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NonEmptyText {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<NonEmptyText> for String {
    fn from(value: NonEmptyText) -> Self {
        value.0
    }
}

impl FromStr for NonEmptyText {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for NonEmptyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
