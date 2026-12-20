use std::{error::Error, num::NonZeroU32};

use agent_supervisor::{
    herdr::{AgentStatus, HerdrId},
    state::{
        ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
        CiStatus, Comment, CommentThread, CommitSha, ConsumptionUnit, CoordinatorId, ErrorCode,
        EventId, ExternalId, Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest,
        PullRequestInput, PullRequestKey, PullRequestNumber, PullRequestState, PullRequestTask,
        RepositoryId, Review, ReviewDecision, SCHEMA_VERSION, TaskState, ThreadStatus, Ticket,
        TicketInput, TicketKey, TicketState, Timestamp, Tracker, ValidationError,
    },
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
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse(SHA1)?,
        author: ActorId::parse("alice")?,
        updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        ci_runs: vec![],
        reviews: vec![],
        comments: vec![],
        threads: vec![],
        tasks: vec![],
    })
}

#[test]
fn identifiers_accept_canonical_values_and_reject_invalid_without_repair()
-> Result<(), Box<dyn Error>> {
    assert_eq!(
        RepositoryId::parse("SebastienElet/agent-supervisor")?.as_str(),
        "SebastienElet/agent-supervisor"
    );
    assert_eq!(RepositoryId::parse("org/.github")?.as_str(), "org/.github");
    assert_eq!(
        RepositoryId::parse("group/subgroup/service")?.as_str(),
        "group/subgroup/service"
    );
    for invalid_repo in [
        "",
        "single-segment",
        " SebastienElet/agent-supervisor",
        "SebastienElet/agent-supervisor ",
        "owner//repo",
        "/owner/repo",
        "owner/repo/",
        "owner/../repo",
        "owner/./repo",
        "owner/repo:extra",
        "owner/repo#3",
        "owner/repo=1",
        "https://github.com/owner/repo",
    ] {
        assert!(matches!(
            RepositoryId::parse(invalid_repo),
            Err(ValidationError::InvalidField {
                field: "repository",
                ..
            })
        ));
    }

    assert_eq!(CommitSha::parse(SHA1)?.as_str(), SHA1);
    assert_eq!(CommitSha::parse(SHA256)?.as_str(), SHA256);
    for invalid_sha in [
        "",
        "4ab8c7c",
        "4AB8C7C0123456789ABCDEF0123456789ABCDEF0",
        "4ab8c7c0123456789abcdef0123456789abcdefg",
        " 4ab8c7c0123456789abcdef0123456789abcdef0",
        "4ab8c7c0123456789abcdef0123456789abcdef0 ",
    ] {
        assert!(matches!(
            CommitSha::parse(invalid_sha),
            Err(ValidationError::InvalidField {
                field: "head_sha",
                ..
            })
        ));
    }

    assert!(matches!(
        PullRequestNumber::new(0),
        Err(ValidationError::InvalidField {
            field: "number",
            ..
        })
    ));
    assert_eq!(PullRequestNumber::new(3)?.get(), 3);

    for valid_id in [
        "123456789",
        "PRR_kwDOA123",
        "{8a1b2c3d-4e5f-6789-abcd-ef0123456789}",
        "ci/build-linux",
    ] {
        assert_eq!(ExternalId::parse(valid_id)?.as_str(), valid_id);
    }
    for invalid_id in [
        "", " 123", "123 ", "a:b", "a#b", "a=b", "a b", "a\nb", "a\0b",
    ] {
        assert!(matches!(
            ExternalId::parse(invalid_id),
            Err(ValidationError::InvalidField { field: "id", .. })
        ));
    }

    for valid_state in ["open", "closed", "in_progress", "in-review", "triage_2"] {
        assert_eq!(TicketState::parse(valid_state)?.as_str(), valid_state);
    }
    for invalid_state in [
        "",
        "Open",
        "in progress",
        " open",
        "open:updated=2026-12-15T14:00:00Z",
        "-open",
        "1open",
    ] {
        assert!(matches!(
            TicketState::parse(invalid_state),
            Err(ValidationError::InvalidField { field: "state", .. })
        ));
    }

    Ok(())
}

#[test]
fn timestamps_and_text_validate_calendar_and_whitespace_strictly() -> Result<(), Box<dyn Error>> {
    for valid_ts in [
        "2026-12-15T14:00:00Z",
        "2024-02-29T23:59:59.123456789Z",
        "2000-02-29T00:00:00.000Z",
    ] {
        assert_eq!(Timestamp::parse(valid_ts)?.as_str(), valid_ts);
    }
    for invalid_ts in [
        "",
        "2026-12-15 14:00:00Z",
        "2026-12-15t14:00:00Z",
        "2026-12-15T14:00:00z",
        "2026-12-15T14:00:00+00:00",
        "2026-12-15T14:00:00+01:00",
        "2026-12-15T14:00:00.Z",
        "2026-12-15T14:00:00.1234567890Z",
        "2025-02-29T14:00:00Z",
        "1900-02-29T14:00:00Z",
        "2026-04-31T14:00:00Z",
        "2026-00-15T14:00:00Z",
        "2026-13-15T14:00:00Z",
        "2026-12-00T14:00:00Z",
        "2026-12-15T24:00:00Z",
        "2026-12-15T14:60:00Z",
        "2026-12-15T14:00:60Z",
        " 2026-12-15T14:00:00Z",
        "2026-12-15T14:00:00Z:extra",
    ] {
        assert!(matches!(
            Timestamp::parse(invalid_ts),
            Err(ValidationError::InvalidField {
                field: "timestamp",
                ..
            })
        ));
    }

    assert!(NonEmptyText::parse("").is_err());
    assert!(NonEmptyText::parse("   ").is_err());
    assert!(NonEmptyText::parse(" padded").is_err());
    assert!(NonEmptyText::parse("padded ").is_err());
    assert!(NonEmptyText::parse("line1\nline2").is_err());
    assert_eq!(NonEmptyText::parse("valid title")?.as_str(), "valid title");

    assert!(ActorId::parse("").is_err());
    assert!(ActorId::parse(" user").is_err());
    assert_eq!(
        ActorId::parse("dependabot[bot]")?.as_str(),
        "dependabot[bot]"
    );

    assert!(TicketKey::parse("").is_err());
    assert!(TicketKey::parse("ENG 42").is_err());
    assert_eq!(TicketKey::parse("ENG-482")?.as_str(), "ENG-482");
    assert_eq!(
        TicketKey::parse("SebastienElet/agent-supervisor#3")?.as_str(),
        "SebastienElet/agent-supervisor#3"
    );

    assert!(CoordinatorId::parse("").is_err());
    assert!(CoordinatorId::parse(" DOT").is_err());
    assert_eq!(CoordinatorId::parse("DOT")?.as_str(), "DOT");

    assert!(ErrorCode::parse("GraphQL").is_err());
    assert_eq!(
        ErrorCode::parse("graphql_partial")?.as_str(),
        "graphql_partial"
    );

    Ok(())
}

#[test]
fn event_ids_format_and_round_trip_exact_issue_patterns() -> Result<(), Box<dyn Error>> {
    let pr = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("SebastienElet/agent-supervisor")?,
        PullRequestNumber::new(3)?,
    );
    let bitbucket_pr = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse("acme-corp/service")?,
        PullRequestNumber::new(17)?,
    );
    let attempt = NonZeroU32::new(2).ok_or("attempt must be non-zero")?;

    let cases = [
        (
            EventId::PullRequestHead {
                pr: pr.clone(),
                head_sha: CommitSha::parse(SHA1)?,
            },
            format!("github:SebastienElet/agent-supervisor#3:head={SHA1}"),
        ),
        (
            EventId::CiRun {
                pr: pr.clone(),
                ci_id: ExternalId::parse("1001")?,
                attempt,
                conclusion: CiConclusion::Failure,
            },
            "github:SebastienElet/agent-supervisor#3:ci=1001:attempt=2:failure".to_owned(),
        ),
        (
            EventId::Review {
                pr: pr.clone(),
                review_id: ExternalId::parse("PRR_42")?,
                decision: ReviewDecision::ChangesRequested,
            },
            "github:SebastienElet/agent-supervisor#3:review=PRR_42:changes_requested".to_owned(),
        ),
        (
            EventId::Comment {
                pr,
                comment_id: ExternalId::parse("IC_10")?,
            },
            "github:SebastienElet/agent-supervisor#3:comment=IC_10".to_owned(),
        ),
        (
            EventId::Task {
                pr: bitbucket_pr,
                task_id: ExternalId::parse("9876543210")?,
                state: TaskState::Open,
            },
            "bitbucket:acme-corp/service#17:task=9876543210:open".to_owned(),
        ),
        (
            EventId::Ticket {
                tracker: Tracker::Linear,
                ticket_id: ExternalId::parse("a1b2c3d4")?,
                state: TicketState::parse("in_progress")?,
                updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
            },
            "linear:a1b2c3d4:state=in_progress:updated=2026-12-15T14:00:00Z".to_owned(),
        ),
        (
            EventId::Ticket {
                tracker: Tracker::GithubIssues,
                ticket_id: ExternalId::parse("I_kwDO3")?,
                state: TicketState::parse("open")?,
                updated_at: Timestamp::parse("2026-12-15T14:00:00.500Z")?,
            },
            "github_issues:I_kwDO3:state=open:updated=2026-12-15T14:00:00.500Z".to_owned(),
        ),
        (
            EventId::Herdr {
                terminal_id: HerdrId::parse("term_0004")?,
                status: AgentStatus::Working,
                state_change_seq: 310,
            },
            "herdr:status=working:seq=310:terminal=term_0004".to_owned(),
        ),
        (
            EventId::Herdr {
                terminal_id: HerdrId::parse("w1:p1")?,
                status: AgentStatus::Blocked,
                state_change_seq: 0,
            },
            "herdr:status=blocked:seq=0:terminal=w1:p1".to_owned(),
        ),
    ];

    for (event_id, expected) in cases {
        assert_eq!(event_id.to_string(), expected);
        let parsed: EventId = expected.parse()?;
        assert_eq!(parsed, event_id);
        let json = serde_json::to_string(&event_id)?;
        assert_eq!(json, serde_json::to_string(&expected)?);
        let from_json: EventId = serde_json::from_str(&json)?;
        assert_eq!(from_json, event_id);
    }

    Ok(())
}

#[test]
fn event_ids_reject_malformed_or_non_canonical_strings() {
    for invalid_event in [
        "",
        "unknown:owner/repo#3:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#0:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#03:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#+3:head=4ab8c7c0123456789abcdef0123456789abcdef0",
        "github:owner/repo#3:head=4ab8c7c",
        "github:owner/repo#3:head=4ab8c7c0123456789abcdef0123456789abcdef0:extra",
        "github:owner/repo#3:ci=1001:attempt=0:success",
        "github:owner/repo#3:ci=1001:attempt=01:success",
        "github:owner/repo#3:ci=1001:attempt=1:SUCCESS",
        "github:owner/repo#3:ci=1001:attempt=1:success:extra",
        "github:owner/repo#3:ci=1001:success",
        "github:owner/repo#3:review=PRR_42:APPROVED",
        "github:owner/repo#3:review=PRR_42",
        "github:owner/repo#3:review=PRR_42:approved:extra",
        "github:owner/repo#3:comment=",
        "github:owner/repo#3:comment=IC_10:extra",
        "github:owner/repo#3:task=1:closed",
        "github:owner/repo#3:task=1:open:extra",
        "linear:a1b2c3d4:state=InProgress:updated=2026-12-15T14:00:00Z",
        "linear:a1b2c3d4:state=open:updated=2026-12-15T14:00:00+00:00",
        "linear:a1b2c3d4:state=open:updated=2026-12-15T14:00:00Z:extra",
        "linear:a1b2c3d4:updated=2026-12-15T14:00:00Z",
        "herdr:status=running:seq=1:terminal=term_1",
        "herdr:status=working:seq=01:terminal=term_1",
        "herdr:status=working:seq=:terminal=term_1",
        "herdr:status=working:seq=1:terminal=",
        "herdr:status=working:seq=1:terminal=term 1",
        "herdr:seq=1:terminal=term_1",
        "herdr:status=working:terminal=term_1",
    ] {
        assert!(
            invalid_event.parse::<EventId>().is_err(),
            "expected invalid event id `{invalid_event}` to be rejected"
        );
    }
}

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
        scheduling: agent_supervisor::plan::SchedulingMetadata::default(),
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

#[test]
fn adapter_result_round_trips_json_and_derives_exact_event_ids() -> Result<(), Box<dyn Error>> {
    let payload = sample_github_adapter_result_json();
    let result: AdapterResult = serde_json::from_value(payload)?;
    assert_eq!(result.schema_version(), SCHEMA_VERSION);
    assert_eq!(result.adapter(), AdapterId::Github);
    assert_eq!(result.api_consumption().unit(), ConsumptionUnit::Points);
    assert_eq!(result.api_consumption().consumed(), 28);
    assert!(!result.is_partial());

    let event_ids: Vec<String> = result
        .event_ids()
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        event_ids,
        vec![
            format!("github:SebastienElet/agent-supervisor#3:head={SHA1}"),
            "github:SebastienElet/agent-supervisor#3:ci=1001:attempt=2:failure".to_owned(),
            "github:SebastienElet/agent-supervisor#3:review=PRR_42:changes_requested".to_owned(),
            "github:SebastienElet/agent-supervisor#3:comment=IC_10".to_owned(),
            "github:SebastienElet/agent-supervisor#3:comment=PRRC_11".to_owned(),
            "github:SebastienElet/agent-supervisor#3:task=task-1:open".to_owned(),
            "github_issues:I_kwDO3:state=open:updated=2026-12-15T14:00:00Z".to_owned(),
            "github_issues:I_kwDO3:comment=IC_99".to_owned(),
        ]
    );

    let encoded = serde_json::to_string(&result)?;
    let decoded: AdapterResult = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, result);

    Ok(())
}

#[test]
fn adapter_result_supports_partial_errors_and_multi_adapter_consumption()
-> Result<(), Box<dyn Error>> {
    let mut partial_payload = sample_github_adapter_result_json();
    partial_payload
        .as_object_mut()
        .ok_or("expected JSON object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "pull_request",
                        "forge": "github",
                        "repository": "SebastienElet/agent-supervisor",
                        "number": 4
                    },
                    "code": "graphql_partial",
                    "message": "reviews connection returned null in GraphQL response"
                }
            ]),
        );
    let partial: AdapterResult = serde_json::from_value(partial_payload)?;
    assert!(partial.is_partial());
    assert_eq!(partial.partial_errors().len(), 1);

    let skipped_pass = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            0,
            Some(1000),
            Some(1000),
            Some(Timestamp::parse("2026-12-15T15:00:00Z")?),
        )?,
        pull_requests: vec![],
        tickets: vec![],
        partial_errors: vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse("rate_limit_low")?),
            NonEmptyText::parse("skipped pass because remaining quota is below 20%")?,
        )],
    })?;
    assert!(skipped_pass.is_partial());
    assert!(skipped_pass.event_ids().is_empty());

    let linear_result = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(2499),
            Some(2500),
            None,
        )?,
        pull_requests: vec![],
        tickets: vec![Ticket::new(TicketInput {
            scheduling: agent_supervisor::plan::SchedulingMetadata::default(),
            has_open_pull_request: false,
            tracker: Tracker::Linear,
            id: ExternalId::parse("a1b2c3d4-e5f6-7890-abcd-ef1234567890")?,
            key: TicketKey::parse("ENG-482")?,
            title: NonEmptyText::parse("Review isolation options")?,
            state: TicketState::parse("in_progress")?,
            updated_at: Timestamp::parse("2026-12-15T13:58:00Z")?,
            coordinator: Some(CoordinatorId::parse("DOT")?),
            comments: vec![],
        })?],
        partial_errors: vec![],
    })?;
    assert_eq!(
        linear_result.event_ids(),
        vec![
            "linear:a1b2c3d4-e5f6-7890-abcd-ef1234567890:state=in_progress:updated=2026-12-15T13:58:00Z"
                .parse::<EventId>()?
        ]
    );

    Ok(())
}

#[test]
fn adapter_result_rejects_invalid_json_structure_and_fields() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        ApiConsumption::new(ConsumptionUnit::Points, 10, Some(5001), Some(5000), None),
        Err(ValidationError::InvalidCombination { .. })
    ));
    assert!(matches!(
        ApiConsumption::new(ConsumptionUnit::Points, 0, Some(0), Some(0), None),
        Err(ValidationError::InvalidField { field: "limit", .. })
    ));

    let mut wrong_version = sample_github_adapter_result_json();
    wrong_version
        .as_object_mut()
        .ok_or("object")?
        .insert("schema_version".to_owned(), json!(2));
    assert_json_rejected(wrong_version, "unsupported schema_version 2")?;

    let mut unknown_top_field = sample_github_adapter_result_json();
    unknown_top_field
        .as_object_mut()
        .ok_or("object")?
        .insert("unexpected".to_owned(), json!(true));
    assert_json_rejected(unknown_top_field, "unknown field `unexpected`")?;

    let mut unknown_nested_field = sample_github_adapter_result_json();
    unknown_nested_field
        .get_mut("api_consumption")
        .and_then(Value::as_object_mut)
        .ok_or("api_consumption object")?
        .insert("extra".to_owned(), json!(1));
    assert_json_rejected(unknown_nested_field, "unknown field `extra`")?;

    let mut missing_reviews = sample_github_adapter_result_json();
    missing_reviews
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("pr object")?
        .remove("reviews");
    assert_json_rejected(missing_reviews, "missing field `reviews`")?;

    let mut missing_partial_errors = sample_github_adapter_result_json();
    missing_partial_errors
        .as_object_mut()
        .ok_or("object")?
        .remove("partial_errors");
    assert_json_rejected(missing_partial_errors, "missing field `partial_errors`")?;

    let mut missing_thread_outdated = sample_github_adapter_result_json();
    missing_thread_outdated
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(|pr| pr.get_mut("threads"))
        .and_then(Value::as_array_mut)
        .and_then(|threads| threads.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("thread object")?
        .remove("is_outdated");
    assert_json_rejected(missing_thread_outdated, "missing field `is_outdated`")?;

    let mut zero_attempt = sample_github_adapter_result_json();
    zero_attempt
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(|pr| pr.get_mut("ci_runs"))
        .and_then(Value::as_array_mut)
        .and_then(|runs| runs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("ci run object")?
        .insert("attempt".to_owned(), json!(0));
    assert_json_rejected(zero_attempt, "nonzero")?;

    let mut uppercase_sha = sample_github_adapter_result_json();
    uppercase_sha
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("pr object")?
        .insert(
            "head_sha".to_owned(),
            json!("4AB8C7C0123456789ABCDEF0123456789ABCDEF0"),
        );
    assert_json_rejected(uppercase_sha, "invalid field `head_sha`")?;

    Ok(())
}

#[test]
fn adapter_result_rejects_source_mismatches() -> Result<(), Box<dyn Error>> {
    let mut wrong_forge_for_adapter = sample_github_adapter_result_json();
    wrong_forge_for_adapter
        .get_mut("pull_requests")
        .and_then(Value::as_array_mut)
        .and_then(|prs| prs.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("pr object")?
        .insert("forge".to_owned(), json!("bitbucket"));
    assert_json_rejected(
        wrong_forge_for_adapter,
        "adapter `github` cannot emit items or errors for `bitbucket`",
    )?;

    let mut linear_with_pr = sample_github_adapter_result_json();
    linear_with_pr
        .as_object_mut()
        .ok_or("object")?
        .insert("adapter".to_owned(), json!("linear"));
    assert_json_rejected(
        linear_with_pr,
        "adapter `linear` cannot emit items or errors for `github`",
    )?;

    let mut bitbucket_with_ticket = sample_github_adapter_result_json();
    let bb_obj = bitbucket_with_ticket.as_object_mut().ok_or("object")?;
    bb_obj.insert("adapter".to_owned(), json!("bitbucket"));
    bb_obj.insert("pull_requests".to_owned(), json!([]));
    assert_json_rejected(
        bitbucket_with_ticket,
        "adapter `bitbucket` cannot emit items or errors for `github_issues`",
    )?;

    let mut wrong_partial_error_source = sample_github_adapter_result_json();
    wrong_partial_error_source
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "ticket",
                        "tracker": "linear",
                        "id": "lin-1"
                    },
                    "code": "graphql_partial",
                    "message": "mismatched tracker error"
                }
            ]),
        );
    assert_json_rejected(
        wrong_partial_error_source,
        "adapter `github` cannot emit items or errors for `linear`",
    )?;

    Ok(())
}

#[test]
fn adapter_result_rejects_duplicates_and_partial_error_conflicts() -> Result<(), Box<dyn Error>> {
    let mut duplicate_pr = sample_github_adapter_result_json();
    duplicate_pr.as_object_mut().ok_or("object")?.insert(
        "pull_requests".to_owned(),
        json!([sample_github_pr_json(3), sample_github_pr_json(3)]),
    );
    assert_json_rejected(duplicate_pr, "duplicate pull_request identifier")?;

    let mut duplicate_ticket = sample_github_adapter_result_json();
    let existing_ticket = duplicate_ticket
        .get("tickets")
        .and_then(Value::as_array)
        .and_then(|t| t.first())
        .cloned()
        .ok_or("ticket")?;
    duplicate_ticket.as_object_mut().ok_or("object")?.insert(
        "tickets".to_owned(),
        json!([existing_ticket.clone(), existing_ticket]),
    );
    assert_json_rejected(duplicate_ticket, "duplicate ticket identifier")?;

    let mut conflicting_pr_partial_error = sample_github_adapter_result_json();
    conflicting_pr_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "pull_request",
                        "forge": "github",
                        "repository": "SebastienElet/agent-supervisor",
                        "number": 3
                    },
                    "code": "graphql_partial",
                    "message": "PR 3 had partial GraphQL errors"
                }
            ]),
        );
    assert_json_rejected(
        conflicting_pr_partial_error,
        "cannot be present while also listed in partial_errors",
    )?;

    let mut conflicting_repo_partial_error = sample_github_adapter_result_json();
    conflicting_repo_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "repository",
                        "forge": "github",
                        "repository": "SebastienElet/agent-supervisor"
                    },
                    "code": "graphql_partial",
                    "message": "repository query failed partially"
                }
            ]),
        );
    assert_json_rejected(
        conflicting_repo_partial_error,
        "cannot be present while also listed in partial_errors",
    )?;

    let mut conflicting_ticket_partial_error = sample_github_adapter_result_json();
    conflicting_ticket_partial_error
        .as_object_mut()
        .ok_or("object")?
        .insert(
            "partial_errors".to_owned(),
            json!([
                {
                    "scope": {
                        "kind": "ticket",
                        "tracker": "github_issues",
                        "id": "I_kwDO3"
                    },
                    "code": "graphql_partial",
                    "message": "ticket failed partially"
                }
            ]),
        );
    assert_json_rejected(
        conflicting_ticket_partial_error,
        "cannot be present while also listed in partial_errors",
    )?;

    Ok(())
}
