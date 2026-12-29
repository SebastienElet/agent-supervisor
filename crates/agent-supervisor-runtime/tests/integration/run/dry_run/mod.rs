use std::error::Error;

use agent_supervisor_domain::{
    AdapterResult, CiConclusion, CommentThread, ExternalId, ReviewDecision, TaskState, ThreadStatus,
};

use super::{adapter_result, ci_done, ci_running, comment, pr_open, review, task};

mod before_send;
mod isolation;
mod no_replay;

fn reevaluation_snapshots() -> Result<[AdapterResult; 3], Box<dyn Error>> {
    let s0 = adapter_result(
        "2026-12-15T14:00:00Z",
        vec![
            pr_open(42, 'a', "2026-12-15T14:00:00Z")?
                .ci(ci_running("ci-main", "ci", 1, "2026-12-15T14:00:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s1 = adapter_result(
        "2026-12-15T14:02:00Z",
        vec![
            pr_open(42, 'a', "2026-12-15T14:02:00Z")?
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .review(review(
                    "rev-1",
                    "alice",
                    ReviewDecision::ChangesRequested,
                    "2026-12-15T14:01:00Z",
                )?)
                .thread(CommentThread::new(
                    ExternalId::parse("thread-1")?,
                    ThreadStatus::Unresolved,
                    false,
                    vec![comment("c-1", "alice", "2026-12-15T14:01:10Z")?],
                )?)
                .task(task("task-1", TaskState::Open, "2026-12-15T14:01:20Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    let s2 = adapter_result(
        "2026-12-15T14:05:00Z",
        vec![
            pr_open(42, 'a', "2026-12-15T14:05:00Z")?
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    1,
                    CiConclusion::Failure,
                    "2026-12-15T14:02:00Z",
                )?)
                .ci(ci_done(
                    "ci-main",
                    "ci",
                    2,
                    CiConclusion::Success,
                    "2026-12-15T14:04:30Z",
                )?)
                .review(review(
                    "rev-1",
                    "alice",
                    ReviewDecision::ChangesRequested,
                    "2026-12-15T14:01:00Z",
                )?)
                .review(review(
                    "rev-2",
                    "alice",
                    ReviewDecision::Approved,
                    "2026-12-15T14:04:40Z",
                )?)
                .comment(comment("c-top", "bob", "2026-12-15T14:04:50Z")?)
                .thread(CommentThread::new(
                    ExternalId::parse("thread-1")?,
                    ThreadStatus::Resolved,
                    false,
                    vec![comment("c-1", "alice", "2026-12-15T14:01:10Z")?],
                )?)
                .task(task("task-1", TaskState::Resolved, "2026-12-15T14:04:00Z")?)
                .build()?,
        ],
        Vec::new(),
        Vec::new(),
    )?;
    Ok([s0, s1, s2])
}
