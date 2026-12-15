use std::{collections::BTreeSet, fmt, num::NonZeroU64, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::state::{EventId, NonEmptyText, Timestamp};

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
pub enum DecisionStatus {
    Pending,
    Sent,
    Claimed,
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
            Self::Handled => "handled",
            Self::Obsolete => "obsolete",
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Sent | Self::Claimed)
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Handled | Self::Obsolete)
    }

    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Pending, Self::Sent | Self::Obsolete)
                | (
                    Self::Sent,
                    Self::Pending | Self::Claimed | Self::Handled | Self::Obsolete
                )
                | (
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
            DecisionStatus::Obsolete => {
                if claim_number.is_some() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `obsolete` must not carry claim_number",
                    });
                }
                if reason.is_none() {
                    return Err(StoreError::InvalidCombination {
                        reason: "transition to `obsolete` requires a reason",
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRecordInput {
    pub id: DecisionId,
    pub kind: DecisionKind,
    pub event_ids: Vec<EventId>,
    pub summary: NonEmptyText,
    pub status: DecisionStatus,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub last_claim_number: Option<NonZeroU64>,
    pub transitions: Vec<DecisionTransition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DecisionRecordInput")]
pub struct DecisionRecord {
    id: DecisionId,
    kind: DecisionKind,
    event_ids: Vec<EventId>,
    summary: NonEmptyText,
    status: DecisionStatus,
    created_at: Timestamp,
    updated_at: Timestamp,
    last_claim_number: Option<NonZeroU64>,
    transitions: Vec<DecisionTransition>,
}

impl DecisionRecord {
    /// Creates a new decision in the initial `pending` state.
    ///
    /// # Errors
    /// Returns [`StoreError`] if `event_ids` is empty or contains duplicates.
    pub fn new_pending(
        id: DecisionId,
        kind: DecisionKind,
        event_ids: Vec<EventId>,
        summary: NonEmptyText,
        created_at: Timestamp,
    ) -> Result<Self, StoreError> {
        Self::from_input(DecisionRecordInput {
            id,
            kind,
            event_ids,
            summary,
            status: DecisionStatus::Pending,
            created_at: created_at.clone(),
            updated_at: created_at,
            last_claim_number: None,
            transitions: Vec::new(),
        })
    }

    /// Validates and constructs a [`DecisionRecord`] from raw fields.
    ///
    /// # Errors
    /// Returns [`StoreError`] if event IDs, timestamps, claim numbers, or the transition chain are
    /// inconsistent.
    pub fn from_input(input: DecisionRecordInput) -> Result<Self, StoreError> {
        if input.event_ids.is_empty() {
            return Err(StoreError::InvalidCombination {
                reason: "decision must reference at least one event_id",
            });
        }
        let mut seen_events = BTreeSet::new();
        for event_id in &input.event_ids {
            if !seen_events.insert(event_id) {
                return Err(StoreError::InvalidCombination {
                    reason: "decision event_ids must be unique",
                });
            }
        }
        if input.updated_at < input.created_at {
            return Err(StoreError::InvalidCombination {
                reason: "decision updated_at must be >= created_at",
            });
        }

        let mut current_status = DecisionStatus::Pending;
        let mut last_ts = &input.created_at;
        let mut highest_claim: Option<NonZeroU64> = None;

        for transition in &input.transitions {
            if transition.from() != current_status {
                return Err(StoreError::InvalidCombination {
                    reason: "decision transition chain is not contiguous from `pending`",
                });
            }
            if transition.at() < last_ts {
                return Err(StoreError::InvalidCombination {
                    reason: "decision transition timestamps must be non-decreasing",
                });
            }
            if transition.to() == DecisionStatus::Claimed {
                let Some(claim_number) = transition.claim_number() else {
                    return Err(StoreError::InvalidCombination {
                        reason: "claimed transition must include claim_number",
                    });
                };
                if let Some(prev) = highest_claim
                    && claim_number <= prev
                {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: claim_number.get(),
                    });
                }
                highest_claim = Some(claim_number);
            } else if transition.to() == DecisionStatus::Handled
                && let Some(claim_number) = transition.claim_number()
            {
                if let Some(prev) = highest_claim
                    && claim_number < prev
                {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: claim_number.get(),
                    });
                }
                highest_claim = Some(claim_number);
            }
            current_status = transition.to();
            last_ts = transition.at();
        }

        if current_status != input.status {
            return Err(StoreError::InvalidCombination {
                reason: "decision status does not match its transition history",
            });
        }
        if last_ts != &input.updated_at {
            return Err(StoreError::InvalidCombination {
                reason: "decision updated_at must equal its latest transition timestamp (or created_at)",
            });
        }
        if highest_claim != input.last_claim_number {
            return Err(StoreError::InvalidCombination {
                reason: "decision last_claim_number does not match its transition history",
            });
        }

        Ok(Self {
            id: input.id,
            kind: input.kind,
            event_ids: input.event_ids,
            summary: input.summary,
            status: input.status,
            created_at: input.created_at,
            updated_at: input.updated_at,
            last_claim_number: input.last_claim_number,
            transitions: input.transitions,
        })
    }

    fn apply_transition(
        &mut self,
        to: DecisionStatus,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        reason: Option<NonEmptyText>,
    ) -> Result<(), StoreError> {
        if at < self.updated_at {
            return Err(StoreError::InvalidCombination {
                reason: "transition timestamp cannot precede decision updated_at",
            });
        }
        let transition =
            DecisionTransition::new(self.status, to, at.clone(), claim_number, reason)?;
        let next_claim = match to {
            DecisionStatus::Claimed => {
                let Some(next) = claim_number else {
                    return Err(StoreError::InvalidCombination {
                        reason: "claimed transition must include claim_number",
                    });
                };
                if let Some(prev) = self.last_claim_number
                    && next <= prev
                {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: next.get(),
                    });
                }
                Some(next)
            }
            DecisionStatus::Handled => match (self.last_claim_number, claim_number) {
                (Some(prev), Some(next)) if next < prev => {
                    return Err(StoreError::ClaimNumberNotIncreasing {
                        previous: prev.get(),
                        attempted: next.get(),
                    });
                }
                (_, Some(next)) => Some(next),
                (prev, None) => prev,
            },
            DecisionStatus::Pending | DecisionStatus::Sent | DecisionStatus::Obsolete => {
                self.last_claim_number
            }
        };

        self.status = to;
        self.updated_at = at;
        self.last_claim_number = next_claim;
        self.transitions.push(transition);
        Ok(())
    }

    /// Transitions a `pending` decision to `sent`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `pending` or `at` precedes `updated_at`.
    pub fn mark_sent(&mut self, at: Timestamp) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Sent, at, None, None)
    }

    /// Transitions a `sent` decision to `claimed` with a strictly increasing claim number.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the transition is invalid, `at` regresses, or `claim_number` does
    /// not strictly increase.
    pub fn mark_claimed(
        &mut self,
        claim_number: NonZeroU64,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Claimed, at, Some(claim_number), None)
    }

    /// Returns a `sent` or `claimed` decision back to `pending` for re-evaluation.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `sent` or `claimed`, or `at` regresses.
    pub fn requeue_pending(
        &mut self,
        at: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Pending, at, None, Some(reason))
    }

    /// Marks a `sent` or `claimed` decision as `handled`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the transition is invalid, `at` regresses, or `claim_number` is
    /// older than the latest recorded claim number.
    pub fn mark_handled(
        &mut self,
        at: Timestamp,
        claim_number: Option<NonZeroU64>,
        note: Option<NonEmptyText>,
    ) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Handled, at, claim_number, note)
    }

    /// Marks an active decision (`pending`, `sent`, or `claimed`) as `obsolete`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is already terminal or `at` regresses.
    pub fn mark_obsolete(&mut self, at: Timestamp, reason: NonEmptyText) -> Result<(), StoreError> {
        self.apply_transition(DecisionStatus::Obsolete, at, None, Some(reason))
    }

    #[must_use]
    pub const fn id(&self) -> &DecisionId {
        &self.id
    }

    #[must_use]
    pub const fn kind(&self) -> &DecisionKind {
        &self.kind
    }

    #[must_use]
    pub fn event_ids(&self) -> &[EventId] {
        &self.event_ids
    }

    #[must_use]
    pub const fn summary(&self) -> &NonEmptyText {
        &self.summary
    }

    #[must_use]
    pub const fn status(&self) -> DecisionStatus {
        self.status
    }

    #[must_use]
    pub const fn created_at(&self) -> &Timestamp {
        &self.created_at
    }

    #[must_use]
    pub const fn updated_at(&self) -> &Timestamp {
        &self.updated_at
    }

    #[must_use]
    pub const fn last_claim_number(&self) -> Option<NonZeroU64> {
        self.last_claim_number
    }

    #[must_use]
    pub fn transitions(&self) -> &[DecisionTransition] {
        &self.transitions
    }
}

impl TryFrom<DecisionRecordInput> for DecisionRecord {
    type Error = StoreError;

    fn try_from(input: DecisionRecordInput) -> Result<Self, Self::Error> {
        Self::from_input(input)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
