use agent_supervisor_domain::{
    ActorId, CommitSha, Forge, HerdrId, PullRequestNumber, PullRequestState,
};
use agent_supervisor_forge::cleanup::{
    CleanupAuthor, CleanupPullRequest, CleanupPullRequestSummary,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, RunMode};

use super::{
    completion_confirm::{recovery_dispatcher, run_recovery_and_cleanup_pass},
    fixture::Fixture,
    ports::{ACTOR, BRANCH, TestResult},
    review_merge::{
        PR_AUTHOR, github_adapter_with_pr, run_reconcile_only_pass, seed_direct_review,
    },
};

#[test]
fn review_cleanup_confirms_completion_after_pr_merge_and_protects_working_and_dirty_worktrees()
-> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?
        .completion = None;
    let head = fixture.git.head.clone();
    let (decision_id, _) = seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        head.clone(),
        DecisionStatus::Sent,
    )?;
    fixture.save_and_release()?;

    let merged_adapter = github_adapter_with_pr(
        "2026-01-02T03:05:00Z",
        PullRequestState::Merged,
        head,
        PR_AUTHOR,
    )?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Working,
        None,
        merged_adapter.clone(),
    )?;
    assert_eq!(
        fixture
            .state
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );

    let dispatcher = recovery_dispatcher(&fixture, 300)?;
    fixture.adapters = vec![merged_adapter];
    fixture.github_pr("MERGED", false, PR_AUTHOR)?;
    fixture.git.pushed = false;

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:06:00Z",
        AgentStatus::Working,
        2,
        None,
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:07:00Z",
        AgentStatus::Done,
        3,
        Some(1),
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert!(
        fixture
            .outcomes()?
            .contains(&"skipped:completion_unconfirmed".to_owned())
    );

    fixture.git.clean = false;
    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:12:00Z",
        AgentStatus::Done,
        3,
        Some(1),
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert!(
        fixture
            .outcomes()?
            .contains(&"skipped:dirty_worktree".to_owned())
    );

    fixture.git.clean = true;
    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:12:05Z",
        AgentStatus::Done,
        3,
        Some(1),
    )?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("closed:pull_request_merged")
    );
    Ok(())
}

#[test]
fn review_cleanup_rejects_mismatched_reviewer_and_pr_bindings() -> TestResult {
    let mut wrong_reviewer =
        Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = wrong_reviewer.git.head.clone();
    seed_direct_review(
        &mut wrong_reviewer,
        Forge::Github,
        1,
        "other-reviewer",
        head,
        DecisionStatus::Handled,
    )?;
    wrong_reviewer.github_pr("MERGED", false, PR_AUTHOR)?;
    wrong_reviewer.pass_done()?;
    assert!(wrong_reviewer.herdr.closed.borrow().is_empty());
    assert_eq!(
        wrong_reviewer.outcomes()?,
        ["skipped:pull_request_owned_by_someone_else"]
    );

    let mut wrong_pr = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = wrong_pr.git.head.clone();
    seed_direct_review(
        &mut wrong_pr,
        Forge::Github,
        99,
        ACTOR,
        head,
        DecisionStatus::Handled,
    )?;
    wrong_pr.github_pr("MERGED", false, PR_AUTHOR)?;
    wrong_pr.pass_done()?;
    assert!(wrong_pr.herdr.closed.borrow().is_empty());
    assert_eq!(
        wrong_pr.outcomes()?,
        ["skipped:workspace_ownership_unverified"]
    );

    let mut local_commit =
        Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let reviewed_head = local_commit.git.head.clone();
    seed_direct_review(
        &mut local_commit,
        Forge::Github,
        1,
        ACTOR,
        reviewed_head,
        DecisionStatus::Handled,
    )?;
    local_commit.github_pr("MERGED", false, PR_AUTHOR)?;
    local_commit.git.head = CommitSha::parse("b".repeat(40))?;
    local_commit.git.pushed = false;
    local_commit.pass_done()?;
    assert!(local_commit.herdr.closed.borrow().is_empty());
    assert_eq!(
        local_commit.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );
    Ok(())
}

#[test]
fn review_workspace_closes_when_merged_pr_advanced_past_clean_reviewed_head() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let reviewed_head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        reviewed_head,
        DecisionStatus::Obsolete,
    )?;
    fixture.github.0 = vec![CleanupPullRequestSummary {
        number: PullRequestNumber::new(1)?,
        pull_request: CleanupPullRequest {
            state: "MERGED".to_owned(),
            is_draft: false,
            author: CleanupAuthor {
                login: ActorId::parse(PR_AUTHOR)?,
            },
            head_ref_name: BRANCH.to_owned(),
            head_ref_oid: CommitSha::parse("c".repeat(40))?,
            is_cross_repository: false,
        },
    }];
    fixture.git.pushed = false;
    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    Ok(())
}
