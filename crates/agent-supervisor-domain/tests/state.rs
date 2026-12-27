use std::{error::Error, num::NonZeroU32};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption,
    CiConclusion, CiRun, CiStatus, Comment, CommentThread, CommitSha, ConsumptionUnit,
    CoordinatorId, ErrorCode, EventId, ExternalId, Forge, HerdrId, NonEmptyText, PartialError,
    PartialErrorScope, PullRequest, PullRequestInput, PullRequestKey, PullRequestNumber,
    PullRequestState, PullRequestTask, RepositoryId, Review, ReviewDecision, SCHEMA_VERSION,
    TaskState, ThreadStatus, Ticket, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
    ValidationError,
};
use serde_json::{Value, json};

const SHA1: &str = "4ab8c7c0123456789abcdef0123456789abcdef0";
const SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn assert_json_rejected(payload: Value, expected_substring: &str) -> Result<(), Box<dyn Error>> {
    match serde_json::from_value::<AdapterResult>(payload) {
        Ok(valid) => Err(format!(
            "expected rejection containing `{expected_substring}`, got valid result: {valid:?}"
        )
        .into()),
        Err(err) => {
            let msg = err.to_string();
            assert!(
                msg.contains(expected_substring),
                "expected error containing `{expected_substring}`, got `{msg}`"
            );
            Ok(())
        }
    }
}

fn sample_github_pr_json(number: u64) -> Value {
    json!({
        "forge": "github",
        "repository": "SebastienElet/agent-supervisor",
        "number": number,
        "title": "feat(state): normalized state format",
        "state": "open",
        "is_draft": false,
        "head_sha": SHA1,
        "author": "SebastienElet",
        "updated_at": "2026-12-15T14:00:00Z",
        "ci_runs": [
            {
                "id": "1001",
                "name": "ci",
                "attempt": 2,
                "status": "completed",
                "conclusion": "failure",
                "updated_at": "2026-12-15T13:59:00Z"
            },
            {
                "id": "1002",
                "name": "rust",
                "attempt": 1,
                "status": "in_progress",
                "conclusion": null,
                "updated_at": null
            }
        ],
        "reviews": [
            {
                "id": "PRR_42",
                "author": "reviewer",
                "decision": "changes_requested",
                "submitted_at": "2026-12-15T13:55:00Z"
            }
        ],
        "comments": [
            {
                "id": "IC_10",
                "author": "dependabot[bot]",
                "created_at": "2026-12-15T13:50:00Z",
                "updated_at": "2026-12-15T13:50:00Z"
            }
        ],
        "threads": [
            {
                "id": "PRRT_7",
                "status": "unresolved",
                "is_outdated": false,
                "comments": [
                    {
                        "id": "PRRC_11",
                        "author": "reviewer",
                        "created_at": "2026-12-15T13:54:00Z",
                        "updated_at": "2026-12-15T13:55:00Z"
                    }
                ]
            }
        ],
        "tasks": [
            {
                "id": "task-1",
                "state": "open",
                "description": "Reject invalid objects without silent repair",
                "updated_at": "2026-12-15T13:56:00Z"
            }
        ]
    })
}

fn sample_github_adapter_result_json() -> Value {
    json!({
        "schema_version": 1,
        "adapter": "github",
        "collected_at": "2026-12-15T14:00:00Z",
        "api_consumption": {
            "unit": "points",
            "consumed": 28,
            "remaining": 4972,
            "limit": 5000,
            "reset_at": "2026-12-15T15:00:00Z"
        },
        "pull_requests": [sample_github_pr_json(3)],
        "tickets": [
            {
                "tracker": "github_issues",
                "id": "I_kwDO3",
                "key": "SebastienElet/agent-supervisor#3",
                "title": "feat(state): normalized state format",
                "state": "open",
                "updated_at": "2026-12-15T14:00:00Z",
                "coordinator": null,
                "comments": [
                    {
                        "id": "IC_99",
                        "author": "SebastienElet",
                        "created_at": "2026-12-15T12:00:00Z",
                        "updated_at": "2026-12-15T12:00:00.000Z"
                    }
                ]
            }
        ],
        "partial_errors": []
    })
}

fn base_pr_input() -> Result<PullRequestInput, Box<dyn Error>> {
    Ok(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse("SebastienElet/agent-supervisor")?,
        number: PullRequestNumber::new(3)?,
        title: NonEmptyText::parse("feat(state): normalized state format")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(SHA1)?,
        author: ActorId::parse("alice")?,
        updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        ci_runs: vec![],
        reviews: vec![],
        requested_reviewers: None,
        review_viewer: None,
        comments: vec![],
        threads: vec![],
        tasks: vec![],
    })
}

#[path = "state/identifiers.rs"]
mod identifiers;

#[test]
fn ci_run_and_review_enforce_status_and_timestamp_invariants() -> Result<(), Box<dyn Error>> {
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let pr_key = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("SebastienElet/agent-supervisor")?,
        PullRequestNumber::new(3)?,
    );

    assert!(matches!(
        CiRun::new(
            ExternalId::parse("1")?,
            NonEmptyText::parse("ci")?,
            0,
            CiStatus::Queued,
            None,
            None,
        ),
        Err(ValidationError::InvalidField {
            field: "attempt",
            ..
        })
    ));
    assert!(matches!(
        CiRun::new(
            ExternalId::parse("1")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::Completed,
            None,
            Some(ts1.clone()),
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        CiRun::new(
            ExternalId::parse("1")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::InProgress,
            Some(CiConclusion::Success),
            None,
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    let queued = CiRun::new(
        ExternalId::parse("1")?,
        NonEmptyText::parse("ci")?,
        1,
        CiStatus::Queued,
        None,
        None,
    )?;
    assert_eq!(queued.event_id(&pr_key), None);

    assert!(matches!(
        Review::new(
            ExternalId::parse("r1")?,
            ActorId::parse("alice")?,
            ReviewDecision::Approved,
            None,
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        Review::new(
            ExternalId::parse("r2")?,
            ActorId::parse("alice")?,
            ReviewDecision::Pending,
            Some(ts1),
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    let pending = Review::new(
        ExternalId::parse("r2")?,
        ActorId::parse("alice")?,
        ReviewDecision::Pending,
        None,
    )?;
    assert_eq!(
        pending.event_id(&pr_key).to_string(),
        "github:SebastienElet/agent-supervisor#3:review=r2:pending"
    );

    Ok(())
}

#[test]
fn comment_and_thread_enforce_ordering_and_non_empty_unique_comments() -> Result<(), Box<dyn Error>>
{
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let ts1_millis = Timestamp::parse("2026-12-15T13:00:00.000Z")?;
    let ts1_plus_1ms = Timestamp::parse("2026-12-15T13:00:00.001Z")?;
    let ts2 = Timestamp::parse("2026-12-15T14:00:00Z")?;

    assert!(matches!(
        Comment::new(
            ExternalId::parse("c1")?,
            ActorId::parse("alice")?,
            ts1_plus_1ms,
            ts1.clone(),
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    let same_instant_comment = Comment::new(
        ExternalId::parse("c0")?,
        ActorId::parse("alice")?,
        ts1_millis,
        ts1.clone(),
    )?;
    assert_eq!(same_instant_comment.id().as_str(), "c0");

    let valid_comment = Comment::new(ExternalId::parse("c1")?, ActorId::parse("alice")?, ts1, ts2)?;
    assert!(matches!(
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Unresolved,
            false,
            vec![],
        ),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Unresolved,
            false,
            vec![valid_comment.clone(), valid_comment],
        ),
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment",
            ..
        })
    ));

    Ok(())
}

#[test]
fn pull_request_rejects_merged_draft_and_duplicate_nested_ids() -> Result<(), Box<dyn Error>> {
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let ts2 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let completed_ci = CiRun::new(
        ExternalId::parse("run-1")?,
        NonEmptyText::parse("ci")?,
        1,
        CiStatus::Completed,
        Some(CiConclusion::Failure),
        Some(ts1),
    )?;
    let review = Review::new(
        ExternalId::parse("r1")?,
        ActorId::parse("alice")?,
        ReviewDecision::Pending,
        None,
    )?;
    let task = PullRequestTask::new(
        ExternalId::parse("task-1")?,
        TaskState::Resolved,
        NonEmptyText::parse("fix lint")?,
        None,
    );

    let mut merged_draft = base_pr_input()?;
    merged_draft.state = PullRequestState::Merged;
    merged_draft.is_draft = true;
    assert!(matches!(
        PullRequest::new(merged_draft),
        Err(ValidationError::InvalidCombination { .. })
    ));

    let mut closed_draft = base_pr_input()?;
    closed_draft.state = PullRequestState::Closed;
    closed_draft.is_draft = true;
    assert!(PullRequest::new(closed_draft)?.is_draft());

    let mut dup_ci = base_pr_input()?;
    dup_ci.ci_runs = vec![completed_ci.clone(), completed_ci.clone()];
    assert!(matches!(
        PullRequest::new(dup_ci),
        Err(ValidationError::DuplicateIdentifier { kind: "ci_run", .. })
    ));

    let mut dup_review = base_pr_input()?;
    dup_review.reviews = vec![review.clone(), review];
    assert!(matches!(
        PullRequest::new(dup_review),
        Err(ValidationError::DuplicateIdentifier { kind: "review", .. })
    ));

    let mut dup_task = base_pr_input()?;
    dup_task.tasks = vec![task.clone(), task.clone()];
    assert!(matches!(
        PullRequest::new(dup_task),
        Err(ValidationError::DuplicateIdentifier { kind: "task", .. })
    ));

    let mut ci_retry = base_pr_input()?;
    ci_retry.ci_runs = vec![
        completed_ci,
        CiRun::new(
            ExternalId::parse("run-1")?,
            NonEmptyText::parse("ci")?,
            2,
            CiStatus::Completed,
            Some(CiConclusion::Success),
            Some(ts2),
        )?,
    ];
    ci_retry.tasks = vec![task];
    assert_eq!(PullRequest::new(ci_retry)?.event_ids().len(), 4);

    Ok(())
}

#[test]
fn pull_request_and_ticket_reject_duplicate_threads_and_comments() -> Result<(), Box<dyn Error>> {
    let ts1 = Timestamp::parse("2026-12-15T13:00:00Z")?;
    let ts2 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let c1 = Comment::new(
        ExternalId::parse("c1")?,
        ActorId::parse("alice")?,
        ts1.clone(),
        ts2.clone(),
    )?;
    let c2 = Comment::new(
        ExternalId::parse("c2")?,
        ActorId::parse("alice")?,
        ts1,
        ts2.clone(),
    )?;

    let mut dup_thread = base_pr_input()?;
    dup_thread.threads = vec![
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Unresolved,
            false,
            vec![c1.clone()],
        )?,
        CommentThread::new(
            ExternalId::parse("t1")?,
            ThreadStatus::Resolved,
            true,
            vec![c2],
        )?,
    ];
    assert!(matches!(
        PullRequest::new(dup_thread),
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment_thread",
            ..
        })
    ));

    let mut dup_comment_across_thread = base_pr_input()?;
    dup_comment_across_thread.comments = vec![c1.clone()];
    dup_comment_across_thread.threads = vec![CommentThread::new(
        ExternalId::parse("t1")?,
        ThreadStatus::Unresolved,
        false,
        vec![c1.clone()],
    )?];
    assert!(matches!(
        PullRequest::new(dup_comment_across_thread),
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment",
            ..
        })
    ));

    let duplicate_ticket_comments = Ticket::new(TicketInput {
        scheduling: agent_supervisor_domain::SchedulingMetadata::default(),
        has_open_pull_request: false,
        tracker: Tracker::Linear,
        id: ExternalId::parse("lin-1")?,
        key: TicketKey::parse("ENG-42")?,
        title: NonEmptyText::parse("ticket")?,
        state: TicketState::parse("todo")?,
        updated_at: ts2,
        coordinator: Some(CoordinatorId::parse("DOT")?),
        comments: vec![c1.clone(), c1],
    });
    assert!(matches!(
        duplicate_ticket_comments,
        Err(ValidationError::DuplicateIdentifier {
            kind: "comment",
            ..
        })
    ));

    Ok(())
}

#[path = "state/adapter.rs"]
mod adapter;
