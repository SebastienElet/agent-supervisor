use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, Forge, HerdrId, PullRequestState, RepositoryId, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, Reason, StepTrigger,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::plan::{PlanSnapshot, plan};
use agent_supervisor_store::store::RunMode;

use super::{
    fixture::Fixture,
    ports::{
        ACTOR, Bitbucket, LEGACY_NAME, Linear, NOW, PrFixtureSpec, REPO, TestResult, adapter,
        make_pull_request,
    },
};

#[test]
fn ready_and_merged_prs_close_once_and_leave_checkout() -> TestResult {
    for (pr_state, pushed, outcome) in [
        ("OPEN", true, "closed:pull_request_ready"),
        ("MERGED", false, "closed:pull_request_merged"),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr(pr_state, false, ACTOR)?;
        fixture.git.pushed = pushed;
        fixture.pass_done()?;
        fixture.state = fixture.store.load_state()?.ok_or("lost state")?;
        fixture.pass_done()?;
        assert_eq!(
            fixture.herdr.closed.borrow().as_slice(),
            [HerdrId::parse("w1")?]
        );
        assert!(fixture.git.tree.is_dir());
        assert_eq!(fixture.outcomes()?, [outcome]);
    }
    Ok(())
}

#[test]
fn completed_linear_ticket_closes_even_if_no_longer_polled() -> TestResult {
    for legacy in [false, true] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        if legacy {
            fixture.make_legacy(LEGACY_NAME, "DEMO-1")?;
        }
        fixture.adapters.push(adapter(
            AdapterId::Linear,
            Timestamp::parse(NOW)?,
            Vec::new(),
            Vec::new(),
        )?);
        let source = Linear(fixture.linear_ticket("done")?);
        fixture.pass(AgentStatus::Done, false, &[&source])?;
        assert_eq!(fixture.outcomes()?, ["closed:ticket_completed"]);
    }
    Ok(())
}

#[test]
fn completed_github_issue_is_read_outside_open_issue_snapshot() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "example/service#1")?;
    fixture.pass_done()?;
    assert_eq!(fixture.outcomes()?, ["closed:ticket_completed"]);
    Ok(())
}

#[test]
fn ready_bitbucket_pr_closes_idle_linear_workspace() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let time = Timestamp::parse(NOW)?;
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Example PR",
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: fixture.git.head.clone(),
        author: "forge-bot",
        updated_at: time.clone(),
        requested_reviewers: None,
        review_viewer: None,
    })?;
    fixture.adapters = vec![
        adapter(AdapterId::Bitbucket, time.clone(), vec![pr], Vec::new())?,
        adapter(
            AdapterId::Linear,
            time.clone(),
            Vec::new(),
            vec![fixture.linear_ticket("in_progress")?],
        )?,
    ];
    fixture.pass(AgentStatus::Idle, false, &[&Bitbucket])?;
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
    let mut state = fixture.store.load_state()?.ok_or("lost state")?;
    state.planning_mut().executions.clear();
    let candidate = Candidate {
        id: "another-start".to_owned(),
        work_id: fixture.work.clone(),
        repository: Some(RepositoryId::parse(REPO)?),
        human_request: None,
        trigger: StepTrigger::Automatic,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::LinearIssue,
        issue: true,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: time.clone(),
        author: Some(ACTOR.to_owned()),
        assignees: vec![ACTOR.to_owned()],
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    };
    let snapshot = PlanSnapshot {
        candidates: vec![candidate],
        workload: Vec::new(),
        quota_used_percent: Some(10.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
    };
    let result = plan(&snapshot, &fixture.policy, state.planning(), &time)?;
    assert!(matches!(result.items.as_slice(), [item] if item.reason == Reason::Handled));
    assert_eq!(result.capacity.active.used, 0);
    Ok(())
}
