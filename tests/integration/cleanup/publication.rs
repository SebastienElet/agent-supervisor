use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, Forge, HerdrId, NonEmptyText, PullRequestState, RepositoryId, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Priority, Readiness, Reason, StepTrigger,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::plan::{PlanSnapshot, plan};
use agent_supervisor_store::{
    planning::CompletionConfirmation,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext, RunMode,
    },
};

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

#[test]
fn in_review_without_pr_closes_only_after_transition_with_distinct_reason() -> TestResult {
    let transition = Timestamp::parse("2026-01-02T03:04:04Z")?;
    let completed = Timestamp::parse(NOW)?;
    let later = Timestamp::parse("2026-01-02T03:04:06Z")?;

    let mut closes = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let ticket = ticket_at_time(&closes.linear_ticket("in_review")?, transition)?;
    closes.adapters = vec![
        adapter(AdapterId::Bitbucket, completed.clone(), vec![], vec![])?,
        adapter(AdapterId::Linear, completed.clone(), vec![], vec![ticket])?,
    ];
    closes.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(closes.outcomes()?, ["closed:ticket_in_review"]);
    assert_eq!(
        closes.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    let saved = closes.store.load_state()?.ok_or("state")?;
    assert!(!saved.planning().ticket_start_already_closed(&closes.work));

    for (state, updated_at, expected) in [
        (
            "in_review",
            completed.clone(),
            "skipped:work_not_published_or_completed",
        ),
        (
            "in_review",
            later,
            "skipped:work_not_published_or_completed",
        ),
        (
            "in_progress",
            Timestamp::parse("2026-01-02T03:04:04Z")?,
            "skipped:work_not_published_or_completed",
        ),
        (
            "todo",
            Timestamp::parse("2026-01-02T03:04:04Z")?,
            "skipped:work_not_published_or_completed",
        ),
    ] {
        let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
        let ticket = ticket_at_time(&fixture.linear_ticket(state)?, updated_at)?;
        fixture.adapters = vec![
            adapter(AdapterId::Bitbucket, completed.clone(), vec![], vec![])?,
            adapter(AdapterId::Linear, completed.clone(), vec![], vec![ticket])?,
        ];
        fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
        assert_eq!(fixture.outcomes()?, [expected], "state={state}");
        assert!(fixture.herdr.closed.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn in_review_without_pr_keeps_workspace_open_for_unpushed_draft_or_degraded_forge() -> TestResult {
    let transition = Timestamp::parse("2026-01-02T03:04:04Z")?;
    let completed = Timestamp::parse(NOW)?;

    let mut unpushed = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let ticket = ticket_at_time(&unpushed.linear_ticket("in_review")?, transition.clone())?;
    unpushed.git.pushed = false;
    unpushed.adapters = vec![
        adapter(AdapterId::Bitbucket, completed.clone(), vec![], vec![])?,
        adapter(AdapterId::Linear, completed.clone(), vec![], vec![ticket])?,
    ];
    unpushed.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(unpushed.outcomes()?, ["skipped:unpushed_commits"]);
    assert!(unpushed.herdr.closed.borrow().is_empty());

    let mut with_draft_pr = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let ticket = ticket_at_time(
        &with_draft_pr.linear_ticket("in_review")?,
        transition.clone(),
    )?;
    let draft = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Draft PR",
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: true,
        head_sha: with_draft_pr.git.head.clone(),
        author: "forge-bot",
        updated_at: completed.clone(),
        requested_reviewers: None,
        review_viewer: None,
    })?;
    with_draft_pr.adapters = vec![
        adapter(AdapterId::Bitbucket, completed.clone(), vec![draft], vec![])?,
        adapter(AdapterId::Linear, completed.clone(), vec![], vec![ticket])?,
    ];
    with_draft_pr.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(
        with_draft_pr.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );
    assert!(with_draft_pr.herdr.closed.borrow().is_empty());

    let mut degraded_forge = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let ticket = ticket_at_time(&degraded_forge.linear_ticket("in_review")?, transition)?;
    degraded_forge.adapters = vec![adapter(AdapterId::Linear, completed, vec![], vec![ticket])?];
    degraded_forge.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(
        degraded_forge.outcomes()?,
        ["skipped:work_not_published_or_completed"]
    );
    assert!(degraded_forge.herdr.closed.borrow().is_empty());
    Ok(())
}

#[test]
fn merged_impl_pr_on_open_ticket_closes_without_cancelling_post_merge_validation() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let time = Timestamp::parse(NOW)?;
    let ticket = fixture.linear_ticket("in_progress")?;
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Merged implementation",
        destination_branch: Some("develop"),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha: fixture.git.head.clone(),
        author: "forge-bot",
        updated_at: time.clone(),
        requested_reviewers: None,
        review_viewer: None,
    })?;
    fixture.adapters = vec![
        adapter(AdapterId::Bitbucket, time.clone(), vec![pr], vec![])?,
        adapter(
            AdapterId::Linear,
            time.clone(),
            vec![],
            vec![ticket.clone()],
        )?,
    ];
    fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?
        .completion = Some(CompletionConfirmation {
        observed_at: Timestamp::parse("2026-01-02T03:04:05Z")?,
        completion_seq: 1,
        confirmed: true,
    });
    let pmv_id = DecisionId::parse("post-merge-validation-1")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            pmv_id.clone(),
            DecisionKind::parse("post_merge_validation")?,
            vec![ticket.event_id()],
            NonEmptyText::parse("Explicit post-merge validation requested for DEMO-1")?,
            Timestamp::parse("2026-01-02T03:04:02Z")?,
        )?)?;
    fixture.state.set_decision_human_context(
        &pmv_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: None,
        },
    )?;
    fixture.state.await_decision_human(
        &pmv_id,
        Timestamp::parse("2026-01-02T03:04:03Z")?,
        NonEmptyText::parse("Waiting for post-merge validation slot")?,
    )?;

    fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_merged"]);
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    let saved = fixture.store.load_state()?.ok_or("state")?;
    let pmv = saved
        .active_decision(&pmv_id)
        .ok_or("post_merge_validation must remain active")?;
    assert_eq!(pmv.status(), DecisionStatus::AwaitingHuman);
    assert!(saved.historical_decision(&pmv_id).is_none());

    let snapshot = PlanSnapshot {
        candidates: vec![post_merge_candidate(&fixture.work, &time)?],
        workload: Vec::new(),
        quota_used_percent: Some(10.0),
        default_provider_pool: None,
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
    };
    let result = plan(&snapshot, &fixture.policy, saved.planning(), &time)?;
    assert!(matches!(result.items.as_slice(), [item] if item.reason == Reason::Selected));
    Ok(())
}

fn post_merge_candidate(work_id: &str, time: &Timestamp) -> TestResult<Candidate> {
    Ok(Candidate {
        id: "post-merge-start".to_owned(),
        work_id: work_id.to_owned(),
        repository: Some(RepositoryId::parse(REPO)?),
        human_request: None,
        trigger: StepTrigger::PostMergeValidation,
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Resume,
        issue: true,
        resume_authorized: true,
        priority: Priority::P2,
        queued_at: time.clone(),
        author: Some(ACTOR.to_owned()),
        assignees: vec![ACTOR.to_owned()],
        labels: vec!["post-merge-validation".to_owned()],
        open: true,
        linked_pr: false,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    })
}

fn ticket_at_time(
    ticket: &agent_supervisor_domain::Ticket,
    updated_at: Timestamp,
) -> TestResult<agent_supervisor_domain::Ticket> {
    Ok(agent_supervisor_domain::Ticket::new(
        agent_supervisor_domain::TicketInput {
            scheduling: ticket.scheduling().clone(),
            tracker: ticket.tracker(),
            id: ticket.id().clone(),
            key: ticket.key().clone(),
            title: ticket.title().clone(),
            state: ticket.state().clone(),
            updated_at,
            coordinator: ticket.coordinator().cloned(),
            has_open_pull_request: ticket.has_open_pull_request(),
            comments: ticket.comments().to_vec(),
        },
    )?)
}
