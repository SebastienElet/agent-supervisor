use std::{error::Error, fs, num::NonZeroU32, path::PathBuf, process::Command};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, EventId,
    NonEmptyText, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId, HerdrSnapshot,
    HerdrSnapshotInput, SnapshotCounters,
};
use agent_supervisor_process::route::{
    CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    AdapterSource, DisabledWakeupDispatcher, HerdrSource, KIND_DECLARED_BLOCKED, RunError,
    RunPolicies, run_pass_with_planning,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLockAcquisition, RunMode, StateStore,
};
use serde_json::json;

#[test]
fn cli_exposes_and_validates_blocked_after_secs() -> Result<(), Box<dyn Error>> {
    let help = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["run", "--help"])
        .output()?;
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout)?;
    assert!(help_text.contains("--blocked-after-secs"));

    let zero = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--blocked-after-secs",
            "0",
        ])
        .output()?;
    assert_eq!(zero.status.code(), Some(1));
    assert!(zero.stdout.is_empty());
    assert!(!zero.stderr.is_empty());
    Ok(())
}

struct StaticHerdr(HerdrSnapshot);

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

struct EmptyGithubAdapter(AdapterResult);

impl AdapterSource for EmptyGithubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct UnavailableCodexbar;

impl CodexbarRunner for UnavailableCodexbar {
    fn run_usage(&self, _provider: Provider) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("unavailable".to_owned()))
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Err(RunnerError::SpawnFailed("unavailable".to_owned()))
    }
}

fn agent(
    terminal_id: &str,
    workspace_id: &str,
    status: AgentStatus,
    state_change_seq: u64,
    repository: &str,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:p1"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq,
        completion_seq: None,
        issue_key: None,
        repository: Some(RepositoryId::parse(repository)?),
    }))
}

fn seed_stale_and_active_herdr_state(
    store: &StateStore,
    t0: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    for (id_raw, terminal, status, seq) in [
        (
            "declared_blocked-vanished",
            "term_vanished",
            AgentStatus::Blocked,
            3,
        ),
        (
            "declared_blocked-outside-1",
            "term_outside_1",
            AgentStatus::Idle,
            11,
        ),
        (
            "declared_blocked-outside-2",
            "term_outside_2",
            AgentStatus::Idle,
            12,
        ),
        (
            "declared_blocked-in-scope",
            "term_in_scope",
            AgentStatus::Blocked,
            20,
        ),
    ] {
        let id = DecisionId::parse(id_raw)?;
        let record = DecisionRecord::new_pending(
            id.clone(),
            DecisionKind::parse(KIND_DECLARED_BLOCKED)?,
            vec![EventId::Herdr {
                terminal_id: HerdrId::parse(terminal)?,
                status,
                state_change_seq: seq,
            }],
            NonEmptyText::parse(format!("Herdr reports `{terminal}` blocked"))?,
            t0.clone(),
        )?;
        state.insert_pending_decision(record)?;
        state.mark_decision_sent(&id, t0.clone())?;
        state.await_decision_human(
            &id,
            t0.clone(),
            NonEmptyText::parse("Webhook delivery limit reached; awaiting human input")?,
        )?;
    }
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn run_retirement_pass(store: &StateStore, t1: &Timestamp) -> Result<(), Box<dyn Error>> {
    let snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: 3,
            tabs: 3,
            panes: 3,
            agents: 3,
            idle: 2,
            working: 0,
            blocked: 1,
            done: 0,
            unknown: 0,
        },
        agents: vec![
            agent(
                "term_outside_1",
                "w2",
                AgentStatus::Idle,
                11,
                "outside/repo",
            )?,
            agent(
                "term_outside_2",
                "w3",
                AgentStatus::Idle,
                12,
                "outside/repo",
            )?,
            agent(
                "term_in_scope",
                "w4",
                AgentStatus::Blocked,
                20,
                "acme/service",
            )?,
        ],
    })?;
    let adapter = EmptyGithubAdapter(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: t1.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            0,
            Some(5000),
            Some(5000),
            None,
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?);
    let mut planning = PlanPolicy::default();
    planning.repositories.insert(
        RepositoryId::parse("acme/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            user: None,
            active_cap: None,
        },
    );
    let policies = RunPolicies {
        planning,
        ..RunPolicies::default()
    };
    let _ = run_pass_with_planning(
        store,
        t1.clone(),
        &StaticHerdr(snapshot),
        &[&adapter],
        &UnavailableCodexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    Ok(())
}

#[test]
fn status_json_and_top_exclude_retired_stale_herdr_blocked_decisions() -> Result<(), Box<dyn Error>>
{
    let root: PathBuf = std::env::temp_dir().join(format!(
        "agent-supervisor-cli-blocked-retire-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root)?;

    let store = StateStore::new(&root, RunMode::Live);
    let t0 = Timestamp::parse("2026-12-23T10:00:00Z")?;
    let t1 = Timestamp::parse("2026-12-24T10:00:00Z")?;
    seed_stale_and_active_herdr_state(&store, &t0)?;
    run_retirement_pass(&store, &t1)?;

    let status_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--at", t1.as_str(), "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(
        status_out.status.success(),
        "{}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout)?;
    assert_eq!(
        status_json.pointer("/counters/decisions/awaiting_human"),
        Some(&json!(1))
    );
    assert_eq!(
        status_json.pointer("/counters/decisions/obsolete"),
        Some(&json!(3))
    );

    let top_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--view", "attention", "--state-dir"])
        .arg(&root)
        .env_clear()
        .output()?;
    assert!(
        top_out.status.success(),
        "{}",
        String::from_utf8_lossy(&top_out.stderr)
    );
    let top_text = String::from_utf8(top_out.stdout)?;
    assert!(
        top_text.contains("term_in_scope"),
        "missing active blocker: {top_text}"
    );
    assert!(
        !top_text.contains("term_vanished"),
        "stale vanished terminal shown: {top_text}"
    );
    assert!(
        !top_text.contains("term_outside_1"),
        "stale outside terminal 1 shown: {top_text}"
    );
    assert!(
        !top_text.contains("term_outside_2"),
        "stale outside terminal 2 shown: {top_text}"
    );

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
