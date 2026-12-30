use agent_supervisor_domain::{
    AdapterId, Forge, HerdrId, NonEmptyText, PullRequestState, Timestamp,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::{
    planning::CompletionConfirmation,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext, RunMode,
    },
};

use super::{
    fixture::Fixture,
    ports::{Bitbucket, NOW, PrFixtureSpec, TestResult, adapter, make_pull_request},
};

const EARLIER: &str = "2026-01-02T03:04:01Z";
const LATER: &str = "2026-01-02T03:04:03Z";
const DELIVERED: &str = "Le travail est entièrement livré sur develop par la PR fusionnée. Ticket en validation post-fusion.";

fn setup(kind: &str, question: Option<&str>, created: &str, sequence: u64) -> TestResult<Fixture> {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let ticket = fixture.linear_ticket("in_progress")?;
    fixture.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?
        .completion = Some(CompletionConfirmation {
        observed_at: Timestamp::parse(LATER)?,
        completion_seq: sequence,
        confirmed: true,
    });
    let launch = DecisionId::parse("agent-launch")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            launch.clone(),
            DecisionKind::parse("issue_start")?,
            vec![ticket.event_id()],
            NonEmptyText::parse("Launch agent")?,
            Timestamp::parse("2026-01-02T03:04:00Z")?,
        )?)?;
    fixture.state.mark_direct_decision_completed(
        &launch,
        Timestamp::parse(NOW)?,
        NonEmptyText::parse("Agent launched")?,
    )?;
    add_decision(&mut fixture, "operator-decision", kind, question, created)?;
    Ok(fixture)
}

fn add_decision(
    fixture: &mut Fixture,
    id: &str,
    kind: &str,
    question: Option<&str>,
    created: &str,
) -> TestResult {
    let id = DecisionId::parse(id)?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse(kind)?,
            vec![fixture.linear_ticket("in_progress")?.event_id()],
            NonEmptyText::parse("Operator notification")?,
            Timestamp::parse(created)?,
        )?)?;
    fixture.state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: question.map(NonEmptyText::parse).transpose()?,
        },
    )?;
    fixture.state.await_decision_human(
        &id,
        Timestamp::parse(NOW)?,
        NonEmptyText::parse("Awaiting the operator")?,
    )?;
    Ok(())
}

fn add_ready_pr(fixture: &mut Fixture, draft: bool) -> TestResult {
    let pr = make_pull_request(PrFixtureSpec {
        forge: Forge::Bitbucket,
        number: 2,
        title: "Example PR",
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: draft,
        head_sha: fixture.git.head.clone(),
        author: "forge-bot",
        updated_at: Timestamp::parse(NOW)?,
        requested_reviewers: None,
        review_viewer: None,
    })?;
    *fixture.adapters.first_mut().ok_or("Bitbucket adapter")? = adapter(
        AdapterId::Bitbucket,
        Timestamp::parse(NOW)?,
        vec![pr],
        Vec::new(),
    )?;
    Ok(())
}

#[test]
fn older_question_with_later_completion_and_ready_pr_closes() -> TestResult {
    let mut fixture = setup("agent_question", Some("Which option?"), EARLIER, 1)?;
    add_ready_pr(&mut fixture, false)?;
    assert_closes_and_archives_decision(&mut fixture, "closed:pull_request_ready")
}

#[test]
fn older_question_with_later_completion_and_completed_ticket_closes() -> TestResult {
    let mut fixture = setup("agent_question", Some("Which option?"), EARLIER, 1)?;
    let ticket = fixture.linear_ticket("done")?;
    *fixture.adapters.get_mut(1).ok_or("Linear adapter")? = adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![ticket],
    )?;
    assert_closes_and_archives_decision(&mut fixture, "closed:ticket_completed")
}

#[test]
fn question_at_latest_completion_or_without_publication_keeps_workspace_open() -> TestResult {
    for (created, sequence, draft, expected) in [
        (LATER, 1, false, "skipped:pending_human_decision"),
        (EARLIER, 2, false, "skipped:completion_unconfirmed"),
        (EARLIER, 1, true, "skipped:pending_human_decision"),
    ] {
        let mut fixture = setup("agent_question", Some("Which option?"), created, sequence)?;
        add_ready_pr(&mut fixture, draft)?;
        assert_kept(&mut fixture, expected)?;
    }
    Ok(())
}

#[test]
fn newer_question_still_blocks_even_if_an_older_question_is_stale() -> TestResult {
    let mut fixture = setup("agent_question", Some("Which option?"), EARLIER, 1)?;
    add_ready_pr(&mut fixture, false)?;
    add_decision(
        &mut fixture,
        "new-question",
        "agent_question",
        Some("Which account?"),
        LATER,
    )?;
    assert_kept(&mut fixture, "skipped:pending_human_decision")
}

#[test]
fn delivery_report_without_independent_evidence_keeps_workspace_open() -> TestResult {
    for text in [
        DELIVERED,
        "The work is already fully delivered in merged PRs. The ticket stays in post-merge validation.",
        "Le ticket est déjà entièrement livré par la PR #42. Il reste en validation post-fusion.",
    ] {
        let mut fixture = setup("finished_without_pr", Some(text), NOW, 1)?;
        assert_kept(&mut fixture, "skipped:pending_human_decision")?;
    }
    Ok(())
}

#[test]
fn independently_published_work_still_requires_a_clean_pushed_worktree() -> TestResult {
    let mut fixture = setup("agent_question", Some("Which option?"), EARLIER, 1)?;
    add_ready_pr(&mut fixture, false)?;
    fixture.git.clean = false;
    assert_kept(&mut fixture, "skipped:dirty_worktree")?;
    fixture.git.clean = true;
    fixture.git.pushed = false;
    assert_kept(&mut fixture, "skipped:unpushed_commits")
}

#[test]
fn requests_and_ambiguous_reports_keep_workspace_open() -> TestResult {
    for text in [
        Some(format!("{DELIVERED} Voulez-vous valider le résultat ?")),
        Some(format!(
            "{DELIVERED} Il reste au référent et à vous à décider si ces écarts sont acceptables."
        )),
        Some(
            "The work is already fully delivered in merged PRs. Please confirm the rollout date"
                .to_owned(),
        ),
        Some("The work is already implemented, but the PR is not yet merged.".to_owned()),
        Some("I stopped after finding a conflict.".to_owned()),
        None,
    ] {
        let mut fixture = setup("finished_without_pr", text.as_deref(), NOW, 1)?;
        assert_kept(&mut fixture, "skipped:pending_human_decision")?;
    }
    Ok(())
}

fn assert_kept(fixture: &mut Fixture, outcome: &str) -> TestResult {
    fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some(outcome)
    );
    assert!(fixture.herdr.closed.borrow().is_empty());
    Ok(())
}

fn assert_closes_and_archives_decision(fixture: &mut Fixture, outcome: &str) -> TestResult {
    let id = DecisionId::parse("operator-decision")?;
    let before = fixture
        .state
        .find_decision(&id)
        .cloned()
        .ok_or("decision")?;
    assert_eq!(before.status(), DecisionStatus::AwaitingHuman);
    fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    fixture.pass(AgentStatus::Done, false, &[&Bitbucket])?;
    assert_eq!(fixture.outcomes()?, [outcome]);
    assert_eq!(*fixture.herdr.closed.borrow(), [HerdrId::parse("w1")?]);
    assert!(fixture.git.tree.is_dir());
    let mut saved = fixture.store.load_state()?.ok_or("state")?;
    let archived = saved.historical_decision(&id).ok_or("archived decision")?;
    assert_eq!(archived.status(), DecisionStatus::Obsolete);
    assert_eq!(archived.human_context(), before.human_context());
    saved.planning_mut().executions.clear();
    assert!(saved.planning().ticket_start_already_closed(&fixture.work));
    Ok(())
}

#[test]
fn repeated_human_wait_keeps_the_original_decision_and_question() -> TestResult {
    let mut fixture = setup("agent_question", Some("Which option?"), EARLIER, 1)?;
    let id = DecisionId::parse("operator-decision")?;
    let before = fixture
        .state
        .find_decision(&id)
        .cloned()
        .ok_or("decision")?;
    fixture.state.await_decision_human(
        &id,
        Timestamp::parse(NOW)?,
        NonEmptyText::parse("Duplicate observation")?,
    )?;
    assert_eq!(fixture.state.find_decision(&id), Some(&before));
    Ok(())
}

#[test]
fn declared_blocked_predating_completion_is_retired_on_verified_publication() -> TestResult {
    let mut fixture = setup("agent_question", Some("Old question?"), EARLIER, 1)?;
    let blocked_id = DecisionId::parse("herdr-blocked")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            blocked_id.clone(),
            DecisionKind::parse("declared_blocked")?,
            vec![agent_supervisor_domain::EventId::Herdr {
                terminal_id: HerdrId::parse("terminal-1")?,
                status: AgentStatus::Blocked,
                state_change_seq: 1,
            }],
            NonEmptyText::parse("Agent declared blocked")?,
            Timestamp::parse(EARLIER)?,
        )?)?;
    fixture.state.set_decision_human_context(
        &blocked_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: Some(NonEmptyText::parse("Need clarification before continuing")?),
        },
    )?;
    fixture.state.await_decision_human(
        &blocked_id,
        Timestamp::parse(NOW)?,
        NonEmptyText::parse("Awaiting operator")?,
    )?;
    add_ready_pr(&mut fixture, false)?;
    assert_closes_and_archives_decision(&mut fixture, "closed:pull_request_ready")?;
    let saved = fixture.store.load_state()?.ok_or("state")?;
    let archived = saved
        .historical_decision(&blocked_id)
        .ok_or("archived blocked decision")?;
    assert_eq!(archived.status(), DecisionStatus::Obsolete);
    Ok(())
}

#[test]
fn earlier_question_before_relaunch_is_retired_when_relaunch_finishes_and_publishes() -> TestResult
{
    let mut fixture = Fixture::new(RunMode::Live, Forge::Bitbucket, "DEMO-1")?;
    let ticket = fixture.linear_ticket("in_progress")?;
    fixture.adapters.push(adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![ticket.clone()],
    )?);
    let relaunch_id = DecisionId::parse("relaunch-second")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            relaunch_id.clone(),
            DecisionKind::parse("ticket_update")?,
            vec![ticket.event_id()],
            NonEmptyText::parse("Operator relaunch")?,
            Timestamp::parse("2026-01-02T03:04:02Z")?,
        )?)?;
    fixture.state.mark_direct_decision_completed(
        &relaunch_id,
        Timestamp::parse(NOW)?,
        NonEmptyText::parse("Relaunch completed")?,
    )?;
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?;
    execution.decision_id = relaunch_id.to_string();
    execution.completion = Some(CompletionConfirmation {
        observed_at: Timestamp::parse(LATER)?,
        completion_seq: 1,
        confirmed: true,
    });
    add_decision(
        &mut fixture,
        "operator-decision",
        "agent_question",
        Some("Earlier pre-relaunch question?"),
        EARLIER,
    )?;
    add_ready_pr(&mut fixture, false)?;
    assert_closes_and_archives_decision(&mut fixture, "closed:pull_request_ready")
}

#[test]
fn latest_question_is_retired_when_ticket_moves_to_done_or_reviewed_pr_merges() -> TestResult {
    let mut done_ticket = setup("agent_question", Some("Which option?"), LATER, 1)?;
    let ticket = done_ticket.linear_ticket("done")?;
    *done_ticket.adapters.get_mut(1).ok_or("Linear adapter")? = adapter(
        AdapterId::Linear,
        Timestamp::parse(NOW)?,
        Vec::new(),
        vec![ticket],
    )?;
    assert_closes_and_archives_decision(&mut done_ticket, "closed:ticket_completed")?;

    let mut merged_review =
        Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = merged_review.git.head.clone();
    let (launch_id, _) = super::review_merge::seed_direct_review(
        &mut merged_review,
        Forge::Github,
        1,
        super::ports::ACTOR,
        head,
        DecisionStatus::Sent,
    )?;
    let question = NonEmptyText::parse("Should I approve this change?")?;
    let time = Timestamp::parse(NOW)?;
    merged_review
        .state
        .record_agent_question(&launch_id, question.clone())?;
    merged_review.state.await_decision_human(
        &launch_id,
        time.clone(),
        NonEmptyText::parse("Waiting for operator")?,
    )?;
    let question_id = DecisionId::parse("merged-review-question")?;
    super::human_questions::attach_pr_decision(
        &mut merged_review,
        &question_id,
        "agent_question",
        "Question before PR merged",
        &question,
        &time,
    )?;
    merged_review.state.await_decision_human(
        &question_id,
        time,
        NonEmptyText::parse("Waiting for operator")?,
    )?;
    merged_review.github_pr("MERGED", false, super::review_merge::PR_AUTHOR)?;
    merged_review.git.pushed = false;

    merged_review.pass_done()?;
    assert_eq!(
        merged_review.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(merged_review.outcomes()?, ["closed:pull_request_merged"]);
    let saved = merged_review.store.load_state()?.ok_or("saved")?;
    for id in [&launch_id, &question_id] {
        assert!(saved.active_decision(id).is_none());
        assert_eq!(
            saved.historical_decision(id).map(DecisionRecord::status),
            Some(DecisionStatus::Obsolete)
        );
    }
    Ok(())
}

#[test]
fn awaiting_human_launch_question_retires_after_later_completion_and_verified_publication()
-> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, super::ports::ACTOR)?;
    let execution = fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?;
    let launch_id = DecisionId::parse(&execution.decision_id)?;
    execution.completion = Some(CompletionConfirmation {
        observed_at: Timestamp::parse(LATER)?,
        completion_seq: 1,
        confirmed: true,
    });
    let question = NonEmptyText::parse("Which setting should I use?")?;
    super::human_questions::attach_pr_decision(
        &mut fixture,
        &launch_id,
        "agent_launch",
        "Launch agent",
        &question,
        &Timestamp::parse("2026-01-02T03:04:00Z")?,
    )?;
    fixture.state.await_decision_human(
        &launch_id,
        Timestamp::parse(EARLIER)?,
        NonEmptyText::parse("Waiting for operator")?,
    )?;

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
    let saved = fixture.store.load_state()?.ok_or("saved")?;
    assert!(saved.active_decision(&launch_id).is_none());
    let archived = saved
        .historical_decision(&launch_id)
        .ok_or("archived launch")?;
    assert_eq!(archived.status(), DecisionStatus::Obsolete);
    assert_eq!(
        archived
            .human_context()
            .and_then(|context| context.question.as_ref()),
        Some(&question)
    );
    Ok(())
}
