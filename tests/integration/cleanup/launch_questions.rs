use std::num::NonZeroU64;

use agent_supervisor_domain::{Forge, HerdrId, NonEmptyText, Timestamp};
use agent_supervisor_store::store::{DecisionId, DecisionRecord, DecisionStatus, RunMode};

use super::{
    fixture::Fixture,
    human_questions::attach_pr_decision,
    ports::{ACTOR, NOW, TestResult},
};

fn fixture_with_launch_question() -> TestResult<(Fixture, DecisionId, Timestamp, NonEmptyText)> {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    let execution = fixture
        .state
        .planning()
        .executions
        .get(&fixture.work)
        .ok_or("execution")?;
    let id = DecisionId::parse(&execution.decision_id)?;
    let at = Timestamp::parse(NOW)?;
    let question = NonEmptyText::parse("Which setting should this use?")?;
    attach_pr_decision(
        &mut fixture,
        &id,
        "agent_launch",
        "Launch agent",
        &question,
        &at,
    )?;
    Ok((fixture, id, at, question))
}

#[test]
fn terminal_launch_questions_allow_workspace_close() -> TestResult {
    for obsolete in [false, true] {
        let (mut fixture, id, at, question) = fixture_with_launch_question()?;
        if obsolete {
            fixture
                .state
                .mark_decision_obsolete(&id, at, NonEmptyText::parse("Superseded")?)?;
        } else {
            fixture.state.mark_direct_decision_completed(
                &id,
                at,
                NonEmptyText::parse("Step completed")?,
            )?;
        }
        assert_eq!(
            fixture
                .state
                .historical_decision(&id)
                .and_then(DecisionRecord::human_context)
                .and_then(|context| context.question.as_ref()),
            Some(&question)
        );
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, ["closed:pull_request_ready"]);
        assert_eq!(*fixture.herdr.closed.borrow(), [HerdrId::parse("w1")?]);
    }
    Ok(())
}

#[test]
fn active_launch_questions_keep_workspace_open() -> TestResult {
    use DecisionStatus::{AwaitingHuman, Claimed, Pending, Sent};

    for status in [Pending, Sent, Claimed, AwaitingHuman] {
        let (mut fixture, id, at, _) = fixture_with_launch_question()?;
        if matches!(status, Sent | Claimed) {
            fixture.state.mark_decision_sent(&id, at.clone())?;
        }
        if status == Claimed {
            fixture
                .state
                .mark_decision_claimed(&id, NonZeroU64::MIN, at.clone())?;
        }
        if status == AwaitingHuman {
            fixture.state.await_decision_human(
                &id,
                at,
                NonEmptyText::parse("Waiting for response")?,
            )?;
        }
        assert_eq!(
            fixture
                .state
                .active_decision(&id)
                .map(DecisionRecord::status),
            Some(status)
        );
        fixture.pass_done()?;
        assert_eq!(fixture.outcomes()?, ["skipped:pending_human_decision"]);
        assert!(fixture.herdr.closed.borrow().is_empty());
    }
    Ok(())
}
