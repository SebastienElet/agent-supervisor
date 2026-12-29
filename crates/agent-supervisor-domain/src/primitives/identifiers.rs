use serde::{Deserialize, Serialize};

use super::{MAX_ACTOR_ID_BYTES, MAX_EXTERNAL_ID_BYTES, MAX_TICKET_KEY_BYTES, ValidationError};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ExternalId(String);

impl ExternalId {
    /// Parses an opaque external identifier safe for composite event IDs.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the value is empty, too long, or contains whitespace,
    /// control characters, or event-ID delimiters (`:`, `#`, `=`).
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_EXTERNAL_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "id",
                reason: "must be between 1 and 255 bytes",
            });
        }
        if value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':' | '#' | '='))
        {
            return Err(ValidationError::InvalidField {
                field: "id",
                reason: "must not contain whitespace, control characters, `:`, `#`, or `=`",
            });
        }
        Ok(Self(value))
    }
}

impl_string_newtype!(ExternalId);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ActorId(String);

impl ActorId {
    /// Parses a non-empty actor identifier without whitespace or control characters.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the identifier is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_ACTOR_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "author",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::InvalidField {
                field: "author",
                reason: "must not contain whitespace or control characters",
            });
        }
        Ok(Self(value))
    }
}

impl_string_newtype!(ActorId);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TicketKey(String);

impl TicketKey {
    /// Parses a readable ticket key (e.g. `ENG-482` or `owner/repo#3`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the key is empty, too long, or contains whitespace or
    /// control characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_TICKET_KEY_BYTES {
            return Err(ValidationError::InvalidField {
                field: "key",
                reason: "must be between 1 and 255 bytes",
            });
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::InvalidField {
                field: "key",
                reason: "must not contain whitespace or control characters",
            });
        }
        Ok(Self(value))
    }
}

impl_string_newtype!(TicketKey);
