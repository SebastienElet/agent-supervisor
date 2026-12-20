use std::{collections::BTreeSet, fmt, num::NonZeroU32, str::FromStr};

use serde::{Deserialize, Serialize};

use super::{
    ActorId, CommitSha, CoordinatorId, EventId, ExternalId, Forge, NonEmptyText, PullRequestKey,
    PullRequestNumber, RepositoryId, TicketKey, TicketState, Timestamp, Tracker, ValidationError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiStatus {
    Queued,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiConclusion {
    Success,
    Failure,
    Cancelled,
    TimedOut,
    Neutral,
    Skipped,
    ActionRequired,
    Stale,
}

impl CiConclusion {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Neutral => "neutral",
            Self::Skipped => "skipped",
            Self::ActionRequired => "action_required",
            Self::Stale => "stale",
        }
    }
}

impl fmt::Display for CiConclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CiConclusion {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "success" => Ok(Self::Success),
            "failure" => Ok(Self::Failure),
            "cancelled" => Ok(Self::Cancelled),
            "timed_out" => Ok(Self::TimedOut),
            "neutral" => Ok(Self::Neutral),
            "skipped" => Ok(Self::Skipped),
            "action_required" => Ok(Self::ActionRequired),
            "stale" => Ok(Self::Stale),
            _ => Err(ValidationError::InvalidField {
                field: "conclusion",
                reason: "unknown CI conclusion",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

impl ReviewDecision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Commented => "commented",
            Self::Dismissed => "dismissed",
            Self::Pending => "pending",
        }
    }
}

impl fmt::Display for ReviewDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReviewDecision {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "approved" => Ok(Self::Approved),
            "changes_requested" => Ok(Self::ChangesRequested),
            "commented" => Ok(Self::Commented),
            "dismissed" => Ok(Self::Dismissed),
            "pending" => Ok(Self::Pending),
            _ => Err(ValidationError::InvalidField {
                field: "decision",
                reason: "unknown review decision",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Unresolved,
    Resolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Open,
    Resolved,
}

impl TaskState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskState {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "open" => Ok(Self::Open),
            "resolved" => Ok(Self::Resolved),
            _ => Err(ValidationError::InvalidField {
                field: "state",
                reason: "unknown task state",
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawCiRun")]
pub struct CiRun {
    id: ExternalId,
    name: NonEmptyText,
    attempt: NonZeroU32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<Timestamp>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCiRun {
    id: ExternalId,
    name: NonEmptyText,
    attempt: NonZeroU32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<Timestamp>,
}

impl CiRun {
    /// Creates a validated CI execution record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `attempt` is `0` or `status` and `conclusion` conflict.
    pub fn new(
        id: ExternalId,
        name: NonEmptyText,
        attempt: u32,
        status: CiStatus,
        conclusion: Option<CiConclusion>,
        updated_at: Option<Timestamp>,
    ) -> Result<Self, ValidationError> {
        let attempt = NonZeroU32::new(attempt).ok_or(ValidationError::InvalidField {
            field: "attempt",
            reason: "must be >= 1",
        })?;
        match (status, conclusion) {
            (CiStatus::Completed, None) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "completed CI run must have a conclusion",
                });
            }
            (CiStatus::Queued | CiStatus::InProgress, Some(_)) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "queued or in_progress CI run must not have a conclusion",
                });
            }
            (CiStatus::Completed, Some(_)) | (CiStatus::Queued | CiStatus::InProgress, None) => {}
        }
        Ok(Self {
            id,
            name,
            attempt,
            status,
            conclusion,
            updated_at,
        })
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn name(&self) -> &NonEmptyText {
        &self.name
    }

    #[must_use]
    pub const fn attempt(&self) -> NonZeroU32 {
        self.attempt
    }

    #[must_use]
    pub const fn status(&self) -> CiStatus {
        self.status
    }

    #[must_use]
    pub const fn conclusion(&self) -> Option<CiConclusion> {
        self.conclusion
    }

    #[must_use]
    pub const fn updated_at(&self) -> Option<&Timestamp> {
        self.updated_at.as_ref()
    }

    #[must_use]
    pub fn event_id(&self, pr: &PullRequestKey) -> Option<EventId> {
        self.conclusion.map(|conclusion| EventId::CiRun {
            pr: pr.clone(),
            ci_id: self.id.clone(),
            attempt: self.attempt,
            conclusion,
        })
    }
}

impl TryFrom<RawCiRun> for CiRun {
    type Error = ValidationError;

    fn try_from(raw: RawCiRun) -> Result<Self, Self::Error> {
        Self::new(
            raw.id,
            raw.name,
            raw.attempt.get(),
            raw.status,
            raw.conclusion,
            raw.updated_at,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawReview")]
pub struct Review {
    id: ExternalId,
    author: ActorId,
    decision: ReviewDecision,
    submitted_at: Option<Timestamp>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReview {
    id: ExternalId,
    author: ActorId,
    decision: ReviewDecision,
    submitted_at: Option<Timestamp>,
}

impl Review {
    /// Creates a validated review record.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `decision` and `submitted_at` are inconsistent.
    pub fn new(
        id: ExternalId,
        author: ActorId,
        decision: ReviewDecision,
        submitted_at: Option<Timestamp>,
    ) -> Result<Self, ValidationError> {
        match (decision, &submitted_at) {
            (ReviewDecision::Pending, Some(_)) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "pending review must not have submitted_at",
                });
            }
            (
                ReviewDecision::Approved
                | ReviewDecision::ChangesRequested
                | ReviewDecision::Commented
                | ReviewDecision::Dismissed,
                None,
            ) => {
                return Err(ValidationError::InvalidCombination {
                    reason: "submitted review must have submitted_at",
                });
            }
            (ReviewDecision::Pending, None)
            | (
                ReviewDecision::Approved
                | ReviewDecision::ChangesRequested
                | ReviewDecision::Commented
                | ReviewDecision::Dismissed,
                Some(_),
            ) => {}
        }
        Ok(Self {
            id,
            author,
            decision,
            submitted_at,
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
    pub const fn decision(&self) -> ReviewDecision {
        self.decision
    }

    #[must_use]
    pub const fn submitted_at(&self) -> Option<&Timestamp> {
        self.submitted_at.as_ref()
    }

    #[must_use]
    pub fn event_id(&self, pr: &PullRequestKey) -> EventId {
        EventId::Review {
            pr: pr.clone(),
            review_id: self.id.clone(),
            decision: self.decision,
        }
    }
}

impl TryFrom<RawReview> for Review {
    type Error = ValidationError;

    fn try_from(raw: RawReview) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.author, raw.decision, raw.submitted_at)
    }
}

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
    pub fn pr_event_id(&self, pr: &PullRequestKey) -> EventId {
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequestInput {
    pub forge: Forge,
    pub repository: RepositoryId,
    pub number: PullRequestNumber,
    pub title: NonEmptyText,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_sha: CommitSha,
    pub author: ActorId,
    pub updated_at: Timestamp,
    pub ci_runs: Vec<CiRun>,
    pub reviews: Vec<Review>,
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
    state: PullRequestState,
    is_draft: bool,
    head_sha: CommitSha,
    author: ActorId,
    updated_at: Timestamp,
    ci_runs: Vec<CiRun>,
    reviews: Vec<Review>,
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
        for comment in &input.comments {
            if !seen_comments.insert(comment.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "comment",
                    id: comment.id().to_string(),
                });
            }
        }
        for thread in &input.threads {
            if !seen_threads.insert(thread.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "comment_thread",
                    id: thread.id().to_string(),
                });
            }
            for comment in thread.comments() {
                if !seen_comments.insert(comment.id()) {
                    return Err(ValidationError::DuplicateIdentifier {
                        kind: "comment",
                        id: comment.id().to_string(),
                    });
                }
            }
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

        Ok(Self {
            forge: input.forge,
            repository: input.repository,
            number: input.number,
            title: input.title,
            state: input.state,
            is_draft: input.is_draft,
            head_sha: input.head_sha,
            author: input.author,
            updated_at: input.updated_at,
            ci_runs: input.ci_runs,
            reviews: input.reviews,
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TicketInput {
    #[serde(default)]
    pub scheduling: crate::plan::SchedulingMetadata,
    pub tracker: Tracker,
    pub id: ExternalId,
    pub key: TicketKey,
    pub title: NonEmptyText,
    pub state: TicketState,
    pub updated_at: Timestamp,
    pub coordinator: Option<CoordinatorId>,
    #[serde(default)]
    pub has_open_pull_request: bool,
    pub comments: Vec<Comment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TicketInput")]
pub struct Ticket {
    scheduling: crate::plan::SchedulingMetadata,
    tracker: Tracker,
    id: ExternalId,
    key: TicketKey,
    title: NonEmptyText,
    state: TicketState,
    updated_at: Timestamp,
    coordinator: Option<CoordinatorId>,
    has_open_pull_request: bool,
    comments: Vec<Comment>,
}

impl Ticket {
    #[must_use]
    pub const fn scheduling(&self) -> &crate::plan::SchedulingMetadata {
        &self.scheduling
    }

    /// Creates a validated ticket snapshot.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if comment IDs collide.
    pub fn new(input: TicketInput) -> Result<Self, ValidationError> {
        let mut seen_comments = BTreeSet::new();
        for comment in &input.comments {
            if !seen_comments.insert(comment.id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "comment",
                    id: comment.id().to_string(),
                });
            }
        }
        Ok(Self {
            scheduling: input.scheduling,
            tracker: input.tracker,
            id: input.id,
            key: input.key,
            title: input.title,
            state: input.state,
            updated_at: input.updated_at,
            coordinator: input.coordinator,
            has_open_pull_request: input.has_open_pull_request,
            comments: input.comments,
        })
    }

    #[must_use]
    pub const fn tracker(&self) -> Tracker {
        self.tracker
    }

    #[must_use]
    pub const fn has_open_pull_request(&self) -> bool {
        self.has_open_pull_request
    }

    #[must_use]
    pub const fn id(&self) -> &ExternalId {
        &self.id
    }

    #[must_use]
    pub const fn key(&self) -> &TicketKey {
        &self.key
    }

    #[must_use]
    pub const fn title(&self) -> &NonEmptyText {
        &self.title
    }

    #[must_use]
    pub const fn state(&self) -> &TicketState {
        &self.state
    }

    #[must_use]
    pub const fn updated_at(&self) -> &Timestamp {
        &self.updated_at
    }

    #[must_use]
    pub const fn coordinator(&self) -> Option<&CoordinatorId> {
        self.coordinator.as_ref()
    }

    #[must_use]
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    #[must_use]
    pub fn event_ids(&self) -> Vec<EventId> {
        let mut events = vec![self.event_id()];
        events.extend(self.comments.iter().map(|comment| EventId::TicketComment {
            tracker: self.tracker,
            ticket_id: self.id.clone(),
            comment_id: comment.id().clone(),
        }));
        events
    }

    #[must_use]
    pub fn event_id(&self) -> EventId {
        EventId::Ticket {
            tracker: self.tracker,
            ticket_id: self.id.clone(),
            state: self.state.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

impl TryFrom<TicketInput> for Ticket {
    type Error = ValidationError;

    fn try_from(input: TicketInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
