use agent_supervisor_domain::{Forge, HerdrId};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::store::RunMode;

use super::{
    completion_confirm::{
        recovery_dispatcher, run_recovery_and_cleanup_pass, unconfirmed_fixture_with_launch,
    },
    fixture::Fixture,
    ports::{ACTOR, TestResult},
};

fn assert_closed_session(fixture: &Fixture) -> TestResult {
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("closed:session_completed")
    );
    Ok(())
}

#[test]
fn working_resume_resets_confirmation_until_reconfirmed() -> TestResult {
    let (mut fixture, _) = unconfirmed_fixture_with_launch(false)?;
    let dispatcher = recovery_dispatcher(&fixture, 300)?;

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:04:05Z",
        AgentStatus::Done,
        2,
        Some(1),
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:completion_unconfirmed"]);

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:06:05Z",
        AgentStatus::Working,
        3,
        Some(1),
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert!(
        fixture
            .state
            .planning()
            .executions
            .get(&fixture.work)
            .ok_or("execution")?
            .completion
            .is_none()
    );
    assert_eq!(
        fixture.outcomes()?,
        ["skipped:completion_unconfirmed", "skipped:agent_working"]
    );

    for at in ["2026-01-02T03:07:05Z", "2026-01-02T03:10:05Z"] {
        run_recovery_and_cleanup_pass(
            &mut fixture,
            &dispatcher,
            at,
            AgentStatus::Done,
            4,
            Some(2),
        )?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert!(
            !fixture
                .state
                .planning()
                .executions
                .get(&fixture.work)
                .ok_or("execution")?
                .is_completion_confirmed()
        );
    }

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:12:05Z",
        AgentStatus::Done,
        4,
        Some(2),
    )?;
    assert_closed_session(&fixture)
}

#[test]
fn newer_turn_invalidates_prior_confirmation_until_reconfirmed() -> TestResult {
    let (mut fixture, launch_id) = unconfirmed_fixture_with_launch(true)?;
    let q_id = agent_supervisor_store::store::DecisionId::parse("agent-question-turn-1")?;
    let launch_events = fixture
        .state
        .find_decision(&launch_id)
        .ok_or("launch")?
        .event_ids()
        .to_vec();
    let q_at = agent_supervisor_domain::Timestamp::parse("2026-01-02T03:04:05Z")?;
    fixture.state.insert_pending_decision(
        agent_supervisor_store::store::DecisionRecord::new_pending(
            q_id.clone(),
            agent_supervisor_store::store::DecisionKind::parse("agent_question")?,
            launch_events,
            agent_supervisor_domain::NonEmptyText::parse("Agent question")?,
            q_at.clone(),
        )?,
    )?;
    fixture.state.set_decision_human_context(
        &q_id,
        agent_supervisor_store::store::HumanDecisionContext {
            work_id: agent_supervisor_domain::NonEmptyText::parse(&fixture.work)?,
            question: Some(agent_supervisor_domain::NonEmptyText::parse(
                "Which option should I pick?",
            )?),
            explicit: true,
        },
    )?;
    fixture.state.await_decision_human(
        &q_id,
        q_at,
        agent_supervisor_domain::NonEmptyText::parse("Awaiting operator")?,
    )?;
    let dispatcher = recovery_dispatcher(&fixture, 300)?;

    for at in ["2026-01-02T03:04:05Z", "2026-01-02T03:09:05Z"] {
        run_recovery_and_cleanup_pass(
            &mut fixture,
            &dispatcher,
            at,
            AgentStatus::Done,
            2,
            Some(1),
        )?;
        assert!(fixture.herdr.closed.borrow().is_empty());
    }
    assert!(
        fixture
            .state
            .planning()
            .executions
            .get(&fixture.work)
            .ok_or("execution")?
            .is_completion_confirmed()
    );

    fixture.github_pr("OPEN", false, ACTOR)?;
    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:09:25Z",
        AgentStatus::Done,
        4,
        Some(2),
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    let reset = fixture
        .state
        .planning()
        .executions
        .get(&fixture.work)
        .ok_or("execution")?;
    assert!(!reset.is_completion_confirmed());
    assert_eq!(reset.completion.as_ref().map(|c| c.completion_seq), Some(2));

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:14:24Z",
        AgentStatus::Done,
        4,
        Some(2),
    )?;
    assert!(fixture.herdr.closed.borrow().is_empty());

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:14:25Z",
        AgentStatus::Done,
        4,
        Some(2),
    )?;
    assert_closed_session(&fixture)
}

#[test]
fn live_workspace_newer_turn_after_snapshot_keeps_workspace_open() -> TestResult {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", false, ACTOR)?;
    fixture
        .herdr
        .workspaces
        .get_mut()
        .first_mut()
        .ok_or("workspace")?
        .completion_seq = Some(2);
    fixture.pass_done()?;
    assert!(fixture.herdr.closed.borrow().is_empty());
    assert_eq!(fixture.outcomes()?, ["skipped:completion_unconfirmed"]);
    Ok(())
}
