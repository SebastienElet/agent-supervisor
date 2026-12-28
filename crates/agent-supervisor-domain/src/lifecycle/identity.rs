use std::{fmt, num::NonZeroU64};

use serde::{Deserialize, Serialize};

use crate::{ExternalId, Forge, PullRequestKey, RepositoryId, Tracker, ValidationError};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    forge: Forge,
    id: RepositoryId,
}

impl Repository {
    #[must_use]
    pub const fn new(forge: Forge, id: RepositoryId) -> Self {
        Self { forge, id }
    }

    #[must_use]
    pub const fn forge(&self) -> Forge {
        self.forge
    }

    #[must_use]
    pub const fn id(&self) -> &RepositoryId {
        &self.id
    }

    #[must_use]
    pub fn matches_pull_request_key(&self, key: &PullRequestKey) -> bool {
        key.forge() == self.forge && key.repository() == &self.id
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.forge, self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TicketIdentity {
    tracker: Tracker,
    id: ExternalId,
}

impl TicketIdentity {
    #[must_use]
    pub const fn new(tracker: Tracker, id: ExternalId) -> Self {
        Self { tracker, id }
    }

    #[must_use]
    pub const fn tracker(&self) -> Tracker {
        self.tracker
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }
}

impl fmt::Display for TicketIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.tracker, self.id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkItemEpoch(NonZeroU64);

impl WorkItemEpoch {
    pub const INITIAL: Self = Self(NonZeroU64::MIN);

    /// Creates a work-item epoch from a strictly positive integer.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `value` is `0`.
    pub fn new(value: u64) -> Result<Self, ValidationError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(ValidationError::InvalidField {
                field: "epoch",
                reason: "must be >= 1",
            })
    }

    #[must_use]
    pub const fn initial() -> Self {
        Self::INITIAL
    }

    /// Advances to the next work-item epoch when a ticket is reopened.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the epoch counter would overflow `u64::MAX`.
    pub fn next(self) -> Result<Self, ValidationError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(ValidationError::InvalidField {
                field: "epoch",
                reason: "epoch overflow",
            })
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl Default for WorkItemEpoch {
    fn default() -> Self {
        Self::INITIAL
    }
}

impl fmt::Display for WorkItemEpoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItemId {
    repository: Repository,
    ticket: TicketIdentity,
    epoch: WorkItemEpoch,
}

impl WorkItemId {
    #[must_use]
    pub const fn new(repository: Repository, ticket: TicketIdentity, epoch: WorkItemEpoch) -> Self {
        Self {
            repository,
            ticket,
            epoch,
        }
    }

    #[must_use]
    pub const fn repository(&self) -> &Repository {
        &self.repository
    }

    #[must_use]
    pub const fn ticket(&self) -> &TicketIdentity {
        &self.ticket
    }

    #[must_use]
    pub const fn epoch(&self) -> WorkItemEpoch {
        self.epoch
    }

    /// Derives the next epoch identity for the same exact repository and ticket.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the epoch counter overflows.
    pub fn next_epoch(&self) -> Result<Self, ValidationError> {
        Ok(Self {
            repository: self.repository.clone(),
            ticket: self.ticket.clone(),
            epoch: self.epoch.next()?,
        })
    }

    #[must_use]
    pub fn same_ticket_in_repo(&self, other: &Self) -> bool {
        self.repository == other.repository && self.ticket == other.ticket
    }

    #[must_use]
    pub fn belongs_to_repository(&self, repository: &Repository) -> bool {
        &self.repository == repository
    }
}

impl fmt::Display for WorkItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}::{}@epoch/{}",
            self.repository, self.ticket, self.epoch
        )
    }
}
