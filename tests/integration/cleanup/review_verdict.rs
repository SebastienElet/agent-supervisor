use agent_supervisor_domain::{
    CommitSha, EventId, Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber,
    RepositoryId, Timestamp,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext, RunMode,
};

use super::{
    fixture::Fixture,
    human_questions::attach_pr_decision,
    ports::{ACTOR, NOW, REPO, TestResult},
    review_merge::{PR_AUTHOR, seed_direct_review},
};

fn seed_review_with_question(
    fixture: &mut Fixture,
    head: CommitSha,
    park_launch: bool,
) -> TestResult<(DecisionId, DecisionId)> {
    let (launch_id, _) =
        seed_direct_review(fixture, Forge::Github, 1, ACTOR, head, DecisionStatus::Sent)?;
    let question = NonEmptyText::parse("Should I request changes on this helper?")?;
    let time = Timestamp::parse(NOW)?;
    fixture
        .state
        .record_agent_question(&launch_id, question.clone())?;
    if park_launch {
        fixture.state.await_decision_human(
            &launch_id,
            time.clone(),
            NonEmptyText::parse("Direct review paused on an operator question")?,
        )?;
    }
    let question_id = DecisionId::parse("review-agent-question")?;
    attach_pr_decision(
        fixture,
        &question_id,
        "agent_question",
        "Reviewer asked a question",
        &question,
        &time,
    )?;
    fixture.state.await_decision_human(
        &question_id,
        time,
        NonEmptyText::parse("Waiting for operator response")?,
    )?;
    Ok((launch_id, question_id))
}

#[test]
fn published_changes_requested_verdict_on_reviewed_head_closes_review_and_retires_questions()
-> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let head = fixture.git.head.clone();
    let (launch_id, question_id) = seed_review_with_question(&mut fixture, head.clone(), true)?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;
    fixture.github.verdict_heads = vec![head];
    fixture.git.clean = true;
    fixture.git.pushed = true;

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_verdict_published"]);

    let saved = fixture.store.load_state()?.ok_or("saved state")?;
    for id in [&launch_id, &question_id] {
        assert!(saved.active_decision(id).is_none());
        let archived = saved.historical_decision(id).ok_or("archived decision")?;
        assert_eq!(archived.status(), DecisionStatus::Obsolete);
        assert!(
            archived
                .human_context()
                .and_then(|context| context.question.as_ref())
                .is_some()
        );
    }
    Ok(())
}

#[test]
fn missing_verdict_or_verdict_for_another_head_keeps_review_workspace_open() -> TestResult {
    let other_head = CommitSha::parse("b".repeat(40))?;
    for (label, verdict_heads, launch_status) in [
        (
            "missing_verdict_active_launch",
            Vec::new(),
            DecisionStatus::Sent,
        ),
        (
            "missing_verdict_obsolete_launch",
            Vec::new(),
            DecisionStatus::Obsolete,
        ),
        (
            "wrong_head_verdict_active_launch",
            vec![other_head.clone()],
            DecisionStatus::Sent,
        ),
        (
            "wrong_head_verdict_obsolete_launch",
            vec![other_head],
            DecisionStatus::Obsolete,
        ),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let head = fixture.git.head.clone();
        seed_direct_review(&mut fixture, Forge::Github, 1, ACTOR, head, launch_status)?;
        fixture.github_pr("OPEN", false, PR_AUTHOR)?;
        fixture.github.verdict_heads = verdict_heads;

        fixture.pass_done()?;
        assert!(fixture.herdr.closed.borrow().is_empty(), "{label}");
        let expected = if launch_status.is_active() {
            "skipped:pending_human_decision"
        } else {
            "skipped:work_not_published_or_completed"
        };
        assert_eq!(fixture.outcomes()?, [expected], "{label}");
    }
    Ok(())
}

#[test]
fn published_verdict_still_refuses_dirty_or_unpublished_review_checkout() -> TestResult {
    for (clean, pushed, expected) in [
        (false, true, "skipped:dirty_worktree"),
        (true, false, "skipped:unpushed_commits"),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        let head = fixture.git.head.clone();
        seed_review_with_question(&mut fixture, head.clone(), true)?;
        fixture.github_pr("OPEN", false, PR_AUTHOR)?;
        fixture.github.verdict_heads = vec![head];
        fixture.git.clean = clean;
        fixture.git.pushed = pushed;

        fixture.pass_done()?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert_eq!(fixture.outcomes()?, [expected]);
    }
    Ok(())
}

#[test]
fn closing_finished_review_head_preserves_pending_review_request_for_newer_head() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    let reviewed_head = fixture.git.head.clone();
    let newer_head = CommitSha::parse("c".repeat(40))?;
    let (launch_id, question_id) =
        seed_review_with_question(&mut fixture, reviewed_head.clone(), true)?;
    let newer_id = DecisionId::parse("review-newer-head")?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            newer_id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![EventId::PullRequestHead {
                pr: PullRequestKey::new(
                    Forge::Github,
                    RepositoryId::parse(REPO)?,
                    PullRequestNumber::new(1)?,
                ),
                head_sha: newer_head,
            }],
            NonEmptyText::parse("Review requested on newer head")?,
            Timestamp::parse(NOW)?,
        )?)?;
    fixture.state.set_decision_human_context(
        &newer_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(&fixture.work)?,
            question: None,
            explicit: false,
        },
    )?;
    fixture.github_pr("OPEN", false, PR_AUTHOR)?;
    fixture.github.verdict_heads = vec![reviewed_head];

    fixture.pass_done()?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(fixture.outcomes()?, ["closed:review_verdict_published"]);
    let saved = fixture.store.load_state()?.ok_or("saved state")?;
    assert!(saved.active_decision(&launch_id).is_none());
    assert!(saved.active_decision(&question_id).is_none());
    assert_eq!(
        saved.active_decision(&newer_id).map(DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}
