use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    num::NonZeroU32,
    path::PathBuf,
};

use agent_supervisor_domain::{
    EventId, Forge, NonEmptyText, PullRequestKey, PullRequestNumber, RepositoryId, Timestamp,
};
use agent_supervisor_process::herdr::AgentStatus;
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    run::{
        DisabledWakeupDispatcher, RunError, WakeupDispatcher,
        dispatch::{DispatchCommand, DispatchConfig, WorkflowDispatcher},
    },
};
use agent_supervisor_store::store::{DecisionId, DecisionKind, DecisionRecord, RunMode};
use serde_json::{Value, json};

use super::{
    fixture::Fixture,
    ports::{ACTOR, REPO, TestResult},
};

pub(super) struct SnapshotCommand {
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

pub(super) fn recovery_dispatcher(
    fixture: &Fixture,
    confirm_secs: u32,
) -> TestResult<WorkflowDispatcher<SnapshotCommand>> {
    Ok(WorkflowDispatcher {
        config: DispatchConfig {
            config_dir: fixture.dir.path().to_path_buf(),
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
                pr: PullRequestKey::new(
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

pub(super) fn unconfirmed_fixture_with_launch(draft: bool) -> TestResult<(Fixture, DecisionId)> {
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

pub(super) fn run_recovery_and_cleanup_pass(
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
