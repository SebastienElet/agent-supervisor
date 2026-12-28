use std::{error::Error, fmt, num::NonZeroU64};

use agent_supervisor_domain::{
    HerdrId, Timestamp, ValidationError,
    lifecycle::{
        FencingToken, IdempotencyKey, IntentionKind, IntentionState, LifecycleError,
        ObservedCheckout, ObservedPullRequest, ObservedSession, ObservedTicket, WorkItemId,
        WorkItemLifecycle,
    },
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_LIFECYCLE_ITEMS: usize = 512;
pub const DEFAULT_MAX_OUTBOX_ENTRIES: usize = 256;
pub const DEFAULT_TERMINAL_RETENTION_SECS: u64 = 7 * 86_400;
pub const DEFAULT_OBSERVATION_STALE_BUDGET_SECS: u64 = 3_600;
pub const DEFAULT_INTENTION_LEASE_TTL_SECS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleRetentionPolicy {
    pub max_items: usize,
    pub max_outbox_entries: usize,
    pub terminal_retention_secs: u64,
    pub observation_stale_budget_secs: u64,
}

impl Default for LifecycleRetentionPolicy {
    fn default() -> Self {
        Self {
            max_items: DEFAULT_MAX_LIFECYCLE_ITEMS,
            max_outbox_entries: DEFAULT_MAX_OUTBOX_ENTRIES,
            terminal_retention_secs: DEFAULT_TERMINAL_RETENTION_SECS,
            observation_stale_budget_secs: DEFAULT_OBSERVATION_STALE_BUDGET_SECS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CompactionStats {
    pub items_evicted: usize,
    pub outbox_entries_evicted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedDimension<T> {
    pub value: T,
    pub observed_at: Timestamp,
}

impl<T> RetainedDimension<T> {
    #[must_use]
    pub const fn new(value: T, observed_at: Timestamp) -> Self {
        Self { value, observed_at }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetainedWorkItemObservations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<RetainedDimension<ObservedTicket>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<RetainedDimension<ObservedPullRequest>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<RetainedDimension<ObservedSession>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<RetainedDimension<ObservedCheckout>>,
}

impl RetainedWorkItemObservations {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ticket.is_none()
            && self.pull_request.is_none()
            && self.session.is_none()
            && self.checkout.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IntentionTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<HerdrId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
}

impl IntentionTarget {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.decision_id.is_none()
            && self.branch.is_none()
            && self.terminal_id.is_none()
            && self.pane_id.is_none()
    }

    pub fn merge_from(&mut self, update: Self) {
        if update.decision_id.is_some() {
            self.decision_id = update.decision_id;
        }
        if update.branch.is_some() {
            self.branch = update.branch;
        }
        if update.terminal_id.is_some() {
            self.terminal_id = update.terminal_id;
        }
        if update.pane_id.is_some() {
            self.pane_id = update.pane_id;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentionOutboxEntry {
    pub work_item_id: WorkItemId,
    pub idempotency_key: IdempotencyKey,
    pub kind: IntentionKind,
    pub fencing_token: FencingToken,
    pub state: IntentionState,
    #[serde(default, skip_serializing_if = "IntentionTarget::is_empty")]
    pub target: IntentionTarget,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleared: bool,
}

impl IntentionOutboxEntry {
    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        !self.cleared && !matches!(self.state, IntentionState::Confirmed { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleEntry {
    pub lifecycle: WorkItemLifecycle,
    pub updated_at: Timestamp,
    #[serde(default = "default_next_attempt")]
    pub next_attempt: NonZeroU64,
    #[serde(
        default,
        skip_serializing_if = "RetainedWorkItemObservations::is_empty"
    )]
    pub retained: RetainedWorkItemObservations,
}

const fn default_next_attempt() -> NonZeroU64 {
    NonZeroU64::MIN
}

impl LifecycleEntry {
    #[must_use]
    pub fn new(id: WorkItemId, updated_at: Timestamp) -> Self {
        Self {
            lifecycle: WorkItemLifecycle::new(id),
            updated_at,
            next_attempt: NonZeroU64::MIN,
            retained: RetainedWorkItemObservations::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleStoreError {
    NotFound { id: WorkItemId },
    Lifecycle(LifecycleError),
    Validation(ValidationError),
    AttemptOverflow { id: WorkItemId },
}

impl fmt::Display for LifecycleStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { id } => write!(f, "work item lifecycle `{id}` not found"),
            Self::Lifecycle(err) => err.fmt(f),
            Self::Validation(err) => err.fmt(f),
            Self::AttemptOverflow { id } => {
                write!(f, "attempt counter overflow for work item `{id}`")
            }
        }
    }
}

impl Error for LifecycleStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Lifecycle(err) => Some(err),
            Self::Validation(err) => Some(err),
            Self::NotFound { .. } | Self::AttemptOverflow { .. } => None,
        }
    }
}

impl From<LifecycleError> for LifecycleStoreError {
    fn from(value: LifecycleError) -> Self {
        Self::Lifecycle(value)
    }
}

impl From<ValidationError> for LifecycleStoreError {
    fn from(value: ValidationError) -> Self {
        Self::Validation(value)
    }
}
