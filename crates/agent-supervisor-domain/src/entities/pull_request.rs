use super::{
    ActorId, CiRun, Comment, CommentThread, CommitSha, EventId, Forge, NonEmptyText,
    PullRequestKey, PullRequestNumber, PullRequestState, PullRequestTask, RepositoryId, Review,
    Timestamp, ValidationError, collect_unique_comment_ids,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewerAssignment {
    pub aliases: Vec<ActorId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<ActorId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequestInput {
    pub forge: Forge,
    pub repository: RepositoryId,
    pub number: PullRequestNumber,
    pub title: NonEmptyText,
    #[serde(default)]
    pub source_branch: Option<NonEmptyText>,
    #[serde(default)]
    pub destination_branch: Option<NonEmptyText>,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_sha: CommitSha,
    #[serde(default)]
    pub merge_commit_sha: Option<CommitSha>,
    pub author: ActorId,
    pub updated_at: Timestamp,
    pub ci_runs: Vec<CiRun>,
    pub reviews: Vec<Review>,
    #[serde(default)]
    pub requested_reviewers: Option<Vec<ActorId>>,
    #[serde(default)]
    pub reviewer_assignments: Option<Vec<ReviewerAssignment>>,
    #[serde(default)]
    pub review_viewer: Option<ActorId>,
    pub comments: Vec<Comment>,
    pub threads: Vec<CommentThread>,
    pub tasks: Vec<PullRequestTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PullRequestInput")]
pub struct PullRequest {
    forge: Forge,
    repository: RepositoryId,
    number: PullRequestNumber,
    title: NonEmptyText,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_branch: Option<NonEmptyText>,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination_branch: Option<NonEmptyText>,
    state: PullRequestState,
    is_draft: bool,
    head_sha: CommitSha,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_commit_sha: Option<CommitSha>,
    author: ActorId,
    updated_at: Timestamp,
    ci_runs: Vec<CiRun>,
    reviews: Vec<Review>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_reviewers: Option<Vec<ActorId>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer_assignments: Option<Vec<ReviewerAssignment>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_viewer: Option<ActorId>,
    comments: Vec<Comment>,
    threads: Vec<CommentThread>,
    tasks: Vec<PullRequestTask>,
}

impl PullRequest {
    /// Creates a validated pull request / merge request snapshot.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if a merged PR is marked draft or if nested IDs collide.
    pub fn new(input: PullRequestInput) -> Result<Self, ValidationError> {
        if input.state == PullRequestState::Merged && input.is_draft {
            return Err(ValidationError::InvalidCombination {
                reason: "merged pull request cannot be draft",
            });
        }
        if input.state != PullRequestState::Merged && input.merge_commit_sha.is_some() {
            return Err(ValidationError::InvalidCombination {
                reason: "only merged pull requests can carry a merge commit",
            });
        }

        let mut seen_ci = BTreeSet::new();
        for run in &input.ci_runs {
            let key = (run.id(), run.attempt());
            if !seen_ci.insert(key) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "ci_run",
                    id: format!("{}:attempt={}", run.id(), run.attempt()),
                });
            }
        }

        let mut seen_reviews = BTreeSet::new();
        for review in &input.reviews {
            if !seen_reviews.insert(review.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "review",
                    id: review.id().to_string(),
                });
            }
        }

        let mut seen_threads = BTreeSet::new();
        let mut seen_comments = BTreeSet::new();
        collect_unique_comment_ids(&mut seen_comments, &input.comments)?;
        for thread in &input.threads {
            if !seen_threads.insert(thread.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "comment_thread",
                    id: thread.id().to_string(),
                });
            }
            collect_unique_comment_ids(&mut seen_comments, thread.comments())?;
        }

        let mut seen_tasks = BTreeSet::new();
        for task in &input.tasks {
            if !seen_tasks.insert(task.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "task",
                    id: task.id().to_string(),
                });
            }
        }

        if let Some(assignments) = &input.reviewer_assignments
            && assignments.iter().any(|entry| entry.aliases.is_empty())
        {
            return Err(ValidationError::InvalidField {
                field: "reviewer_assignments",
                reason: "reviewer assignment must include at least one identifier alias",
            });
        }

        Ok(Self {
            forge: input.forge,
            repository: input.repository,
            number: input.number,
            title: input.title,
            source_branch: input.source_branch,
            destination_branch: input.destination_branch,
            state: input.state,
            is_draft: input.is_draft,
            head_sha: input.head_sha,
            merge_commit_sha: input.merge_commit_sha,
            author: input.author,
            updated_at: input.updated_at,
            ci_runs: input.ci_runs,
            reviews: input.reviews,
            requested_reviewers: input.requested_reviewers,
            reviewer_assignments: input.reviewer_assignments,
            review_viewer: input.review_viewer,
            comments: input.comments,
            threads: input.threads,
            tasks: input.tasks,
        })
    }

    #[must_use]
    pub const fn forge(&self) -> Forge {
        self.forge
    }

    #[must_use]
    pub const fn repository(&self) -> &RepositoryId {
        &self.repository
    }

    #[must_use]
    pub const fn number(&self) -> PullRequestNumber {
        self.number
    }

    #[must_use]
    pub fn key(&self) -> PullRequestKey {
        PullRequestKey::new(self.forge, self.repository.clone(), self.number)
    }

    #[must_use]
    pub const fn source_branch(&self) -> Option<&NonEmptyText> {
        self.source_branch.as_ref()
    }

    #[must_use]
    pub const fn destination_branch(&self) -> Option<&NonEmptyText> {
        self.destination_branch.as_ref()
    }

    #[must_use]
    pub const fn title(&self) -> &NonEmptyText {
        &self.title
    }

    #[must_use]
    pub const fn state(&self) -> PullRequestState {
        self.state
    }

    #[must_use]
    pub const fn is_draft(&self) -> bool {
        self.is_draft
    }

    #[must_use]
    pub const fn head_sha(&self) -> &CommitSha {
        &self.head_sha
    }

    #[must_use]
    pub const fn merge_commit_sha(&self) -> Option<&CommitSha> {
        self.merge_commit_sha.as_ref()
    }

    #[must_use]
    pub const fn author(&self) -> &ActorId {
        &self.author
    }

    #[must_use]
    pub const fn updated_at(&self) -> &Timestamp {
        &self.updated_at
    }

    #[must_use]
    pub fn ci_runs(&self) -> &[CiRun] {
        &self.ci_runs
    }

    #[must_use]
    pub const fn review_viewer(&self) -> Option<&ActorId> {
        self.review_viewer.as_ref()
    }

    #[must_use]
    pub fn requested_reviewers(&self) -> Option<&[ActorId]> {
        self.requested_reviewers.as_deref()
    }

    #[must_use]
    pub fn reviewer_assignments(&self) -> Option<&[ReviewerAssignment]> {
        self.reviewer_assignments.as_deref()
    }

    #[must_use]
    pub fn reviews(&self) -> &[Review] {
        &self.reviews
    }

    #[must_use]
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    #[must_use]
    pub fn threads(&self) -> &[CommentThread] {
        &self.threads
    }

    #[must_use]
    pub fn tasks(&self) -> &[PullRequestTask] {
        &self.tasks
    }

    #[must_use]
    pub fn head_event_id(&self) -> EventId {
        EventId::PullRequestHead {
            pr: self.key(),
            head_sha: self.head_sha.clone(),
        }
    }

    #[must_use]
    pub fn event_ids(&self) -> Vec<EventId> {
        let key = self.key();
        let mut ids = Vec::new();
        ids.push(EventId::PullRequestHead {
            pr: key.clone(),
            head_sha: self.head_sha.clone(),
        });
        for run in &self.ci_runs {
            if let Some(event_id) = run.event_id(&key) {
                ids.push(event_id);
            }
        }
        for review in &self.reviews {
            ids.push(review.event_id(&key));
        }
        for comment in &self.comments {
            ids.push(comment.pr_event_id(&key));
        }
        for thread in &self.threads {
            for comment in thread.comments() {
                ids.push(comment.pr_event_id(&key));
            }
        }
        for task in &self.tasks {
            ids.push(task.event_id(&key));
        }
        ids
    }
}

impl TryFrom<PullRequestInput> for PullRequest {
    type Error = ValidationError;

    fn try_from(input: PullRequestInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
