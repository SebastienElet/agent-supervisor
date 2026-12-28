use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, CommitSha, EventId, Forge, HerdrId, NonEmptyText,
    PullRequest, PullRequestInput, PullRequestKey, PullRequestNumber, PullRequestState,
    RepositoryId, Timestamp,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::{
    herdr::{HerdrError, HerdrSnapshot},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::run::{
    AdapterSource, BlockedConfig, DisabledWakeupDispatcher, HerdrSource, RunError, RunPassOptions,
    execute_run_pass,
};
use agent_supervisor_store::{
    planning::DirectReview,
    session_events::SessionEventConfig,
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel},
};

use super::*;

const PR_AUTHOR: &str = "contributor";

struct StaticHerdr(HerdrSnapshot);

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

struct StaticAdapter(AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _: Option<&agent_supervisor_domain::ApiConsumption>,
        _: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct NoQuota;

impl CodexbarRunner for NoQuota {
    fn run_usage(&self, _: Provider) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("quota unavailable".to_owned()))
    }

    fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("quota unavailable".to_owned()))
    }
}

fn seed_direct_review(
    fixture: &mut Fixture,
    forge: Forge,
    pr_number: u64,
    reviewer: &str,
    head_sha: CommitSha,
    status: DecisionStatus,
) -> TestResult<(DecisionId, EventId)> {
    let pr = PullRequestKey::new(
        forge,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(pr_number)?,
    );
    let event = EventId::PullRequestHead { pr, head_sha };
    let decision_id = DecisionId::parse("review-launch")?;
    let launched_at = Timestamp::parse("2026-01-02T03:00:00Z")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            decision_id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![event.clone()],
            NonEmptyText::parse("Review requested")?,
            launched_at.clone(),
        )?)?;
    fixture.state.mark_decision_sent_via(
        &decision_id,
        launched_at.clone(),
        DeliveryChannel::Direct,
    )?;
    match status {
        DecisionStatus::Sent => {}
        DecisionStatus::Handled => {
            fixture.state.mark_direct_decision_completed(
                &decision_id,
                launched_at,
                NonEmptyText::parse("Review verdict observed on the reviewed head")?,
            )?;
        }
        DecisionStatus::Obsolete => {
            fixture.state.mark_decision_obsolete(
                &decision_id,
                launched_at,
                NonEmptyText::parse("pull request is no longer open")?,
            )?;
        }
        DecisionStatus::Pending | DecisionStatus::Claimed | DecisionStatus::AwaitingHuman => {
            return Err(format!("unsupported test review status: {status:?}").into());
        }
    }
    fixture.state.planning_mut().direct_reviews.insert(
        event.clone(),
        DirectReview {
            reviewer: reviewer.to_owned(),
            attempts: 1,
            step_result: "steps.review.review.result".to_owned(),
            verdict_observed: status == DecisionStatus::Handled,
        },
    );
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?;
    execution.decision_id = decision_id.to_string();
    execution.expects_pr = false;
    Ok((decision_id, event))
}

fn github_adapter_with_pr(
    at: &str,
    state: PullRequestState,
    head: CommitSha,
    author: &str,
) -> TestResult<AdapterResult> {
    let time = Timestamp::parse(at)?;
    Ok(adapter(
        AdapterId::Github,
        time.clone(),
        vec![PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse(REPO)?,
            number: PullRequestNumber::new(1)?,
            title: NonEmptyText::parse("Contributor PR")?,
            source_branch: Some(NonEmptyText::parse(BRANCH)?),
            destination_branch: Some(NonEmptyText::parse("main")?),
            state,
            is_draft: false,
            head_sha: head,
            author: ActorId::parse(author)?,
            updated_at: time,
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            requested_reviewers: Some(Vec::new()),
            review_viewer: None,
            comments: Vec::new(),
            threads: Vec::new(),
            tasks: Vec::new(),
        })?],
        Vec::new(),
    )?)
}

fn run_reconcile_only_pass(
    fixture: &mut Fixture,
    at: &str,
    status: AgentStatus,
    completion_seq: Option<u64>,
    adapter_result: AdapterResult,
) -> TestResult {
    let snapshot = Fixture::snapshot_with_seq(status, false, completion_seq)?;
    let report = execute_run_pass(
        &fixture.store,
        Timestamp::parse(at)?,
        &StaticHerdr(snapshot),
        &[&StaticAdapter(adapter_result)],
        &NoQuota,
        &DisabledWakeupDispatcher,
        RunPassOptions {
            planning: &fixture.policy,
            cleanup: None,
            incidents: None,
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &WakeupPolicy::default(),
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            session_events: SessionEventConfig::default(),
        },
    )?;
    assert!(report.sent_decisions.is_empty());
    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    Ok(())
}

#[test]
fn verified_review_workspace_closes_when_someone_elses_pr_merges() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        head,
        DecisionStatus::Handled,
    )?;
    fixture.github_pr("MERGED", false, PR_AUTHOR)?;
    fixture.git.pushed = false;

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert!(fixture.git.tree.is_dir());
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    Ok(())
}

#[test]
fn merged_pr_reconciliation_preserves_review_cleanup_across_state_reload() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = fixture.git.head.clone();
    let (decision_id, _) = seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        head.clone(),
        DecisionStatus::Sent,
    )?;
    let lock = fixture.lock()?;
    lock.save_state(&fixture.state)?;
    lock.release()?;

    let merged_adapter = github_adapter_with_pr(
        "2026-01-02T03:05:00Z",
        PullRequestState::Merged,
        head,
        PR_AUTHOR,
    )?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Done,
        Some(1),
        merged_adapter.clone(),
    )?;

    assert_eq!(
        fixture
            .state
            .find_decision(&decision_id)
            .map(DecisionRecord::status),
        Some(DecisionStatus::Obsolete)
    );
    assert!(fixture.state.active_decision(&decision_id).is_none());
    assert!(fixture.state.planning().executions.is_empty());

    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    fixture.adapters = vec![merged_adapter];
    fixture.github_pr("MERGED", false, PR_AUTHOR)?;
    fixture.git.pushed = false;

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert!(fixture.git.tree.is_dir());
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);

    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    Ok(())
}

#[test]
fn non_review_workflow_retains_pull_request_author_check() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("MERGED", false, PR_AUTHOR)?;
    fixture.pass_done()?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:pull_request_owned_by_someone_else"]
    );
    Ok(())
}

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
    let lock = fixture.lock()?;
    lock.save_state(&fixture.state)?;
    lock.release()?;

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

    let dispatcher = completion_confirm::recovery_dispatcher(&fixture, 300)?;
    fixture.adapters = vec![merged_adapter];
    fixture.github_pr("MERGED", false, PR_AUTHOR)?;
    fixture.git.pushed = false;

    completion_confirm::run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:06:00Z",
        AgentStatus::Working,
        2,
        None,
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());

    completion_confirm::run_recovery_and_cleanup_pass(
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
    completion_confirm::run_recovery_and_cleanup_pass(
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
    completion_confirm::run_recovery_and_cleanup_pass(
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

#[test]
fn bitbucket_review_workspace_closes_for_verified_reviewer_on_merged_pr() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let time = Timestamp::parse(NOW)?;
    let head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Bitbucket,
        2,
        "forge-bot",
        head.clone(),
        DecisionStatus::Handled,
    )?;
    fixture.adapters = vec![adapter(
        AdapterId::Bitbucket,
        time.clone(),
        vec![PullRequest::new(PullRequestInput {
            forge: Forge::Bitbucket,
            repository: RepositoryId::parse(REPO)?,
            number: PullRequestNumber::new(2)?,
            title: NonEmptyText::parse("Contributor Bitbucket PR")?,
            source_branch: Some(NonEmptyText::parse(BRANCH)?),
            destination_branch: None,
            state: PullRequestState::Merged,
            is_draft: false,
            head_sha: head,
            author: ActorId::parse(PR_AUTHOR)?,
            updated_at: time,
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            requested_reviewers: None,
            review_viewer: Some(ActorId::parse("forge-bot")?),
            comments: Vec::new(),
            threads: Vec::new(),
            tasks: Vec::new(),
        })?],
        Vec::new(),
    )?];
    fixture.git.pushed = false;

    fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    Ok(())
}

#[test]
fn active_review_decision_without_verdict_keeps_open_pr_workspace_open() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = fixture.git.head.clone();
    seed_direct_review(
        &mut fixture,
        Forge::Github,
        1,
        ACTOR,
        head,
        DecisionStatus::Sent,
    )?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;

    fixture.pass_done()?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:pending_human_decision"]);
    Ok(())
}

#[test]
fn github_numeric_reviewer_id_verifies_authenticated_actor_id() -> TestResult {
    struct NumericIdGithub {
        prs: Vec<CleanupPullRequestSummary>,
        actor_id: Option<&'static str>,
    }

    impl CleanupForgePort for NumericIdGithub {
        fn authenticated_actor(&self) -> Result<ActorId, String> {
            ActorId::parse(ACTOR).map_err(|error| error.to_string())
        }

        fn authenticated_actor_id(&self) -> Result<Option<ActorId>, String> {
            self.actor_id
                .map(|id| ActorId::parse(id).map_err(|error| error.to_string()))
                .transpose()
        }

        fn view_issue(
            &self,
            _: &RepositoryId,
            _: PullRequestNumber,
        ) -> Result<CleanupIssue, String> {
            Err("unexpected view_issue".to_owned())
        }

        fn list_pull_requests_for_branch(
            &self,
            _: &RepositoryId,
            _: &str,
        ) -> Result<Vec<CleanupPullRequestSummary>, String> {
            Ok(self.prs.clone())
        }
    }

    for (actor_id, should_close) in [(Some("1001"), true), (Some("2002"), false), (None, false)] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let repo = RepositoryId::parse(REPO)?;
        fixture
            .policy
            .repositories
            .get_mut(&repo)
            .ok_or("repo rule")?
            .user = Some("1001".to_owned());
        let head = fixture.git.head.clone();
        seed_direct_review(
            &mut fixture,
            Forge::Github,
            1,
            "1001",
            head.clone(),
            DecisionStatus::Obsolete,
        )?;
        fixture.git.pushed = false;
        let github = NumericIdGithub {
            prs: vec![CleanupPullRequestSummary {
                number: PullRequestNumber::new(1)?,
                pull_request: CleanupPullRequest {
                    state: "MERGED".to_owned(),
                    is_draft: false,
                    author: CleanupAuthor {
                        login: ActorId::parse(PR_AUTHOR)?,
                    },
                    head_ref_name: BRANCH.to_owned(),
                    head_ref_oid: head,
                    is_cross_repository: false,
                },
            }],
            actor_id,
        };
        let lock = fixture.lock()?;
        let snapshot = Fixture::snapshot(AgentStatus::Done, false)?;
        run_with_ports(
            &lock,
            &mut fixture.state,
            &CleanupInputs {
                policy: &fixture.policy,
                snapshot: &snapshot,
                adapters: &fixture.adapters,
                sources: &[],
            },
            &CleanupPorts {
                github: &github,
                git: &fixture.git,
                herdr: &fixture.herdr,
            },
        )?;
        lock.release()?;
        if should_close {
            assert_eq!(
                fixture.herdr.closed.borrow().as_slice(),
                [HerdrId::parse("w1")?]
            );
            assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
        } else {
            assert!(fixture.herdr.closed.borrow().is_empty());
            assert_eq!(
                fixture.outcomes()?,
                ["skipped:pull_request_owned_by_someone_else"]
            );
        }
    }
    Ok(())
}
