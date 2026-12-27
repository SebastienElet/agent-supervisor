mod record;
pub use record::{
    DecisionRecord, DecisionRecordInput, HumanDecisionContext, PersistedWebhookRoute,
};

use std::{fmt, num::NonZeroU64, str::FromStr};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{NonEmptyText, Timestamp};

use super::StoreError;

const MAX_DECISION_ID_BYTES: usize = 128;
const MAX_DECISION_KIND_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DecisionId(String);

impl DecisionId {
    /// Parses a filename-safe decision identifier (`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`, no `..`).
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidField`] if the identifier is empty, too long, starts with a
    /// non-alphanumeric character, contains `..`, or uses unsafe filename characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, StoreError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_DECISION_ID_BYTES {
            return Err(StoreError::InvalidField {
                field: "decision_id",
                reason: "must be between 1 and 128 bytes",
            });
        }
        let Some(&first) = value.as_bytes().first() else {
            return Err(StoreError::InvalidField {
                field: "decision_id",
                reason: "must not be empty",
            });
        };
        if !first.is_ascii_alphanumeric() {
            return Err(StoreError::InvalidField {
                field: "decision_id",
                reason: "must start with an ASCII letter or digit",
            });
        }
        if value.contains("..") {
            return Err(StoreError::InvalidField {
                field: "decision_id",
                reason: "must not contain `..`",
            });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(StoreError::InvalidField {
                field: "decision_id",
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

impl TryFrom<String> for DecisionId {
    type Error = StoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<DecisionId> for String {
    fn from(value: DecisionId) -> Self {
        value.0
    }
}

impl FromStr for DecisionId {
    type Err = StoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for DecisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DecisionKind(String);

impl DecisionKind {
    /// Parses a canonical lowercase decision kind token (`[a-z][a-z0-9_-]{0,63}`).
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidField`] if the token is empty, too long, or malformed.
    pub fn parse(raw: impl Into<String>) -> Result<Self, StoreError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_DECISION_KIND_BYTES {
            return Err(StoreError::InvalidField {
                field: "kind",
                reason: "must be between 1 and 64 bytes",
            });
        }
        let Some(&first) = value.as_bytes().first() else {
            return Err(StoreError::InvalidField {
                field: "kind",
                reason: "must not be empty",
            });
        };
        if !first.is_ascii_lowercase() {
            return Err(StoreError::InvalidField {
                field: "kind",
                reason: "must start with a lowercase ASCII letter",
            });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        {
            return Err(StoreError::InvalidField {
                field: "kind",
                reason: "may only contain lowercase ASCII letters, digits, `_`, and `-`",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DecisionKind {
    type Error = StoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<DecisionKind> for String {
    fn from(value: DecisionKind) -> Self {
        value.0
    }
}

impl FromStr for DecisionKind {
    type Err = StoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for DecisionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryChannel {
    Webhook,
    Direct,
}

impl DeliveryChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Direct => "direct",
        }
    }
}

impl fmt::Display for DeliveryChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Pending,
    Sent,
    Claimed,
    AwaitingHuman,
    Handled,
    Obsolete,
}

impl DecisionStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sent => "sent",
            Self::Claimed => "claimed",
            Self::AwaitingHuman => "awaiting_human",
            Self::Handled => "handled",
            Self::Obsolete => "obsolete",
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Sent | Self::Claimed | Self::AwaitingHuman
        )
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Handled | Self::Obsolete)
    }

    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Pending,
                Self::Sent | Self::Handled | Self::AwaitingHuman | Self::Obsolete
            ) | (
                Self::Sent,
                Self::Pending
                    | Self::Claimed
                    | Self::Handled
                    | Self::AwaitingHuman
                    | Self::Obsolete
            ) | (
                Self::AwaitingHuman,
                Self::Pending | Self::Claimed | Self::Handled | Self::Obsolete
            ) | (
                Self::Claimed,
                Self::Pending | Self::Handled | Self::Obsolete
            )
        )
    }
}

impl fmt::Display for DecisionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawDecisionTransition")]
pub struct DecisionTransition {
    from: DecisionStatus,
    to: DecisionStatus,
    at: Timestamp,
    claim_number: Option<NonZeroU64>,
    reason: Option<NonEmptyText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecisionTransition {
    from: DecisionStatus,
    to: DecisionStatus,
    at: Timestamp,
    claim_number: Option<NonZeroU64>,
    reason: Option<NonEmptyText>,
}

impl DecisionTransition {
    /// Creates a validated decision state transition entry.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the transition edge is disallowed or its metadata conflicts with
    /// the target state.
    pub fn new(
        from: DecisionStatus,
        to: DecisionStatus,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        reason: Option<NonEmptyText>,
    ) -> Result<Self, StoreError> {
        if !from.can_transition_to(to) {
            return Err(StoreError::InvalidTransition {
                from: from.as_str(),
                to: to.as_str(),
            });
        }
        match to {
            DecisionStatus::Claimed => {
                if claim_number.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `claimed` requires claim_number",
                    });
                }
            }
            DecisionStatus::Pending => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `pending` must not carry claim_number",
                    });
                }
                if reason.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "requeue transition to `pending` requires a reason",
                    });
                }
            }
            DecisionStatus::Sent => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `sent` must not carry claim_number",
                    });
                }
            }
            DecisionStatus::Handled => {}
            DecisionStatus::AwaitingHuman | DecisionStatus::Obsolete => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to waiting or obsolete must not carry claim_number",
                    });
                }
                if reason.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to waiting or obsolete requires a reason",
                    });
                }
            }
        }
        Ok(Self {
            from,
            to,
            at,
            claim_number,
            reason,
        })
    }

    #[must_use]
    pub const fn from(&self) -> DecisionStatus {
        self.from
    }

    #[must_use]
    pub const fn to(&self) -> DecisionStatus {
        self.to
    }

    #[must_use]
    pub const fn at(&self) -> &Timestamp {
        &self.at
    }

    #[must_use]
    pub const fn claim_number(&self) -> Option<NonZeroU64> {
        self.claim_number
    }

    #[must_use]
    pub const fn reason(&self) -> Option<&NonEmptyText> {
        self.reason.as_ref()
    }
}

impl TryFrom<RawDecisionTransition> for DecisionTransition {
    type Error = StoreError;

    fn try_from(raw: RawDecisionTransition) -> Result<Self, Self::Error> {
        Self::new(raw.from, raw.to, raw.at, raw.claim_number, raw.reason)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandledRecord {
    decision_id: DecisionId,
    handled_at: Timestamp,
    claim_number: Option<NonZeroU64>,
    summary: Option<NonEmptyText>,
}

impl HandledRecord {
    #[must_use]
    pub const fn new(
        decision_id: DecisionId,
        handled_at: Timestamp,
        claim_number: Option<NonZeroU64>,
        summary: Option<NonEmptyText>,
    ) -> Self {
        Self {
            decision_id,
            handled_at,
            claim_number,
            summary,
        }
    }

    #[must_use]
    pub const fn decision_id(&self) -> &DecisionId {
        &self.decision_id
    }

    #[must_use]
    pub const fn handled_at(&self) -> &Timestamp {
        &self.handled_at
    }

    #[must_use]
    pub const fn claim_number(&self) -> Option<NonZeroU64> {
        self.claim_number
    }

    #[must_use]
    pub const fn summary(&self) -> Option<&NonEmptyText> {
        self.summary.as_ref()
    }
}
