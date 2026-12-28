use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    ActorId, CommitSha, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber, TicketState,
    Timestamp,
};

use super::identity::{WorkItemEpoch, WorkItemId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedPullRequest {
    key: PullRequestKey,
    epoch: WorkItemEpoch,
    head_sha: CommitSha,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_branch: Option<NonEmptyText>,
}

impl PublishedPullRequest {
    #[must_use]
    pub const fn new(
        key: PullRequestKey,
        epoch: WorkItemEpoch,
        head_sha: CommitSha,
        source_branch: Option<NonEmptyText>,
    ) -> Self {
        Self {
            key,
            epoch,
            head_sha,
            source_branch,
        }
    }

    #[must_use]
    pub fn for_work_item(
        work_item: &WorkItemId,
        number: PullRequestNumber,
        head_sha: CommitSha,
        source_branch: Option<NonEmptyText>,
    ) -> Self {
        let key = PullRequestKey::new(
            work_item.repository().forge(),
            work_item.repository().id().clone(),
            number,
        );
        Self::new(key, work_item.epoch(), head_sha, source_branch)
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
    pub const fn head_sha(&self) -> &CommitSha {
        &self.head_sha
    }

    #[must_use]
    pub const fn source_branch(&self) -> Option<&NonEmptyText> {
        self.source_branch.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum PullRequestLifecycle {
    None,
    Open {
        pr: PublishedPullRequest,
        is_draft: bool,
    },
    MergedInEpoch {
        pr: PublishedPullRequest,
        merged_at: Timestamp,
    },
    ClosedInEpoch {
        pr: PublishedPullRequest,
        closed_at: Timestamp,
    },
}

impl PullRequestLifecycle {
    #[must_use]
    pub const fn blocks_relaunch(&self) -> bool {
        match self {
            Self::None => false,
            Self::Open { .. } | Self::MergedInEpoch { .. } | Self::ClosedInEpoch { .. } => true,
        }
    }

    #[must_use]
    pub const fn is_ready_for_cleanup(&self) -> bool {
        match self {
            Self::None | Self::Open { is_draft: true, .. } => false,
            Self::Open {
                is_draft: false, ..
            }
            | Self::MergedInEpoch { .. }
            | Self::ClosedInEpoch { .. } => true,
        }
    }

    #[must_use]
    pub const fn published(&self) -> Option<&PublishedPullRequest> {
        match self {
            Self::None => None,
            Self::Open { pr, .. }
            | Self::MergedInEpoch { pr, .. }
            | Self::ClosedInEpoch { pr, .. } => Some(pr),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EscalationReason {
    StaleWorktreeCheckout {
        expected_head: CommitSha,
        local_head: CommitSha,
    },
    WorktreeBranchConflict {
        expected_branch: NonEmptyText,
        actual_branch: NonEmptyText,
    },
    UnpublishedWorkConflict {
        branch: NonEmptyText,
    },
    IncompatibleSessionProfile {
        detail: NonEmptyText,
    },
    AgentBlocked {
        terminal_id: HerdrId,
    },
    PolicyRequired {
        detail: NonEmptyText,
    },
    ExecutionFailure {
        detail: NonEmptyText,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EscalationQuestion {
    ConfirmWorktreeReset {
        expected_head: CommitSha,
        local_head: CommitSha,
    },
    ResolveBranchConflict {
        expected_branch: NonEmptyText,
        actual_branch: NonEmptyText,
    },
    PreserveOrDiscardUnpublishedWork {
        branch: NonEmptyText,
    },
    UnblockAgent {
        terminal_id: HerdrId,
    },
    Custom(NonEmptyText),
}

impl fmt::Display for EscalationQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfirmWorktreeReset {
                expected_head,
                local_head,
            } => write!(
                f,
                "local worktree head {local_head} differs from expected {expected_head}; confirm reset or sync"
            ),
            Self::ResolveBranchConflict {
                expected_branch,
                actual_branch,
            } => write!(
                f,
                "worktree is on branch {actual_branch} instead of {expected_branch}; resolve branch conflict"
            ),
            Self::PreserveOrDiscardUnpublishedWork { branch } => write!(
                f,
                "worktree on branch {branch} contains unpublished work; confirm whether to keep or discard"
            ),
            Self::UnblockAgent { terminal_id } => {
                write!(
                    f,
                    "agent session {terminal_id} is blocked; provide guidance"
                )
            }
            Self::Custom(text) => f.write_str(text.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum HumanEscalation {
    None,
    AwaitingHuman {
        reason: EscalationReason,
        question: EscalationQuestion,
        raised_at: Timestamp,
    },
}

impl HumanEscalation {
    #[must_use]
    pub const fn is_awaiting_human(&self) -> bool {
        match self {
            Self::None => false,
            Self::AwaitingHuman { .. } => true,
        }
    }

    #[must_use]
    pub const fn reason(&self) -> Option<&EscalationReason> {
        match self {
            Self::None => None,
            Self::AwaitingHuman { reason, .. } => Some(reason),
        }
    }

    #[must_use]
    pub const fn question(&self) -> Option<&EscalationQuestion> {
        match self {
            Self::None => None,
            Self::AwaitingHuman { question, .. } => Some(question),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObsolescenceProof {
    TicketClosedInTracker { state: TicketState },
    PullRequestMergedInEpoch { pr: PullRequestKey },
    WorkItemEpochSuperseded { new_epoch: WorkItemEpoch },
    ConditionCleared { detail: NonEmptyText },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EscalationResolution {
    ExplicitHumanAnswer {
        actor: ActorId,
        resolved_at: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<NonEmptyText>,
    },
    ProvenObsolete {
        proof: ObsolescenceProof,
        verified_at: Timestamp,
    },
}
