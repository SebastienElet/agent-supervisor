use std::{
    fmt::{self, Write as _},
    num::NonZeroU64,
    str::FromStr,
};

use serde::{Deserialize, Serialize};

use crate::{CoordinatorId, NonEmptyText, Timestamp, ValidationError, sha256};

use super::{LifecycleError, identity::WorkItemId, observation::UnknownReason};

const MAX_IDEMPOTENCY_KEY_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    /// Parses a bounded ASCII idempotency key for an active intention.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the key is empty, too long, or uses disallowed characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_IDEMPOTENCY_KEY_BYTES {
            return Err(ValidationError::InvalidField {
                field: "idempotency_key",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
        {
            return Err(ValidationError::InvalidField {
                field: "idempotency_key",
                reason: "may only contain ASCII letters, digits, `-`, `_`, `:`, and `.`",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn derive(work_item: &WorkItemId, kind: IntentionKind, attempt: NonZeroU64) -> Self {
        let payload = format!("{work_item}:{}:{attempt}", kind.as_str());
        let digest = sha256(payload.as_bytes());
        let mut encoded = String::with_capacity(96);
        let _ = write!(encoded, "intent:{}:", kind.as_str());
        for byte in digest {
            let _ = write!(encoded, "{byte:02x}");
        }
        Self(encoded)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for IdempotencyKey {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<IdempotencyKey> for String {
    fn from(value: IdempotencyKey) -> Self {
        value.0
    }
}

impl FromStr for IdempotencyKey {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FencingToken(NonZeroU64);

impl FencingToken {
    pub const INITIAL: Self = Self(NonZeroU64::MIN);

    /// Creates a strictly positive supervisor fencing token.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `value` is `0`.
    pub fn new(value: u64) -> Result<Self, ValidationError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(ValidationError::InvalidField {
                field: "fencing_token",
                reason: "must be >= 1",
            })
    }

    /// Advances to the next strictly greater fencing token.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the fencing token overflows `u64::MAX`.
    pub fn next(self) -> Result<Self, ValidationError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(ValidationError::InvalidField {
                field: "fencing_token",
                reason: "fencing token overflow",
            })
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for FencingToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawOwnershipLease")]
pub struct OwnershipLease {
    owner: CoordinatorId,
    fencing_token: FencingToken,
    acquired_at: Timestamp,
    expires_at: Timestamp,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOwnershipLease {
    owner: CoordinatorId,
    fencing_token: FencingToken,
    acquired_at: Timestamp,
    expires_at: Timestamp,
}

impl OwnershipLease {
    /// Creates a validated supervisor ownership lease with `expires_at > acquired_at`.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `expires_at <= acquired_at`.
    pub fn new(
        owner: CoordinatorId,
        fencing_token: FencingToken,
        acquired_at: Timestamp,
        expires_at: Timestamp,
    ) -> Result<Self, ValidationError> {
        if expires_at <= acquired_at {
            return Err(ValidationError::InvalidCombination {
                reason: "ownership lease expires_at must be strictly after acquired_at",
            });
        }
        Ok(Self {
            owner,
            fencing_token,
            acquired_at,
            expires_at,
        })
    }

    #[must_use]
    pub const fn owner(&self) -> &CoordinatorId {
        &self.owner
    }

    #[must_use]
    pub const fn fencing_token(&self) -> FencingToken {
        self.fencing_token
    }

    #[must_use]
    pub const fn acquired_at(&self) -> &Timestamp {
        &self.acquired_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> &Timestamp {
        &self.expires_at
    }

    #[must_use]
    pub fn is_expired_at(&self, now: &Timestamp) -> bool {
        now >= &self.expires_at
    }

    #[must_use]
    pub const fn supersedes(&self, other: &Self) -> bool {
        self.fencing_token.get() > other.fencing_token.get()
    }

    #[must_use]
    pub const fn accepts_token(&self, token: FencingToken) -> bool {
        self.fencing_token.get() == token.get()
    }
}

impl TryFrom<RawOwnershipLease> for OwnershipLease {
    type Error = ValidationError;

    fn try_from(raw: RawOwnershipLease) -> Result<Self, Self::Error> {
        Self::new(
            raw.owner,
            raw.fencing_token,
            raw.acquired_at,
            raw.expires_at,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentionKind {
    StartSession,
    ResumeSession,
    CleanupWorkspace,
}

impl IntentionKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StartSession => "start_session",
            Self::ResumeSession => "resume_session",
            Self::CleanupWorkspace => "cleanup_workspace",
        }
    }
}

impl fmt::Display for IntentionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntentionState {
    Pending {
        created_at: Timestamp,
    },
    Dispatched {
        dispatched_at: Timestamp,
    },
    Uncertain {
        uncertain_since: Timestamp,
        reason: NonEmptyText,
    },
    Confirmed {
        confirmed_at: Timestamp,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProbeOutcome {
    EffectObserved,
    EffectConfirmedAbsent,
    StillUnknown { reason: UnknownReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeResolution {
    Confirmed,
    ClearedForReemission,
    RemainsUncertain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveIntention {
    idempotency_key: IdempotencyKey,
    kind: IntentionKind,
    lease: OwnershipLease,
    state: IntentionState,
}

impl ActiveIntention {
    #[must_use]
    pub const fn new_pending(
        idempotency_key: IdempotencyKey,
        kind: IntentionKind,
        lease: OwnershipLease,
        created_at: Timestamp,
    ) -> Self {
        Self {
            idempotency_key,
            kind,
            lease,
            state: IntentionState::Pending { created_at },
        }
    }

    #[must_use]
    pub const fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }

    #[must_use]
    pub const fn kind(&self) -> IntentionKind {
        self.kind
    }

    #[must_use]
    pub const fn lease(&self) -> &OwnershipLease {
        &self.lease
    }

    #[must_use]
    pub const fn fencing_token(&self) -> FencingToken {
        self.lease.fencing_token()
    }

    #[must_use]
    pub const fn state(&self) -> &IntentionState {
        &self.state
    }

    #[must_use]
    pub const fn requires_probe(&self) -> bool {
        matches!(self.state, IntentionState::Uncertain { .. })
    }

    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        match self.state {
            IntentionState::Pending { .. }
            | IntentionState::Dispatched { .. }
            | IntentionState::Uncertain { .. } => true,
            IntentionState::Confirmed { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_confirmed(&self) -> bool {
        matches!(self.state, IntentionState::Confirmed { .. })
    }

    /// Transitions a `Pending` intention to `Dispatched` for the active lease holder.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` does not match the lease or the intention is not
    /// `Pending`.
    pub fn mark_dispatched(
        &mut self,
        token: FencingToken,
        dispatched_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Pending { .. } => {
                self.state = IntentionState::Dispatched { dispatched_at };
                Ok(())
            }
            IntentionState::Dispatched { .. }
            | IntentionState::Uncertain { .. }
            | IntentionState::Confirmed { .. } => Err(LifecycleError::InvalidIntentionTransition {
                reason: "only a pending intention can transition to dispatched",
            }),
        }
    }

    /// Marks an in-flight intention as `Uncertain`, requiring a probe before any re-emission.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` is stale or the intention is already `Confirmed`.
    pub fn mark_uncertain(
        &mut self,
        token: FencingToken,
        uncertain_since: Timestamp,
        reason: NonEmptyText,
    ) -> Result<(), LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Pending { .. }
            | IntentionState::Dispatched { .. }
            | IntentionState::Uncertain { .. } => {
                self.state = IntentionState::Uncertain {
                    uncertain_since,
                    reason,
                };
                Ok(())
            }
            IntentionState::Confirmed { .. } => Err(LifecycleError::InvalidIntentionTransition {
                reason: "confirmed intention cannot become uncertain",
            }),
        }
    }

    /// Confirms a `Dispatched` intention. An `Uncertain` intention must be resolved via
    /// [`Self::resolve_probe`].
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` is stale or the intention is not `Dispatched`.
    pub fn confirm(
        &mut self,
        token: FencingToken,
        confirmed_at: Timestamp,
    ) -> Result<(), LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Dispatched { .. } => {
                self.state = IntentionState::Confirmed { confirmed_at };
                Ok(())
            }
            IntentionState::Uncertain { .. } => {
                Err(LifecycleError::ProbeRequiredBeforeReemission {
                    key: self.idempotency_key.clone(),
                })
            }
            IntentionState::Pending { .. } | IntentionState::Confirmed { .. } => {
                Err(LifecycleError::InvalidIntentionTransition {
                    reason: "only a dispatched intention can be confirmed directly",
                })
            }
        }
    }

    /// Resolves an `Uncertain` intention using an explicit external probe outcome.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if `token` is stale or the intention is not `Uncertain`.
    pub fn resolve_probe(
        &mut self,
        token: FencingToken,
        outcome: &ProbeOutcome,
        probed_at: Timestamp,
    ) -> Result<ProbeResolution, LifecycleError> {
        self.verify_token(token)?;
        match self.state {
            IntentionState::Uncertain { .. } => match outcome {
                ProbeOutcome::EffectObserved => {
                    self.state = IntentionState::Confirmed {
                        confirmed_at: probed_at,
                    };
                    Ok(ProbeResolution::Confirmed)
                }
                ProbeOutcome::EffectConfirmedAbsent => Ok(ProbeResolution::ClearedForReemission),
                ProbeOutcome::StillUnknown { .. } => Ok(ProbeResolution::RemainsUncertain),
            },
            IntentionState::Pending { .. }
            | IntentionState::Dispatched { .. }
            | IntentionState::Confirmed { .. } => Err(LifecycleError::InvalidIntentionTransition {
                reason: "probe resolution applies only to an uncertain intention",
            }),
        }
    }

    const fn verify_token(&self, token: FencingToken) -> Result<(), LifecycleError> {
        if self.lease.accepts_token(token) {
            Ok(())
        } else {
            Err(LifecycleError::StaleFencingToken {
                expected: self.lease.fencing_token(),
                received: token,
            })
        }
    }
}
