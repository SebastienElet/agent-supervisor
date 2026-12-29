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

pub(crate) const SHA1: &str = "4ab8c7c0123456789abcdef0123456789abcdef0";
pub(crate) const SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

pub(crate) fn assert_json_rejected(
    payload: Value,
    expected_substring: &str,
) -> Result<(), Box<dyn Error>> {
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

pub(crate) fn sample_github_pr_json(number: u64) -> Value {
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

pub(crate) fn sample_github_adapter_result_json() -> Value {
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

pub(crate) fn base_pr_input() -> Result<PullRequestInput, Box<dyn Error>> {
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
        merge_commit_sha: None,
        author: ActorId::parse("alice")?,
        updated_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
        ci_runs: vec![],
        reviews: vec![],
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: vec![],
        threads: vec![],
        tasks: vec![],
    })
}

mod adapter;
mod adapter_errors;
mod entities;
mod identifiers;
mod pull_request;
