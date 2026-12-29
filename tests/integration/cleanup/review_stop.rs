use std::{path::PathBuf, process::Command, time::Duration};

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, CommitSha, Forge, HerdrId, NonEmptyText, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, ReviewerAssignment, Timestamp,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::{
    git::SystemGitAdapter,
    herdr::{AgentStatus, HerdrSnapshot, HerdrSnapshotInput, SnapshotCounters},
};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::{BlockedConfig, RunPassOptions, WakeupDispatcher, execute_run_pass},
};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, RunMode};

use crate::fakes::{StaticHerdr, StubAdapter, StubCodexbar};

use super::{
    fixture::Fixture,
    ports::{
        ACTOR, BRANCH, Bitbucket, PrFixtureSpec, REPO, TestResult, adapter, make_pull_request,
    },
    review_merge::{PR_AUTHOR, run_reconcile_only_pass, seed_direct_review},
};

struct DirectPlanOnlyDispatcher;

impl WakeupDispatcher for DirectPlanOnlyDispatcher {
    fn accepts_planned_dispatch(&self) -> bool {
        false
    }

    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        false
    }
}

pub(super) fn bitbucket_open_pr(
    at: &str,
    number: u64,
    head: CommitSha,
    requested_reviewers: Option<Vec<ActorId>>,
    reviewer_assignments: Option<Vec<ReviewerAssignment>>,
) -> TestResult<AdapterResult> {
    let time = Timestamp::parse(at)?;
    let pr = agent_supervisor_domain::PullRequest::new(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: RepositoryId::parse(REPO)?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse("Open Bitbucket review PR")?,
        source_branch: Some(NonEmptyText::parse(BRANCH)?),
        destination_branch: Some(NonEmptyText::parse("main")?),
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: head,
        author: ActorId::parse(PR_AUTHOR)?,
        updated_at: time.clone(),
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers,
        reviewer_assignments,
        review_viewer: Some(ActorId::parse("forge-bot")?),
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(adapter(AdapterId::Bitbucket, time, vec![pr], Vec::new())?)
}

pub(super) fn github_open_pr(
    at: &str,
    number: u64,
    head: CommitSha,
    requested_reviewers: Option<Vec<ActorId>>,
) -> TestResult<AdapterResult> {
    let time = Timestamp::parse(at)?;
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Github,
        number,
        title: "Open GitHub review PR",
        destination_branch: Some("main"),
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: head,
        author: PR_AUTHOR,
        updated_at: time.clone(),
        requested_reviewers,
        review_viewer: None,
    })?;
    Ok(adapter(AdapterId::Github, time, vec![pr], Vec::new())?)
}

pub(super) fn seed_idle_unconfirmed_review(
    fixture: &mut Fixture,
    forge: Forge,
    pr_number: u64,
    reviewer: &str,
    record_stop: bool,
) -> TestResult<(
    agent_supervisor_store::store::DecisionId,
    agent_supervisor_domain::EventId,
)> {
    let head = fixture.git.head.clone();
    let (decision_id, event) = seed_direct_review(
        fixture,
        forge,
        pr_number,
        reviewer,
        head,
        DecisionStatus::Sent,
    )?;
    fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?
        .completion = None;
    let workspace = fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?;
    workspace.agent_status = AgentStatus::Idle;
    workspace.completion_seq = None;
    if record_stop {
        fixture.state.record_direct_review_stop(
            &decision_id,
            Some(&HerdrId::parse("terminal-1")?),
            Timestamp::parse("2026-01-02T03:04:30Z")?,
        )?;
    }
    Ok((decision_id, event))
}

fn empty_herdr_snapshot() -> TestResult<HerdrSnapshot> {
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: agent_supervisor_domain::SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("test")?,
        protocol: std::num::NonZeroU32::MIN,
        counters: SnapshotCounters {
            workspaces: 0,
            tabs: 0,
            panes: 0,
            agents: 0,
            idle: 0,
            working: 0,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: Vec::new(),
        active_issue_sessions: Vec::new(),
    })?)
}

fn fresh_github_review_requests(at: &Timestamp) -> TestResult<AdapterResult> {
    let new_head_pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Github,
        number: 1,
        title: "Updated PR after stop",
        destination_branch: Some("main"),
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("b".repeat(40))?,
        author: PR_AUTHOR,
        updated_at: at.clone(),
        requested_reviewers: Some(vec![ActorId::parse(ACTOR)?]),
        review_viewer: None,
    })?;
    let other_pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Github,
        number: 3,
        title: "Separate review request",
        destination_branch: Some("main"),
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("c".repeat(40))?,
        author: PR_AUTHOR,
        updated_at: at.clone(),
        requested_reviewers: Some(vec![ActorId::parse(ACTOR)?]),
        review_viewer: None,
    })?;
    Ok(adapter(
        AdapterId::Github,
        at.clone(),
        vec![new_head_pr, other_pr],
        Vec::new(),
    )?)
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> TestResult<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn init_real_linked_worktree(fixture: &Fixture) -> TestResult<(PathBuf, PathBuf, CommitSha)> {
    let remote = fixture.dir.join("remote.git");
    let primary = fixture.dir.join("real-primary");
    let linked = fixture.dir.join("real-linked");
    std::fs::create_dir_all(&remote)?;
    std::fs::create_dir_all(&primary)?;
    run_git(&remote, &["init", "--bare"])?;
    run_git(&primary, &["init", "-b", "main"])?;
    run_git(
        &primary,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    )?;
    std::fs::write(primary.join("README.md"), "base\n")?;
    run_git(&primary, &["add", "README.md"])?;
    run_git(&primary, &["commit", "-m", "initial"])?;
    run_git(&primary, &["push", "-u", "origin", "main"])?;
    run_git(
        &primary,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            &linked.to_string_lossy(),
            "main",
        ],
    )?;
    std::fs::write(linked.join("review.txt"), "feature change\n")?;
    run_git(&linked, &["add", "review.txt"])?;
    run_git(&linked, &["commit", "-m", "feature commit"])?;
    run_git(&linked, &["push", "-u", "origin", BRANCH])?;
    let head = CommitSha::parse(run_git(&linked, &["rev-parse", "HEAD"])?)?;
    run_git(
        &primary,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://bitbucket.org/{REPO}.git"),
        ],
    )?;
    Ok((primary, linked, head))
}

#[test]
fn explicitly_stopped_bitbucket_review_closes_idle_workspace_without_completion_seq() -> TestResult
{
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = fixture.git.head.clone();
    let (decision_id, event) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
    fixture.save_and_release()?;

    let withdrawn = bitbucket_open_pr(
        "2026-01-02T03:05:00Z",
        2,
        head,
        Some(Vec::new()),
        Some(Vec::new()),
    )?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Idle,
        None,
        withdrawn.clone(),
    )?;

    assert_eq!(
        fixture
            .state
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    assert!(fixture.state.planning().executions.is_empty());
    assert!(
        !fixture
            .state
            .planning()
            .direct_reviews
            .get(&event)
            .ok_or("direct review")?
            .verdict_observed
    );

    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    fixture.adapters = vec![withdrawn];
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;

    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert!(fixture.git.tree.is_dir());
    assert_eq!(fixture.outcomes()?, ["closed:review_stopped"]);

    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    Ok(())
}

#[test]
fn explicitly_stopped_github_review_closes_and_releases_slot_for_fresh_review_after_reload()
-> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let repo = RepositoryId::parse(REPO)?;
    fixture
        .policy
        .repositories
        .get_mut(&repo)
        .ok_or("repo rule")?
        .active_cap = Some(1);
    let head = fixture.git.head.clone();
    let (decision_id, event) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Github, 1, ACTOR, true)?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;
    fixture.save_and_release()?;

    let withdrawn = github_open_pr("2026-01-02T03:05:00Z", 1, head, Some(Vec::new()))?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Idle,
        None,
        withdrawn.clone(),
    )?;

    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    fixture.adapters = vec![withdrawn];
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[])?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_stopped"]);

    let fresh_at = Timestamp::parse("2026-01-02T14:06:00Z")?;
    let source = StubAdapter::ok(fresh_github_review_requests(&fresh_at)?);
    let report = execute_run_pass(
        &fixture.store,
        fresh_at,
        &StaticHerdr::from_snapshot(empty_herdr_snapshot()?),
        &[&source],
        &StubCodexbar::codex_eligible(),
        &DirectPlanOnlyDispatcher,
        RunPassOptions {
            planning: &fixture.policy,
            cleanup: None,
            self_update: None,
            policy: &WakeupPolicy::default(),
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
        },
    )?;

    let reloaded = fixture.store.load_state()?.ok_or("reloaded after fresh")?;
    assert_eq!(
        reloaded
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    assert!(
        !reloaded
            .planning()
            .direct_reviews
            .get(&event)
            .ok_or("stopped review")?
            .verdict_observed
    );
    assert!(!report.pending_decisions.contains(&decision_id));
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.capacity.active.used, 0);
    assert!(plan.selected().any(
        |candidate| candidate.work_id == "pr:github:example/service#1"
            || candidate.work_id == "pr:github:example/service#3"
    ));
    Ok(())
}

#[test]
fn real_git_linked_worktree_and_branches_are_retained_when_stopped_review_workspace_closes()
-> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let (primary, linked, head) = init_real_linked_worktree(&fixture)?;
    fixture.git.head = head.clone();
    if let Some(record) = fixture
        .state
        .planning_mut()
        .session_cleanups
        .get_mut("terminal-1")
        && let Some(launch) = record.launch.as_mut()
    {
        launch.checkout = linked.clone();
    }
    if let Some(workspace) = fixture.herdr.workspaces.get_mut().first_mut()
        && let Some(worktree) = workspace.worktree.as_mut()
    {
        worktree.checkout_path = linked.clone();
    }

    let (decision_id, _) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
    fixture.save_and_release()?;

    let withdrawn = bitbucket_open_pr(
        "2026-01-02T03:05:00Z",
        2,
        head,
        Some(Vec::new()),
        Some(Vec::new()),
    )?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Idle,
        None,
        withdrawn.clone(),
    )?;
    assert_eq!(
        fixture
            .state
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );

    let real_git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };
    fixture.adapters = vec![withdrawn];
    let lock = fixture.lock()?;
    let snapshot = Fixture::snapshot_with_seq(AgentStatus::Idle, false, None)?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot: &snapshot,
            adapters: &fixture.adapters,
            sources: &[&Bitbucket],
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &real_git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;

    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_stopped"]);
    assert!(
        linked.is_dir(),
        "linked worktree directory must be retained"
    );
    assert_eq!(
        run_git(&linked, &["rev-parse", "--abbrev-ref", "HEAD"])?,
        BRANCH
    );
    let branches = run_git(&primary, &["branch", "--list", BRANCH])?;
    assert!(branches.contains(BRANCH), "branch must be retained");
    Ok(())
}

#[test]
fn workflow_dispatcher_does_not_retry_or_claim_verdict_for_stopped_review() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = fixture.git.head.clone();
    let (decision_id, event) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
    fixture.save_and_release()?;

    let dispatcher = super::completion_confirm::recovery_dispatcher(&fixture, 300)?;
    let still_assigned = bitbucket_open_pr(
        "2026-01-02T03:05:00Z",
        2,
        head,
        Some(vec![ActorId::parse("forge-bot")?]),
        None,
    )?;
    let prs: Vec<_> = still_assigned.pull_requests().iter().collect();
    let snapshot = Fixture::snapshot_with_seq(AgentStatus::Idle, false, None)?;
    dispatcher.reconcile_direct_reviews(
        &mut fixture.state,
        &prs,
        &fixture.policy,
        &snapshot,
        &Timestamp::parse("2026-01-02T03:05:00Z")?,
    )?;

    assert_eq!(
        fixture
            .state
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Sent)
    );
    assert!(
        !fixture
            .state
            .planning()
            .direct_reviews
            .get(&event)
            .ok_or("direct review")?
            .verdict_observed
    );
    assert!(fixture.state.planning().step_results.is_empty());
    Ok(())
}
