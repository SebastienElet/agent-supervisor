use std::{fs, path::Path, process::Command, time::Duration};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, BitbucketError, BktTransport,
};
use agent_supervisor_domain::{
    AdapterId, CommitSha, Forge, HerdrId, NonEmptyText, PullRequest, PullRequestKey,
    PullRequestNumber, PullRequestState, RepositoryId, Timestamp,
};
use agent_supervisor_process::{git::SystemGitAdapter, herdr::AgentStatus};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    inspection::read_snapshot_at,
    run::{AdapterSource, BitbucketAdapterSource},
};
use agent_supervisor_store::{
    cleanup::RetainedExecution,
    planning::CompletionConfirmation,
    store::{DecisionId, DecisionStatus, DirectReviewDispositionInput, RunMode},
};
use serde_json::json;

use super::{
    fixture::Fixture,
    ports::{BRANCH, Bitbucket, NOW, PrFixtureSpec, REPO, TestResult, adapter, make_pull_request},
    review_merge::{PR_AUTHOR, seed_direct_review},
};

struct ReviewGitFixture {
    reviewed_head: CommitSha,
    followup_head: CommitSha,
    followup_merge: String,
    followup_pr_head: String,
}

#[test]
fn recurring_publication_refusal_replaces_stale_transient_agent_blocked_reason() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let reviewed_head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Bitbucket,
        2,
        "forge-bot",
        reviewed_head.clone(),
        DecisionStatus::Obsolete,
    )?;
    retain_obsoleted_review(&mut fixture)?;
    let pr = bitbucket_merged_pr(2, reviewed_head, "develop")?;
    fixture.adapters = vec![adapter(
        AdapterId::Bitbucket,
        Timestamp::parse(NOW)?,
        vec![pr],
        Vec::new(),
    )?];
    fixture.git.head = CommitSha::parse("b".repeat(40))?;
    fixture.git.pushed = false;

    fixture.pass(AgentStatus::Idle, false, &[&Bitbucket])?;
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );

    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:05:00Z")?)?;
    fixture.pass(AgentStatus::Blocked, false, &[&Bitbucket])?;
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:agent_blocked")
    );

    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:06:00Z")?)?;
    fixture.pass(AgentStatus::Idle, false, &[&Bitbucket])?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:work_not_published_or_completed")
    );

    let snapshot = read_snapshot_at(&fixture.store, Some("2026-01-02T03:06:00Z"))?;
    let latest_cleanup = snapshot
        .events
        .iter()
        .find(|line| line.contains(" cleanup "))
        .ok_or("cleanup event line")?;
    assert!(
        latest_cleanup.contains("2026-01-02T03:06:00Z")
            && latest_cleanup.contains("skipped:work_not_published_or_completed")
            && latest_cleanup.contains("dispose-review-followup"),
        "expected current refusal reason and operator guidance at newest timestamp, got: {latest_cleanup}"
    );
    let last_row = snapshot
        .status
        .get("cleanup_events")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.last())
        .ok_or("last cleanup_events row")?;
    assert_eq!(
        last_row.get("outcome").and_then(serde_json::Value::as_str),
        Some("skipped:work_not_published_or_completed")
    );
    assert!(
        last_row
            .get("operator_decision")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|guidance| guidance.contains("--decision review-launch")),
        "missing operator_decision on current refusal row: {last_row}"
    );
    Ok(())
}

#[test]
fn review_workspace_closes_when_followup_commit_is_delivered_via_separate_merged_pr() -> TestResult
{
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let repo_state = init_review_followup_repo(&fixture, "follow-up docs\n", "follow-up docs\n")?;
    seed_obsoleted_bitbucket_review(&mut fixture, &repo_state.reviewed_head)?;
    let bitbucket = bitbucket_source(Ok(merged_list_json(
        3,
        REPO,
        "develop",
        &repo_state.followup_pr_head[..12],
        &repo_state.followup_merge[..12],
    )))?;

    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;

    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_followup_delivered"]);
    assert_eq!(
        git_cmd(&fixture.git.tree, &["rev-parse", "HEAD"])?,
        repo_state.followup_head.as_str()
    );
    assert_eq!(
        git_cmd(&fixture.git.root, &["rev-parse", BRANCH])?,
        repo_state.followup_head.as_str()
    );
    Ok(())
}

#[test]
fn review_workspace_closes_when_followup_commit_is_ancestor_of_amended_separate_pr() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    fs::remove_dir_all(checkout)?;
    init_base_repo(root)?;

    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout path")?,
        ],
    )?;
    fs::write(checkout.join("app.txt"), "reviewed feature\n")?;
    let reviewed_head = CommitSha::parse(commit(checkout, "reviewed feature commit")?)?;
    fs::write(checkout.join("docs.md"), "follow-up docs v1\n")?;
    let followup_head = CommitSha::parse(commit(checkout, "review follow-up docs")?)?;

    fs::write(root.join("app.txt"), "reviewed feature\n")?;
    commit(root, "merge reviewed PR #2")?;

    let followup_branch = fixture.dir.join("followup-pr");
    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "docs/followup",
            followup_branch.to_str().ok_or("followup path")?,
            followup_head.as_str(),
        ],
    )?;
    fs::write(followup_branch.join("docs.md"), "follow-up docs amended\n")?;
    let amended_pr_head = commit(&followup_branch, "apply review amendments")?;
    git_cmd(
        root,
        &[
            "worktree",
            "remove",
            followup_branch.to_str().ok_or("path")?,
        ],
    )?;

    fs::write(root.join("docs.md"), "follow-up docs amended\n")?;
    let squash_merge = commit(root, "squash merge amended PR #3")?;
    git_cmd(
        root,
        &["update-ref", "refs/remotes/origin/develop", &squash_merge],
    )?;

    seed_obsoleted_bitbucket_review(&mut fixture, &reviewed_head)?;
    let bitbucket = bitbucket_source(Ok(merged_list_json(
        3,
        REPO,
        "develop",
        &amended_pr_head[..12],
        &squash_merge[..12],
    )))?;

    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;

    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_followup_delivered"]);
    assert_eq!(
        git_cmd(&fixture.git.tree, &["rev-parse", "HEAD"])?,
        followup_head.as_str()
    );
    assert_eq!(
        git_cmd(&fixture.git.root, &["rev-parse", BRANCH])?,
        followup_head.as_str()
    );
    Ok(())
}

#[test]
fn amended_cherry_picked_followup_requires_explicit_operator_disposition_and_preserves_checkout()
-> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let repo_state = init_review_followup_repo(
        &fixture,
        "follow-up docs v1\n",
        "follow-up docs amended in PR #3\n",
    )?;
    seed_obsoleted_bitbucket_review(&mut fixture, &repo_state.reviewed_head)?;
    let bitbucket = bitbucket_source(Ok(merged_list_json(
        3,
        REPO,
        "develop",
        &repo_state.followup_pr_head[..12],
        &repo_state.followup_merge[..12],
    )))?;

    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:review_followup_ambiguous"]);

    let snapshot = read_snapshot_at(&fixture.store, Some(NOW))?;
    let row = snapshot
        .status
        .get("cleanup_events")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.last())
        .ok_or("cleanup row")?;
    assert!(
        row.get("operator_decision")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| {
                text.contains("dispose-review-followup")
                    && text.contains("--decision review-launch")
                    && text.contains("--terminal terminal-1")
            }),
        "expected operator decision guidance, got: {row}"
    );

    fixture
        .state
        .record_direct_review_disposition(DirectReviewDispositionInput {
            decision_id: DecisionId::parse("review-launch")?,
            terminal_id: Some(HerdrId::parse("terminal-1")?),
            checkout_head: repo_state.followup_head.clone(),
            delivered_pr: Some(PullRequestKey::new(
                Forge::Bitbucket,
                RepositoryId::parse(REPO)?,
                PullRequestNumber::new(3)?,
            )),
            reason: Some(NonEmptyText::parse("Delivered with amendments in PR #3")?),
            disposed_at: Timestamp::parse("2026-01-02T03:05:00Z")?,
        })?;

    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("closed:review_followup_disposed")
    );
    assert_eq!(
        git_cmd(&fixture.git.tree, &["rev-parse", "HEAD"])?,
        repo_state.followup_head.as_str()
    );
    assert_eq!(
        git_cmd(&fixture.git.root, &["rev-parse", BRANCH])?,
        repo_state.followup_head.as_str()
    );
    Ok(())
}

#[test]
fn merged_review_pr_keeps_unpublished_and_partially_delivered_local_commits_open() -> TestResult {
    let mut unpublished = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let root = &unpublished.git.root;
    let checkout = &unpublished.git.tree;
    fs::remove_dir_all(checkout)?;
    init_base_repo(root)?;
    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout")?,
        ],
    )?;
    fs::write(checkout.join("app.txt"), "reviewed feature\n")?;
    let reviewed_head = CommitSha::parse(commit(checkout, "reviewed")?)?;
    fs::write(checkout.join("local-only.md"), "unpushed local note\n")?;
    commit(checkout, "local-only followup")?;
    fs::write(root.join("app.txt"), "reviewed feature\n")?;
    commit(root, "merge PR #2")?;
    fs::write(root.join("unrelated.md"), "other PR\n")?;
    let unrelated_merge = commit(root, "merge unrelated PR #3")?;
    git_cmd(
        root,
        &[
            "update-ref",
            "refs/remotes/origin/develop",
            &unrelated_merge,
        ],
    )?;
    seed_obsoleted_bitbucket_review(&mut unpublished, &reviewed_head)?;
    let unrelated_bb = bitbucket_source(Ok(merged_list_json(
        3,
        REPO,
        "develop",
        &unrelated_merge[..12],
        &unrelated_merge[..12],
    )))?;
    run_real_git_cleanup(&mut unpublished, AgentStatus::Idle, &unrelated_bb)?;
    assert!(unpublished.herdr.closed.borrow().is_empty());
    assert_eq!(
        unpublished.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );

    let mut partial = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let root = &partial.git.root;
    let checkout = &partial.git.tree;
    fs::remove_dir_all(checkout)?;
    init_base_repo(root)?;
    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout")?,
        ],
    )?;
    fs::write(checkout.join("app.txt"), "reviewed feature\n")?;
    let reviewed_head = CommitSha::parse(commit(checkout, "reviewed")?)?;
    fs::write(checkout.join("docs.md"), "delivered part\n")?;
    fs::write(checkout.join("extra-local.md"), "not delivered\n")?;
    commit(checkout, "two-file followup")?;
    fs::write(root.join("app.txt"), "reviewed feature\n")?;
    commit(root, "merge PR #2")?;
    fs::write(root.join("docs.md"), "delivered part\n")?;
    let partial_merge = commit(root, "merge partial PR #3")?;
    git_cmd(
        root,
        &["update-ref", "refs/remotes/origin/develop", &partial_merge],
    )?;
    seed_obsoleted_bitbucket_review(&mut partial, &reviewed_head)?;
    let partial_bb = bitbucket_source(Ok(merged_list_json(
        3,
        REPO,
        "develop",
        &partial_merge[..12],
        &partial_merge[..12],
    )))?;
    run_real_git_cleanup(&mut partial, AgentStatus::Idle, &partial_bb)?;
    assert!(partial.herdr.closed.borrow().is_empty());
    assert_eq!(partial.outcomes()?, ["skipped:review_followup_ambiguous"]);
    Ok(())
}

#[test]
fn explicit_disposition_protects_dirty_worktree_new_commits_binding_changes_and_open_prs()
-> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let repo_state = init_review_followup_repo(&fixture, "v1\n", "v2\n")?;
    seed_obsoleted_bitbucket_review(&mut fixture, &repo_state.reviewed_head)?;
    let bitbucket = bitbucket_source(Ok(json!({ "values": [] }).to_string()))?;

    fixture
        .state
        .record_direct_review_disposition(DirectReviewDispositionInput {
            decision_id: DecisionId::parse("review-launch")?,
            terminal_id: Some(HerdrId::parse("terminal-1")?),
            checkout_head: repo_state.followup_head.clone(),
            delivered_pr: None,
            reason: Some(NonEmptyText::parse("Superseded")?),
            disposed_at: Timestamp::parse("2026-01-02T03:05:00Z")?,
        })?;

    fs::write(fixture.git.tree.join("untracked.txt"), "dirty\n")?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:dirty_worktree"]);
    fs::remove_file(fixture.git.tree.join("untracked.txt"))?;

    let open_pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Open PR",
        destination_branch: Some("develop"),
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: repo_state.reviewed_head.clone(),
        author: PR_AUTHOR,
        updated_at: Timestamp::parse(NOW)?,
        requested_reviewers: None,
        review_viewer: Some("forge-bot"),
    })?;
    fixture.adapters = vec![adapter(
        AdapterId::Bitbucket,
        Timestamp::parse(NOW)?,
        vec![open_pr],
        Vec::new(),
    )?];
    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:06:00Z")?)?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:work_not_published_or_completed")
    );

    let merged_pr = bitbucket_merged_pr(2, repo_state.reviewed_head, "develop")?;
    fixture.adapters = vec![adapter(
        AdapterId::Bitbucket,
        Timestamp::parse(NOW)?,
        vec![merged_pr],
        Vec::new(),
    )?];
    fs::write(fixture.git.tree.join("later.md"), "new local commit\n")?;
    commit(&fixture.git.tree, "commit after disposition")?;
    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:07:00Z")?)?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:review_disposition_head_mismatch")
    );

    for review in fixture.state.planning_mut().direct_reviews.values_mut() {
        if let Some(disposition) = review.disposition.as_mut() {
            disposition.terminal_id = HerdrId::parse("terminal-other")?;
        }
    }
    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:08:00Z")?)?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &bitbucket)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:review_disposition_binding_changed")
    );
    Ok(())
}

#[test]
fn followup_verification_fails_closed_on_forge_errors_unfetched_refs_and_fork_prs() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let repo_state = init_review_followup_repo(&fixture, "follow-up docs\n", "follow-up docs\n")?;
    seed_obsoleted_bitbucket_review(&mut fixture, &repo_state.reviewed_head)?;

    let failing_bb = bitbucket_source(Err("upstream 503".to_owned()))?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &failing_bb)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:review_followup_unverified"]);

    let fork_bb = bitbucket_source(Ok(merged_list_json(
        3,
        "fork/service",
        "develop",
        &repo_state.followup_pr_head[..12],
        &repo_state.followup_merge[..12],
    )))?;
    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:05:00Z")?)?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &fork_bb)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:work_not_published_or_completed")
    );

    git_cmd(
        &fixture.git.root,
        &["update-ref", "-d", "refs/remotes/origin/develop"],
    )?;
    let unfetched_bb = bitbucket_source(Ok(merged_list_json(
        3,
        REPO,
        "develop",
        &repo_state.followup_pr_head[..12],
        &repo_state.followup_merge[..12],
    )))?;
    fixture
        .state
        .set_updated_at(Timestamp::parse("2026-01-02T03:06:00Z")?)?;
    run_real_git_cleanup(&mut fixture, AgentStatus::Idle, &unfetched_bb)?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("skipped:review_followup_unverified")
    );

    let bad_source = bitbucket_source(Ok("not-json".to_owned()))?;
    assert!(
        bad_source
            .cleanup_merged_pull_requests(&RepositoryId::parse(REPO)?)
            .is_err()
    );
    Ok(())
}

fn seed_obsoleted_bitbucket_review(fixture: &mut Fixture, reviewed_head: &CommitSha) -> TestResult {
    seed_direct_review(
        fixture,
        Forge::Bitbucket,
        2,
        "forge-bot",
        reviewed_head.clone(),
        DecisionStatus::Obsolete,
    )?;
    retain_obsoleted_review(fixture)?;
    let reviewed_pr = bitbucket_merged_pr(2, reviewed_head.clone(), "develop")?;
    fixture.adapters = vec![adapter(
        AdapterId::Bitbucket,
        Timestamp::parse(NOW)?,
        vec![reviewed_pr],
        Vec::new(),
    )?];
    Ok(())
}

fn run_real_git_cleanup(
    fixture: &mut Fixture,
    status: AgentStatus,
    bitbucket: &BitbucketAdapterSource<FollowupTransport>,
) -> TestResult {
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };
    let snapshot = Fixture::snapshot(status, false)?;
    let lock = fixture.lock()?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot: &snapshot,
            adapters: &fixture.adapters,
            sources: &[bitbucket],
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn merged_list_json(
    id: u64,
    source_repo: &str,
    destination: &str,
    source_hash: &str,
    merge_hash: &str,
) -> String {
    json!({
        "values": [
            {
                "id": id,
                "state": "MERGED",
                "author": { "uuid": "forge-bot" },
                "source": {
                    "branch": { "name": "docs/followup" },
                    "commit": { "hash": source_hash },
                    "repository": { "full_name": source_repo }
                },
                "destination": {
                    "branch": { "name": destination },
                    "repository": { "full_name": REPO }
                },
                "merge_commit": { "hash": merge_hash }
            }
        ]
    })
    .to_string()
}

fn retain_obsoleted_review(fixture: &mut Fixture) -> TestResult {
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .remove(&fixture.work)
        .ok_or("execution")?;
    let cleanup = fixture
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        .ok_or("session cleanup")?;
    cleanup.retained = Some(RetainedExecution {
        decision_id: execution.decision_id,
        before_completion: execution.before_completion,
        completion: Some(CompletionConfirmation {
            observed_at: Timestamp::parse(NOW)?,
            completion_seq: 1,
            confirmed: true,
        }),
    });
    Ok(())
}

fn bitbucket_merged_pr(
    number: u64,
    head_sha: CommitSha,
    destination: &str,
) -> TestResult<PullRequest> {
    make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number,
        title: "Contributor Bitbucket PR",
        destination_branch: Some(destination),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha,
        author: PR_AUTHOR,
        updated_at: Timestamp::parse(NOW)?,
        requested_reviewers: None,
        review_viewer: Some("forge-bot"),
    })
}

fn init_base_repo(root: &Path) -> TestResult {
    git_cmd(root, &["init", "-b", "develop"])?;
    git_cmd(root, &["config", "user.name", "Cleanup Test"])?;
    git_cmd(root, &["config", "user.email", "cleanup@example.invalid"])?;
    git_cmd(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://bitbucket.org/example/service.git",
        ],
    )?;
    fs::write(root.join("app.txt"), "base\n")?;
    commit(root, "base")?;
    Ok(())
}

fn init_review_followup_repo(
    fixture: &Fixture,
    local_doc: &str,
    delivered_doc: &str,
) -> TestResult<ReviewGitFixture> {
    let root = &fixture.git.root;
    let checkout = &fixture.git.tree;
    fs::remove_dir_all(checkout)?;
    init_base_repo(root)?;

    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            checkout.to_str().ok_or("checkout path")?,
        ],
    )?;
    fs::write(checkout.join("app.txt"), "reviewed feature\n")?;
    let reviewed_head = CommitSha::parse(commit(checkout, "reviewed feature commit")?)?;
    fs::write(checkout.join("docs.md"), local_doc)?;
    let followup_head = CommitSha::parse(commit(checkout, "review follow-up docs")?)?;

    fs::write(root.join("app.txt"), "reviewed feature\n")?;
    commit(root, "merge reviewed PR #2")?;

    let followup_branch = fixture.dir.join("followup-pr");
    git_cmd(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "docs/followup",
            followup_branch.to_str().ok_or("followup path")?,
        ],
    )?;
    fs::write(followup_branch.join("docs.md"), delivered_doc)?;
    let followup_pr_head = commit(&followup_branch, "deliver follow-up docs")?;
    git_cmd(
        root,
        &[
            "worktree",
            "remove",
            followup_branch.to_str().ok_or("path")?,
        ],
    )?;

    fs::write(root.join("docs.md"), delivered_doc)?;
    let followup_merge = commit(root, "squash merge follow-up PR #3")?;
    git_cmd(
        root,
        &["update-ref", "refs/remotes/origin/develop", &followup_merge],
    )?;
    Ok(ReviewGitFixture {
        reviewed_head,
        followup_head,
        followup_merge,
        followup_pr_head,
    })
}

fn commit(path: &Path, message: &str) -> TestResult<String> {
    git_cmd(path, &["add", "--all"])?;
    git_cmd(path, &["commit", "-m", message])?;
    git_cmd(path, &["rev-parse", "HEAD"])
}

fn git_cmd(path: &Path, args: &[&str]) -> TestResult<String> {
    let output = Command::new("git").current_dir(path).args(args).output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn bitbucket_source(
    merged_list: Result<String, String>,
) -> TestResult<BitbucketAdapterSource<FollowupTransport>> {
    Ok(BitbucketAdapterSource::new(
        BitbucketConfig::new(vec![RepositoryId::parse(REPO)?], BitbucketEdition::Cloud)?,
        FollowupTransport { merged_list },
    ))
}

struct FollowupTransport {
    merged_list: Result<String, String>,
}

impl BktTransport for FollowupTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        match path {
            "/user" => Ok(r#"{"uuid":"forge-bot"}"#.to_owned()),
            "/repositories/example/service/pullrequests?state=MERGED&pagelen=25&sort=-updated_on" => {
                self.merged_list
                    .clone()
                    .map_err(BitbucketError::InvalidResponse)
            }
            _ => Err(BitbucketError::InvalidResponse(format!(
                "unexpected {path}"
            ))),
        }
    }
}
