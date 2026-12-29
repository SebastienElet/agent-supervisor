use super::{
    ActorId, EventId, ExternalId, NonEmptyText, PullRequestKey, TaskState, ThreadStatus, Timestamp,
    ValidationError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawComment")]
pub struct Comment {
    id: ExternalId,
    author: ActorId,
    created_at: Timestamp,
    updated_at: Timestamp,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawComment {
    id: ExternalId,
    author: ActorId,
    created_at: Timestamp,
    updated_at: Timestamp,
}

impl Comment {
    /// Creates a validated comment record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `updated_at` precedes `created_at`.
    pub fn new(
        id: ExternalId,
        author: ActorId,
        created_at: Timestamp,
        updated_at: Timestamp,
    ) -> Result<Self, ValidationError> {
        if updated_at.instant() < created_at.instant() {
            return Err(ValidationError::InvalidCombination {
                reason: "comment updated_at must be >= created_at",
            });
        }
        Ok(Self {
            id,
            author,
            created_at,
            updated_at,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn author(&self) -> &ActorId {
        &self.author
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
    pub(super) fn pr_event_id(&self, pr: &PullRequestKey) -> EventId {
        EventId::Comment {
            pr: pr.clone(),
            comment_id: self.id.clone(),
        }
    }
}

impl TryFrom<RawComment> for Comment {
    type Error = ValidationError;

    fn try_from(raw: RawComment) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.author, raw.created_at, raw.updated_at)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawCommentThread")]
pub struct CommentThread {
    id: ExternalId,
    status: ThreadStatus,
    is_outdated: bool,
    comments: Vec<Comment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommentThread {
    id: ExternalId,
    status: ThreadStatus,
    is_outdated: bool,
    comments: Vec<Comment>,
}

impl CommentThread {
    /// Creates a validated comment thread.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `comments` is empty or contains duplicate comment IDs.
    pub fn new(
        id: ExternalId,
        status: ThreadStatus,
        is_outdated: bool,
        comments: Vec<Comment>,
    ) -> Result<Self, ValidationError> {
        if comments.is_empty() {
            return Err(ValidationError::InvalidCombination {
                reason: "comment thread must contain at least one comment",
            });
        }
        let mut seen = BTreeSet::new();
        for comment in &comments {
            if !seen.insert(comment.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "comment",
                    id: comment.id().to_string(),
                });
            }
        }
        Ok(Self {
            id,
            status,
            is_outdated,
            comments,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn status(&self) -> ThreadStatus {
        self.status
    }

    #[must_use]
    pub const fn is_outdated(&self) -> bool {
        self.is_outdated
    }

    #[must_use]
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }
}

impl TryFrom<RawCommentThread> for CommentThread {
    type Error = ValidationError;

    fn try_from(raw: RawCommentThread) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.status, raw.is_outdated, raw.comments)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequestTask {
    id: ExternalId,
    state: TaskState,
    description: NonEmptyText,
    updated_at: Option<Timestamp>,
}

impl PullRequestTask {
    #[must_use]
    pub const fn new(
        id: ExternalId,
        state: TaskState,
        description: NonEmptyText,
        updated_at: Option<Timestamp>,
    ) -> Self {
        Self {
            id,
            state,
            description,
            updated_at,
        }
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn state(&self) -> TaskState {
        self.state
    }

    #[must_use]
    pub const fn description(&self) -> &NonEmptyText {
        &self.description
    }

    #[must_use]
    pub const fn updated_at(&self) -> Option<&Timestamp> {
        self.updated_at.as_ref()
    }

    #[must_use]
    pub fn event_id(&self, pr: &PullRequestKey) -> EventId {
        EventId::Task {
            pr: pr.clone(),
            task_id: self.id.clone(),
            state: self.state,
        }
    }
}
