use agent_supervisor_domain::{Forge, HerdrId, PullRequestState};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, RunMode};

use super::{
    fixture::Fixture,
    ports::{ACTOR, TestResult},
    review_merge::{
        PR_AUTHOR, github_adapter_with_pr, run_reconcile_only_pass, seed_direct_review,
    },
};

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
