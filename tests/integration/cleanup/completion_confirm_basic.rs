use agent_supervisor_domain::{
    CircuitStatus, Forge, HerdrId, ProviderCircuit, SafeErrorClass, Timestamp,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_store::{
    planning::CompletionConfirmation,
    store::{DecisionStatus, RunMode},
};

use super::{
    completion_confirm::{
        recovery_dispatcher, run_recovery_and_cleanup_pass, unconfirmed_fixture_with_launch,
    },
    fixture::Fixture,
    ports::{ACTOR, NOW, TestResult},
};

#[test]
fn unconfirmed_completion_keeps_workspace_open_with_skip_outcome() -> TestResult {
    for (status, completion) in [
        (AgentStatus::Done, None),
        (
            AgentStatus::Idle,
            Some(CompletionConfirmation {
                observed_at: Timestamp::parse(NOW)?,
                completion_seq: 1,
                confirmed: false,
            }),
        ),
    ] {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        fixture
            .state
            .planning_mut()
            .executions
            .get_mut(&fixture.work)
            .ok_or("execution")?
            .completion = completion;
        fixture.pass(status, false, &[])?;
        fixture.pass(status, false, &[])?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert_eq!(fixture.outcomes()?, ["skipped:completion_unconfirmed"]);
    }
    Ok(())
}

#[test]
fn confirmed_completion_with_mismatched_or_unadvanced_seq_keeps_workspace_open() -> TestResult {
    for (before_completion, confirmed_seq, live_seq) in
        [(None, 1, Some(2)), (None, 1, None), (Some(1), 2, Some(1))]
    {
        let mut fixture =
            Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
        fixture.github_pr("OPEN", false, ACTOR)?;
        let execution = fixture
            .state
            .planning_mut()
            .executions
            .get_mut(&fixture.work)
            .ok_or("execution")?;
        execution.before_completion = before_completion;
        execution.completion = Some(CompletionConfirmation {
            observed_at: Timestamp::parse(NOW)?,
            completion_seq: confirmed_seq,
            confirmed: true,
        });
        fixture.pass_with_seq(AgentStatus::Done, false, live_seq, &[])?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert_eq!(fixture.outcomes()?, ["skipped:completion_unconfirmed"]);
    }
    Ok(())
}

#[test]
fn confirmation_expiry_records_completion_and_closes_workspace() -> TestResult {
    let (mut fixture, launch_id) = unconfirmed_fixture_with_launch(false)?;
    let mut circuit = ProviderCircuit::default();
    circuit.record_infrastructure_failure(
        &Timestamp::parse("2026-01-02T03:01:00Z")?,
        SafeErrorClass::ProviderOutage,
        3,
        600,
    )?;
    assert_eq!(circuit.status, CircuitStatus::Closed);
    assert_eq!(circuit.consecutive_failures, 1);
    fixture
        .state
        .planning_mut()
        .provider_circuits
        .insert("codex".to_owned(), circuit);
    let dispatcher = recovery_dispatcher(&fixture, 300)?;

    for (at, status, seq) in [
        ("2026-01-02T03:04:05Z", AgentStatus::Done, 2),
        ("2026-01-02T03:05:05Z", AgentStatus::Idle, 3),
    ] {
        run_recovery_and_cleanup_pass(&mut fixture, &dispatcher, at, status, seq, Some(1))?;
        assert!(fixture.herdr.closed.borrow().is_empty());
        assert_eq!(fixture.outcomes()?, ["skipped:completion_unconfirmed"]);
        assert!(
            !fixture
                .state
                .planning()
                .executions
                .get(&fixture.work)
                .ok_or("execution")?
                .is_completion_confirmed()
        );
        assert!(
            !fixture
                .state
                .planning()
                .step_results
                .contains_key(&fixture.work)
        );
    }

    run_recovery_and_cleanup_pass(
        &mut fixture,
        &dispatcher,
        "2026-01-02T03:09:05Z",
        AgentStatus::Idle,
        3,
        Some(1),
    )?;
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?,
        [
            "skipped:completion_unconfirmed",
            "closed:pull_request_ready"
        ]
    );
    assert!(
        fixture
            .state
            .planning()
            .executions
            .get(&fixture.work)
            .ok_or("execution")?
            .is_completion_confirmed()
    );
    assert_eq!(
        fixture
            .state
            .planning()
            .step_results
            .get(&fixture.work)
            .and_then(|results| results.get("steps.default.implement.result"))
            .map(String::as_str),
        Some("completed")
    );
    assert!(
        fixture
            .state
            .historical_decision(&launch_id)
            .is_some_and(|decision| decision.status() == DecisionStatus::Handled)
    );
    assert!(fixture.state.planning().provider_circuits.is_empty());
    Ok(())
}
