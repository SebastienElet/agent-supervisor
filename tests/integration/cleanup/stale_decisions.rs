use super::*;
use agent_supervisor_store::{planning::CompletionConfirmation, store::DecisionStatus};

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
    *fixture.adapters.first_mut().ok_or("Bitbucket adapter")? = adapter(
        AdapterId::Bitbucket,
        Timestamp::parse(NOW)?,
        vec![PullRequest::new(PullRequestInput {
            forge: Forge::Bitbucket,
            repository: RepositoryId::parse(REPO)?,
            number: PullRequestNumber::new(2)?,
            title: NonEmptyText::parse("Example PR")?,
            source_branch: Some(NonEmptyText::parse(BRANCH)?),
            destination_branch: None,
            state: PullRequestState::Open,
            is_draft: draft,
            head_sha: fixture.git.head.clone(),
            author: ActorId::parse("forge-bot")?,
            updated_at: Timestamp::parse(NOW)?,
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            requested_reviewers: None,
            reviewer_assignments: None,
            review_viewer: None,
            comments: Vec::new(),
            threads: Vec::new(),
            tasks: Vec::new(),
        })?],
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
