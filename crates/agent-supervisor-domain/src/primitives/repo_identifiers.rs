use std::{fmt, num::NonZeroU64};

use serde::{Deserialize, Serialize};

use super::{MAX_REPOSITORY_BYTES, ValidationError};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepositoryId(String);

impl RepositoryId {
    /// Parses a canonical repository identifier (`owner/repo` or nested `group/sub/repo`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the repository slug is malformed.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_REPOSITORY_BYTES {
            return Err(ValidationError::InvalidField {
                field: "repository",
                reason: "must be between 1 and 255 bytes",
            });
        }
        let mut segment_count: usize = 0;
        for segment in value.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(ValidationError::InvalidField {
                    field: "repository",
                    reason: "segments must be non-empty and not `.` or `..`",
                });
            }
            if !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(ValidationError::InvalidField {
                    field: "repository",
                    reason: "segments may only contain ASCII letters, digits, `.`, `-`, `_`",
                });
            }
            segment_count = segment_count.saturating_add(1);
        }
        if segment_count < 2 {
            return Err(ValidationError::InvalidField {
                field: "repository",
                reason: "must include at least owner and repository separated by `/`",
            });
        }
        Ok(Self(value))
    }
}

impl_string_newtype!(RepositoryId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PullRequestNumber(NonZeroU64);

impl PullRequestNumber {
    /// Creates a pull request number from a strictly positive integer.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `value` is `0`.
    pub fn new(value: u64) -> Result<Self, ValidationError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(ValidationError::InvalidField {
                field: "number",
                reason: "must be >= 1",
            })
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for PullRequestNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CommitSha(String);

impl CommitSha {
    /// Parses a full lowercase Git commit SHA (40 or 64 lowercase hex characters).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the SHA is not 40 or 64 lowercase hex characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if !matches!(value.len(), 40 | 64) {
            return Err(ValidationError::InvalidField {
                field: "head_sha",
                reason: "must be 40 (SHA-1) or 64 (SHA-256) lowercase hex characters",
            });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(ValidationError::InvalidField {
                field: "head_sha",
                reason: "must contain only lowercase ASCII hex characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn is_abbreviated(raw: &str) -> bool {
        (7..40).contains(&raw.len())
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }
}

impl_string_newtype!(CommitSha);
