use std::{fmt, num::NonZeroU64, str::FromStr};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::Timestamp;

use crate::store::DecisionId;

use super::{ActionMarker, ClaimError, DEFAULT_LEASE_DURATION, add_duration};

const MAX_EXECUTION_ID_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClaimNumber(NonZeroU64);

impl ClaimNumber {
    #[must_use]
    pub const fn first() -> Self {
        Self(NonZeroU64::MIN)
    }

    /// Creates a claim number from a strictly positive integer (`>= 1`).
    ///
    /// # Errors
    /// Returns [`ClaimError::InvalidField`] if `value` is `0`.
    pub fn new(value: u64) -> Result<Self, ClaimError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(ClaimError::InvalidField {
                field: "claim_number",
                reason: "must be >= 1",
            })
    }

    /// Returns the strictly greater successor (`self + 1`).
    ///
    /// # Errors
    /// Returns [`ClaimError::ClaimNumberOverflow`] if `self` is `u64::MAX`.
    pub fn next(self) -> Result<Self, ClaimError> {
        let next = self
            .0
            .get()
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| ClaimError::ClaimNumberOverflow {
                current: self.0.get(),
            })?;
        Ok(Self(next))
    }

    /// Returns `1` when `previous` is `None`, or `previous + 1` otherwise.
    ///
    /// # Errors
    /// Returns [`ClaimError::ClaimNumberOverflow`] if `previous` is `u64::MAX`.
    pub fn next_after(previous: Option<NonZeroU64>) -> Result<Self, ClaimError> {
        previous.map_or_else(|| Ok(Self::first()), |prev| Self(prev).next())
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    #[must_use]
    pub const fn as_non_zero(self) -> NonZeroU64 {
        self.0
    }
}

impl From<NonZeroU64> for ClaimNumber {
    fn from(value: NonZeroU64) -> Self {
        Self(value)
    }
}

impl From<ClaimNumber> for NonZeroU64 {
    fn from(value: ClaimNumber) -> Self {
        value.0
    }
}

impl fmt::Display for ClaimNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ExecutionId(String);

impl ExecutionId {
    /// Parses a validated execution identifier (`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`, no `..`).
    ///
    /// # Errors
    /// Returns [`ClaimError::InvalidField`] if the identifier is empty, too long, contains `..`,
    /// or uses unsafe characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ClaimError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_EXECUTION_ID_BYTES {
            return Err(ClaimError::InvalidField {
                field: "execution_id",
                reason: "must be between 1 and 128 bytes",
            });
        }
        let Some(&first) = value.as_bytes().first() else {
            return Err(ClaimError::InvalidField {
                field: "execution_id",
                reason: "must not be empty",
            });
        };
        if !first.is_ascii_alphanumeric() {
            return Err(ClaimError::InvalidField {
                field: "execution_id",
                reason: "must start with an ASCII letter or digit",
            });
        }
        if value.contains("..") {
            return Err(ClaimError::InvalidField {
                field: "execution_id",
                reason: "must not contain `..`",
            });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(ClaimError::InvalidField {
                field: "execution_id",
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

impl TryFrom<String> for ExecutionId {
    type Error = ClaimError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ExecutionId> for String {
    fn from(value: ExecutionId) -> Self {
        value.0
    }
}

impl FromStr for ExecutionId {
    type Err = ClaimError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ExecutionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimToken {
    decision_id: DecisionId,
    claim_number: ClaimNumber,
    execution_id: ExecutionId,
}

impl ClaimToken {
    #[must_use]
    pub const fn new(
        decision_id: DecisionId,
        claim_number: ClaimNumber,
        execution_id: ExecutionId,
    ) -> Self {
        Self {
            decision_id,
            claim_number,
            execution_id,
        }
    }

    #[must_use]
    pub const fn decision_id(&self) -> &DecisionId {
        &self.decision_id
    }

    #[must_use]
    pub const fn claim_number(&self) -> ClaimNumber {
        self.claim_number
    }

    #[must_use]
    pub const fn execution_id(&self) -> &ExecutionId {
        &self.execution_id
    }

    #[must_use]
    pub fn marker(&self) -> ActionMarker {
        ActionMarker::new(self.decision_id.clone(), self.claim_number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimLeaseInput {
    pub decision_id: DecisionId,
    pub claim_number: ClaimNumber,
    pub execution_id: ExecutionId,
    pub claimed_at: Timestamp,
    pub expires_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ClaimLeaseInput")]
pub struct ClaimLease {
    decision_id: DecisionId,
    claim_number: ClaimNumber,
    execution_id: ExecutionId,
    claimed_at: Timestamp,
    expires_at: Timestamp,
}

impl ClaimLease {
    /// Constructs a validated [`ClaimLease`] whose `expires_at` is strictly after `claimed_at`.
    ///
    /// # Errors
    /// Returns [`ClaimError::InvalidCombination`] if `expires_at <= claimed_at`.
    pub fn new(input: ClaimLeaseInput) -> Result<Self, ClaimError> {
        if input.expires_at <= input.claimed_at {
            return Err(ClaimError::InvalidCombination {
                reason: "claim lease expires_at must be strictly after claimed_at",
            });
        }
        Ok(Self {
            decision_id: input.decision_id,
            claim_number: input.claim_number,
            execution_id: input.execution_id,
            claimed_at: input.claimed_at,
            expires_at: input.expires_at,
        })
    }

    /// Constructs a [`ClaimLease`] with the standard 20-minute TTL (`claimed_at + 20 min`).
    ///
    /// # Errors
    /// Returns [`ClaimError`] if computing `claimed_at + 20 min` overflows.
    pub fn with_default_ttl(
        decision_id: DecisionId,
        claim_number: ClaimNumber,
        execution_id: ExecutionId,
        claimed_at: Timestamp,
    ) -> Result<Self, ClaimError> {
        let expires_at = add_duration(&claimed_at, DEFAULT_LEASE_DURATION)?;
        Self::new(ClaimLeaseInput {
            decision_id,
            claim_number,
            execution_id,
            claimed_at,
            expires_at,
        })
    }

    #[must_use]
    pub const fn decision_id(&self) -> &DecisionId {
        &self.decision_id
    }

    #[must_use]
    pub const fn claim_number(&self) -> ClaimNumber {
        self.claim_number
    }

    #[must_use]
    pub const fn execution_id(&self) -> &ExecutionId {
        &self.execution_id
    }

    #[must_use]
    pub const fn claimed_at(&self) -> &Timestamp {
        &self.claimed_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> &Timestamp {
        &self.expires_at
    }

    #[must_use]
    pub fn is_valid_at(&self, now: &Timestamp) -> bool {
        now < &self.expires_at
    }

    #[must_use]
    pub fn is_expired_at(&self, now: &Timestamp) -> bool {
        now >= &self.expires_at
    }

    #[must_use]
    pub fn token(&self) -> ClaimToken {
        ClaimToken::new(
            self.decision_id.clone(),
            self.claim_number,
            self.execution_id.clone(),
        )
    }

    #[must_use]
    pub fn marker(&self) -> ActionMarker {
        ActionMarker::new(self.decision_id.clone(), self.claim_number)
    }

    /// Returns a renewed copy of this lease with a monotonic `new_expires_at >= self.expires_at`.
    ///
    /// # Errors
    /// Returns [`ClaimError::InvalidCombination`] if `new_expires_at` precedes the current expiry.
    pub fn renewed(&self, new_expires_at: Timestamp) -> Result<Self, ClaimError> {
        if new_expires_at < self.expires_at {
            return Err(ClaimError::InvalidCombination {
                reason: "renewed lease expires_at cannot move earlier than current expires_at",
            });
        }
        Self::new(ClaimLeaseInput {
            decision_id: self.decision_id.clone(),
            claim_number: self.claim_number,
            execution_id: self.execution_id.clone(),
            claimed_at: self.claimed_at.clone(),
            expires_at: new_expires_at,
        })
    }
}

impl TryFrom<ClaimLeaseInput> for ClaimLease {
    type Error = ClaimError;

    fn try_from(input: ClaimLeaseInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
