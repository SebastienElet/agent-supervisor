use agent_supervisor_domain::{Forge, HerdrId};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::store::{DecisionStatus, RunMode};

use super::{
    fixture::Fixture,
    ports::{ACTOR, TestResult},
    review_merge::{PR_AUTHOR, seed_and_reconcile_merged_review, seed_direct_review},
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
    let (decision_id, merged_adapter) =
        seed_and_reconcile_merged_review(&mut fixture, ACTOR, AgentStatus::Done, Some(1))?;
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
