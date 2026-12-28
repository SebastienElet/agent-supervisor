use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    num::NonZeroU32,
};

use agent_supervisor_domain::{CircuitStatus, ProviderCircuit, SafeErrorClass, Timestamp};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, RunError, WakeupDispatcher,
    dispatch::{DispatchCommand, DispatchConfig, WorkflowDispatcher},
};
use agent_supervisor_store::{
    planning::CompletionConfirmation,
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus},
};
use serde_json::{Value, json};

use super::*;

pub struct SnapshotCommand {
    status: RefCell<&'static str>,
    seq: Cell<u64>,
    completion_seq: Cell<Option<u64>>,
    checkout: PathBuf,
}

impl SnapshotCommand {
    const fn new(checkout: PathBuf) -> Self {
        Self {
            status: RefCell::new("done"),
            seq: Cell::new(2),
            completion_seq: Cell::new(Some(1)),
            checkout,
        }
    }

    fn set(&self, status: &'static str, seq: u64, completion_seq: Option<u64>) {
        *self.status.borrow_mut() = status;
        self.seq.set(seq);
        self.completion_seq.set(completion_seq);
    }
}

impl DispatchCommand for SnapshotCommand {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        assert_eq!(program, "herdr");
        assert_eq!(args, ["api", "snapshot"]);
        Ok(json!({
            "result": {
                "snapshot": {
                    "workspaces": [{
                        "workspace_id": "w1",
                        "worktree": { "checkout_path": self.checkout }
                    }],
                    "panes": [{
                        "workspace_id": "w1",
                        "terminal_id": "terminal-1",
                        "pane_id": "w1:p1"
                    }],
                    "agents": [{
                        "terminal_id": "terminal-1",
                        "pane_id": "w1:p1",
                        "agent": "codex",
                        "agent_status": *self.status.borrow(),
                        "state_change_seq": self.seq.get(),
                        "completion_seq": self.completion_seq.get()
                    }]
                }
            }
        }))
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command: {program} {args:?}"),
        })
    }
}

pub fn recovery_dispatcher(
    fixture: &Fixture,
    confirm_secs: u32,
) -> TestResult<WorkflowDispatcher<SnapshotCommand>> {
    Ok(WorkflowDispatcher {
        config: DispatchConfig {
            config_dir: fixture.dir.clone(),
            config_path: None,
            repositories: BTreeMap::new(),
            completion_confirm_secs: NonZeroU32::new(confirm_secs).ok_or("confirm secs")?,
            bkt_context: None,
            linear_workspace: None,
        },
        commands: SnapshotCommand::new(fixture.git.tree.clone()),
        notifications: Box::new(DisabledWakeupDispatcher),
    })
}

fn seed_launch_decision(fixture: &mut Fixture, at: &str) -> TestResult<DecisionId> {
    let id = DecisionId::parse("agent-launch")?;
    let time = Timestamp::parse(at)?;
    fixture
        .state
        .insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse("issue_start")?,
            vec![EventId::PullRequestHead {
                pr: agent_supervisor_domain::PullRequestKey::new(
                    Forge::Github,
                    RepositoryId::parse(REPO)?,
                    PullRequestNumber::new(1)?,
                ),
                head_sha: fixture.git.head.clone(),
            }],
            NonEmptyText::parse("Launch agent")?,
            time.clone(),
        )?)?;
    fixture.state.mark_decision_sent(&id, time)?;
    Ok(id)
}

pub fn run_recovery_and_cleanup_pass(
    fixture: &mut Fixture,
    dispatcher: &WorkflowDispatcher<SnapshotCommand>,
    at: &str,
    status: AgentStatus,
    seq: u64,
    completion_seq: Option<u64>,
) -> TestResult {
    let herdr_status = match status {
        AgentStatus::Working => "working",
        AgentStatus::Idle => "idle",
        AgentStatus::Done => "done",
        AgentStatus::Blocked => "blocked",
        AgentStatus::Unknown => "unknown",
    };
    dispatcher.commands.set(herdr_status, seq, completion_seq);
    if let Some(workspace) = fixture.herdr.workspaces.borrow_mut().first_mut() {
        workspace.agent_status = status;
        workspace.completion_seq = completion_seq;
    }
    let time = Timestamp::parse(at)?;
    fixture.state.set_updated_at(time.clone())?;
    let lock = fixture.lock()?;
    dispatcher.recover(&lock, &mut fixture.state, &time)?;
    let snapshot = Fixture::snapshot_with_seq(status, false, completion_seq)?;
    run_with_ports(
        &lock,
        &mut fixture.state,
        &CleanupInputs {
            policy: &fixture.policy,
            snapshot: &snapshot,
            adapters: &fixture.adapters,
            sources: &[],
        },
        &CleanupPorts {
            github: &fixture.github,
            git: &fixture.git,
            herdr: &fixture.herdr,
        },
    )?;
    lock.release()?;
    fixture.state = fixture.store.load_state()?.ok_or("state")?;
    Ok(())
}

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

fn unconfirmed_fixture_with_launch(draft: bool) -> TestResult<(Fixture, DecisionId)> {
    let mut fixture = Fixture::new(RunMode::Live, Forge::Github, "pr:github:example/service#1")?;
    fixture.github_pr("OPEN", draft, ACTOR)?;
    fixture
        .state
        .planning_mut()
        .executions
        .get_mut(&fixture.work)
        .ok_or("execution")?
        .completion = None;
    let launch_id = seed_launch_decision(&mut fixture, "2026-01-02T03:00:00Z")?;
    Ok((fixture, launch_id))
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
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("closed:pull_request_ready")
    );
    Ok(())
}

#[test]
fn newer_turn_invalidates_prior_confirmation_until_reconfirmed() -> TestResult {
    let (mut fixture, _) = unconfirmed_fixture_with_launch(true)?;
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
    assert_eq!(
        fixture.herdr.closed.borrow().as_slice(),
        [HerdrId::parse("w1")?]
    );
    assert_eq!(
        fixture.outcomes()?.last().map(String::as_str),
        Some("closed:pull_request_ready")
    );
    Ok(())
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
