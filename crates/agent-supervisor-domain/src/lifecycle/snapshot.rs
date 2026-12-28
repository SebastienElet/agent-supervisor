use serde::{Deserialize, Serialize};

use crate::{
    AgentStatus, CommitSha, HerdrId, NonEmptyText, PullRequestKey, SessionId, TicketState,
    Timestamp,
};

use super::{
    dimensions::{PublishedPullRequest, PullRequestLifecycle},
    identity::WorkItemEpoch,
    observation::Observation,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedTicket {
    pub state: TicketState,
    pub assigned_to_supervisor: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservedPullRequestState {
    Open {
        is_draft: bool,
        head_sha: CommitSha,
    },
    Merged {
        head_sha: CommitSha,
        merged_at: Timestamp,
    },
    Closed {
        head_sha: CommitSha,
        closed_at: Timestamp,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpochPullRequest {
    key: PullRequestKey,
    epoch: WorkItemEpoch,
    state: ObservedPullRequestState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_branch: Option<NonEmptyText>,
}

impl EpochPullRequest {
    #[must_use]
    pub const fn new(
        key: PullRequestKey,
        epoch: WorkItemEpoch,
        state: ObservedPullRequestState,
        source_branch: Option<NonEmptyText>,
    ) -> Self {
        Self {
            key,
            epoch,
            state,
            source_branch,
        }
    }

    #[must_use]
    pub const fn key(&self) -> &PullRequestKey {
        &self.key
    }

    #[must_use]
    pub const fn epoch(&self) -> WorkItemEpoch {
        self.epoch
    }

    #[must_use]
    pub const fn state(&self) -> &ObservedPullRequestState {
        &self.state
    }

    #[must_use]
    pub const fn source_branch(&self) -> Option<&NonEmptyText> {
        self.source_branch.as_ref()
    }

    #[must_use]
    pub fn to_lifecycle(&self) -> PullRequestLifecycle {
        match &self.state {
            ObservedPullRequestState::Open { is_draft, head_sha } => PullRequestLifecycle::Open {
                pr: PublishedPullRequest::new(
                    self.key.clone(),
                    self.epoch,
                    head_sha.clone(),
                    self.source_branch.clone(),
                ),
                is_draft: *is_draft,
            },
            ObservedPullRequestState::Merged {
                head_sha,
                merged_at,
            } => PullRequestLifecycle::MergedInEpoch {
                pr: PublishedPullRequest::new(
                    self.key.clone(),
                    self.epoch,
                    head_sha.clone(),
                    self.source_branch.clone(),
                ),
                merged_at: merged_at.clone(),
            },
            ObservedPullRequestState::Closed {
                head_sha,
                closed_at,
            } => PullRequestLifecycle::ClosedInEpoch {
                pr: PublishedPullRequest::new(
                    self.key.clone(),
                    self.epoch,
                    head_sha.clone(),
                    self.source_branch.clone(),
                ),
                closed_at: closed_at.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservedPullRequest {
    None,
    Present(EpochPullRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservedSession {
    Absent,
    Live {
        terminal_id: HerdrId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        status: AgentStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completion_seq: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservedCheckout {
    Absent,
    CleanOnExpectedBranch {
        branch: NonEmptyText,
        head_sha: CommitSha,
    },
    DirtyUnpublishedWork {
        branch: NonEmptyText,
    },
    StaleHead {
        branch: NonEmptyText,
        expected_head: CommitSha,
        local_head: CommitSha,
    },
    BranchConflict {
        expected_branch: NonEmptyText,
        actual_branch: NonEmptyText,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItemObservations {
    pub ticket: Observation<ObservedTicket>,
    pub pull_request: Observation<ObservedPullRequest>,
    pub session: Observation<ObservedSession>,
    pub checkout: Observation<ObservedCheckout>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileContext {
    pub now: Timestamp,
    pub has_capacity: bool,
    pub completion_confirm_secs: u64,
}
