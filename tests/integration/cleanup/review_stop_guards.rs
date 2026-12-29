use std::num::NonZeroU32;

use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CommitSha,
    ConsumptionUnit, ErrorCode, Forge, HerdrId, NonEmptyText, POLL_INTERVAL_CODE, PartialError,
    PartialErrorScope, PullRequestNumber, RepositoryId, ReviewerAssignment, SCHEMA_VERSION,
    Timestamp,
};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrSnapshot, HerdrSnapshotInput,
    SnapshotCounters,
};
use agent_supervisor_runtime::cleanup::{CleanupInputs, CleanupPorts, run_with_ports};
use agent_supervisor_store::store::{DecisionId, DecisionRecord, DecisionStatus, RunMode};

use super::{
    fixture::Fixture,
    ports::{Bitbucket, REPO, TestResult, adapter},
    review_merge::run_reconcile_only_pass,
    review_stop::{bitbucket_open_pr, seed_idle_unconfirmed_review},
};

fn bitbucket_with_error(
    pr_adapter: &AdapterResult,
    error: PartialError,
) -> TestResult<AdapterResult> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: pr_adapter.collected_at().clone(),
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: pr_adapter.pull_requests().to_vec(),
        tickets: Vec::new(),
        partial_errors: vec![error],
    })?)
}

fn withdrawn_bitbucket(head: CommitSha) -> TestResult<AdapterResult> {
    bitbucket_open_pr(
        "2026-01-02T03:05:00Z",
        2,
        head,
        Some(Vec::new()),
        Some(Vec::new()),
    )
}

fn run_cleanup_with_snapshot(fixture: &mut Fixture, snapshot: &HerdrSnapshot) -> TestResult {
    let lock = fixture.lock()?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot,
            adapters: &fixture.adapters,
            sources: &[&Bitbucket],
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &fixture.git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    Ok(())
}

fn assert_unverified_withdrawal_case(
    label: &str,
    stays_sent: bool,
    build_adapter: impl FnOnce(CommitSha) -> TestResult<AdapterResult>,
) -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = fixture.git.head.clone();
    let (decision_id, _) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
    fixture.save_and_release()?;

    let incomplete = build_adapter(head)?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Idle,
        None,
        incomplete.clone(),
    )?;
    if stays_sent {
        assert_eq!(
            fixture
                .state
                .find_decision(&decision_id)
                .map(DecisionRecord::status),
            Some(DecisionStatus::Sent),
            "case `{label}` must not reconcile stopped review without verified withdrawal"
        );
    }

    fixture.adapters = vec![incomplete];
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert!(
        fixture.herdr.closed.borrow().is_empty(),
        "case `{label}` must keep workspace open"
    );
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:review_withdrawal_unverified"],
        "case `{label}` must report withdrawal unverified"
    );
    Ok(())
}

fn assert_binding_change_case(
    expected_outcome: &str,
    mutate: impl FnOnce(&mut Fixture, &agent_supervisor_domain::EventId) -> TestResult,
) -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = fixture.git.head.clone();
    let (_, event) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
    mutate(&mut fixture, &event)?;
    fixture.adapters = vec![withdrawn_bitbucket(head)?];
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, [expected_outcome]);
    Ok(())
}

#[test]
fn idle_agent_without_explicit_stop_never_closes_workspace_even_after_withdrawal() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = fixture.git.head.clone();
    let (decision_id, _) =
        seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", false)?;
    fixture.save_and_release()?;

    let withdrawn = withdrawn_bitbucket(head)?;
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
        Some(DecisionStatus::Sent)
    );

    fixture.adapters = vec![withdrawn];
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:completion_unconfirmed"]);
    Ok(())
}

#[test]
fn unverified_withdrawal_and_incomplete_forge_reads_keep_stopped_workspace_open() -> TestResult {
    assert_unverified_withdrawal_case("still_in_requested_reviewers", true, |head| {
        bitbucket_open_pr(
            "2026-01-02T03:05:00Z",
            2,
            head,
            Some(vec![ActorId::parse("forge-bot")?]),
            None,
        )
    })?;
    assert_unverified_withdrawal_case("still_in_reviewer_assignments", true, |head| {
        bitbucket_open_pr(
            "2026-01-02T03:05:00Z",
            2,
            head,
            Some(Vec::new()),
            Some(vec![ReviewerAssignment {
                aliases: vec![ActorId::parse("forge-bot")?],
                login: None,
            }]),
        )
    })?;
    assert_unverified_withdrawal_case("missing_reviewer_lists", true, |head| {
        bitbucket_open_pr("2026-01-02T03:05:00Z", 2, head, None, None)
    })?;
    assert_unverified_withdrawal_case("degraded_adapter_scope", true, |head| {
        let base = withdrawn_bitbucket(head)?;
        bitbucket_with_error(
            &base,
            PartialError::new(
                PartialErrorScope::Adapter,
                None,
                NonEmptyText::parse("incomplete forge read")?,
            ),
        )
    })?;
    assert_unverified_withdrawal_case("degraded_pr_missing", true, |_| {
        let empty = adapter(
            AdapterId::Bitbucket,
            Timestamp::parse("2026-01-02T03:05:00Z")?,
            Vec::new(),
            Vec::new(),
        )?;
        bitbucket_with_error(
            &empty,
            PartialError::new(
                PartialErrorScope::PullRequest {
                    forge: Forge::Bitbucket,
                    repository: RepositoryId::parse(REPO)?,
                    number: PullRequestNumber::new(2)?,
                },
                None,
                NonEmptyText::parse("timeout reading pull request")?,
            ),
        )
    })?;
    assert_unverified_withdrawal_case("poll_interval_skipped", true, |head| {
        let base = withdrawn_bitbucket(head)?;
        bitbucket_with_error(
            &base,
            PartialError::new(
                PartialErrorScope::Adapter,
                Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
                NonEmptyText::parse("poll interval active")?,
            ),
        )
    })?;
    assert_unverified_withdrawal_case("pr_absent_from_adapter", false, |_| {
        Ok(adapter(
            AdapterId::Bitbucket,
            Timestamp::parse("2026-01-02T03:05:00Z")?,
            Vec::new(),
            Vec::new(),
        )?)
    })
}

#[test]
fn active_and_non_quiescent_sessions_keep_stopped_workspace_open() -> TestResult {
    for (status, expected) in [
        (AgentStatus::Working, "skipped:agent_working"),
        (AgentStatus::Blocked, "skipped:agent_blocked"),
        (AgentStatus::Unknown, "skipped:agent_unknown"),
    ] {
        let mut fixture = Fixture::new(
            RunMode::Live,
            Forge::Bitbucket,
            "pr:bitbucket:example/service#2",
        )?;
        let head = fixture.git.head.clone();
        let (decision_id, _) =
            seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
        fixture
            .herdr
            .workspaces
            .get_mut()
            .first_mut()
            .ok_or("workspace")?
            .agent_status = status;
        fixture.save_and_release()?;

        let withdrawn = withdrawn_bitbucket(head)?;
        run_reconcile_only_pass(
            &mut fixture,
            "2026-01-02T03:05:00Z",
            status,
            None,
            withdrawn.clone(),
        )?;
        assert_eq!(
            fixture
                .state
                .find_decision(&decision_id)
                .map(DecisionRecord::status),
            Some(DecisionStatus::Sent)
        );
        fixture.adapters = vec![withdrawn];
        fixture.pass_with_seq(status, false, None, &[&Bitbucket])?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert_eq!(fixture.outcomes()?, [expected]);
    }
    Ok(())
}

#[test]
fn unresolved_and_ambiguous_workspaces_keep_stopped_workspace_open() -> TestResult {
    let mut unresolved = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = unresolved.git.head.clone();
    seed_idle_unconfirmed_review(&mut unresolved, Forge::Bitbucket, 2, "forge-bot", true)?;
    unresolved.adapters = vec![withdrawn_bitbucket(head.clone())?];
    unresolved.pass_with_seq(AgentStatus::Idle, true, None, &[&Bitbucket])?;
    assert!(unresolved.herdr.closed.borrow().is_empty());
    assert_eq!(unresolved.outcomes()?, ["skipped:workspace_unknown"]);

    let mut sibling_agent = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    seed_idle_unconfirmed_review(&mut sibling_agent, Forge::Bitbucket, 2, "forge-bot", true)?;
    sibling_agent.adapters = vec![withdrawn_bitbucket(head.clone())?];
    let mk_agent = |terminal: &str, pane: &str| -> TestResult<AgentSnapshot> {
        Ok(AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse(terminal)?,
            workspace_id: HerdrId::parse("w1")?,
            tab_id: HerdrId::parse("w1:t1")?,
            pane_id: HerdrId::parse(pane)?,
            status: AgentStatus::Idle,
            agent: Some(NonEmptyText::parse("codex")?),
            focused: false,
            revision: 1,
            state_change_seq: 1,
            completion_seq: None,
            repository: None,
            issue_key: None,
        }))
    };
    let multi_agent_snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("test")?,
        protocol: NonZeroU32::MIN,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 2,
            agents: 2,
            idle: 2,
            working: 0,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: vec![
            mk_agent("terminal-1", "w1:p1")?,
            mk_agent("terminal-2", "w1:p2")?,
        ],
        active_issue_sessions: Vec::new(),
    })?;
    run_cleanup_with_snapshot(&mut sibling_agent, &multi_agent_snapshot)?;
    assert!(sibling_agent.herdr.closed.borrow().is_empty());
    assert_eq!(
        sibling_agent.outcomes()?,
        ["skipped:workspace_contains_other_panes"]
    );

    let mut extra_pane = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    seed_idle_unconfirmed_review(&mut extra_pane, Forge::Bitbucket, 2, "forge-bot", true)?;
    extra_pane
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .pane_count = 2;
    extra_pane.adapters = vec![withdrawn_bitbucket(head)?];
    extra_pane.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert!(extra_pane.herdr.closed.borrow().is_empty());
    assert_eq!(
        extra_pane.outcomes()?,
        ["skipped:workspace_contains_other_panes"]
    );
    Ok(())
}

#[test]
fn binding_changes_keep_stopped_workspace_open() -> TestResult {
    assert_binding_change_case("skipped:review_stop_binding_changed", |fixture, event| {
        fixture
            .state
            .planning_mut()
            .direct_reviews
            .get_mut(event)
            .ok_or("review")?
            .stopped
            .as_mut()
            .ok_or("stop")?
            .terminal_id = HerdrId::parse("terminal-other")?;
        Ok(())
    })?;
    assert_binding_change_case("skipped:review_stop_binding_changed", |fixture, event| {
        fixture
            .state
            .planning_mut()
            .direct_reviews
            .get_mut(event)
            .ok_or("review")?
            .stopped
            .as_mut()
            .ok_or("stop")?
            .decision_id = DecisionId::parse("other-review-decision")?;
        Ok(())
    })?;
    assert_binding_change_case("skipped:workspace_ownership_unverified", |fixture, _| {
        fixture
            .state
            .planning_mut()
            .session_cleanups
            .get_mut("terminal-1")
            .ok_or("cleanup")?
            .launch = None;
        Ok(())
    })?;
    assert_binding_change_case("skipped:workspace_unknown", |fixture, _| {
        fixture
            .state
            .planning_mut()
            .session_cleanups
            .get_mut("terminal-1")
            .ok_or("cleanup")?
            .launch
            .as_mut()
            .ok_or("launch")?
            .root_pane = HerdrId::parse("w1:p9")?;
        Ok(())
    })?;
    assert_binding_change_case("skipped:locked_or_changed_worktree", |fixture, _| {
        fixture
            .state
            .planning_mut()
            .session_cleanups
            .get_mut("terminal-1")
            .ok_or("cleanup")?
            .launch
            .as_mut()
            .ok_or("launch")?
            .branch = "other-branch".to_owned();
        Ok(())
    })
}

#[test]
fn dirty_and_unpushed_checkouts_keep_stopped_workspace_open_until_clean_and_pushed() -> TestResult {
    let mut fixture = Fixture::new(
        RunMode::Live,
        Forge::Bitbucket,
        "pr:bitbucket:example/service#2",
    )?;
    let head = fixture.git.head.clone();
    seed_idle_unconfirmed_review(&mut fixture, Forge::Bitbucket, 2, "forge-bot", true)?;
    fixture.save_and_release()?;

    let withdrawn = withdrawn_bitbucket(head)?;
    run_reconcile_only_pass(
        &mut fixture,
        "2026-01-02T03:05:00Z",
        AgentStatus::Idle,
        None,
        withdrawn.clone(),
    )?;
    fixture.adapters = vec![withdrawn];

    fixture.git.clean = false;
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:dirty_worktree"]);

    fixture.git.clean = true;
    fixture.git.pushed = false;
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:dirty_worktree", "skipped:unpushed_commits"]
    );

    fixture.state = fixture.store.load_state()?.ok_or("reloaded state")?;
    fixture.git.pushed = true;
    fixture.pass_with_seq(AgentStatus::Idle, false, None, &[&Bitbucket])?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("closed:review_stopped")
    );
    Ok(())
}
