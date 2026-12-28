use std::{
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, NonEmptyText,
    RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::{
    command::CommandOutput,
    herdr::{
        ActiveWorktree, AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrError, HerdrId,
        HerdrSnapshot, HerdrSnapshotInput, HerdrSource, SnapshotCounters,
    },
    route::{CodexbarRunner, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedScope, DisabledWakeupDispatcher, RunError, RunPolicies,
        run_pass_with_planning,
    },
};
use agent_supervisor_store::{
    incidents::{Evidence, Observation},
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-incident-scoping-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StubHerdr {
    snapshot: HerdrSnapshot,
    worktrees: Vec<ActiveWorktree>,
}

impl HerdrSource for StubHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.snapshot.clone(), self.worktrees.clone()))
    }
}

struct EmptyGithubAdapter(AdapterResult);

impl AdapterSource for EmptyGithubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct StubCodexbar;

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("../fixtures/codexbar/codex_usage_ok.json"),
            Provider::Antigravity => include_str!("../fixtures/codexbar/antigravity_usage_ok.json"),
            Provider::Cursor => include_str!("../fixtures/codexbar/cursor_usage_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("../fixtures/codexbar/codex_guard_ok.json"),
            Provider::Antigravity => include_str!("../fixtures/codexbar/antigravity_guard_ok.json"),
            Provider::Cursor => include_str!("../fixtures/codexbar/cursor_guard_session_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn blocked_agent(
    terminal_id: &str,
    workspace_id: &str,
    repository: Option<&str>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:p1"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Blocked,
        focused: false,
        revision: 1,
        state_change_seq: 5,
        completion_seq: None,
        issue_key: None,
        repository: repository.map(RepositoryId::parse).transpose()?,
    }))
}

fn snapshot(agents: Vec<AgentSnapshot>) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let count = u64::try_from(agents.len())?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: count.max(1),
            tabs: count.max(1),
            panes: count.max(1),
            agents: count,
            idle: 0,
            working: 0,
            blocked: count,
            done: 0,
            unknown: 0,
        },
        agents,
    })?)
}

fn adapter(at: Timestamp) -> Result<EmptyGithubAdapter, Box<dyn Error>> {
    Ok(EmptyGithubAdapter(AdapterResult::new(
        AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at: at,
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(99),
                Some(100),
                None,
            )?,
            pull_requests: Vec::new(),
            tickets: Vec::new(),
            partial_errors: Vec::new(),
        },
    )?))
}

fn configured_policies(
    repos: &[&str],
    worktrees: &[PathBuf],
) -> Result<RunPolicies, Box<dyn Error>> {
    let mut planning = PlanPolicy::default();
    for repo in repos {
        planning.repositories.insert(
            RepositoryId::parse(*repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Observe,
                user: None,
                active_cap: None,
            },
        );
    }
    let mut blocked_scope = BlockedScope::default();
    for wt in worktrees {
        blocked_scope.worktrees.insert(wt.clone());
    }
    Ok(RunPolicies {
        planning,
        blocked_scope,
        ..RunPolicies::default()
    })
}

fn run_bin(args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(args)
        .env_clear()
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "binary {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn unconfigured_blocked_terminal_creates_no_incident_and_no_status_or_top_row() -> TestResult {
    let tmp = TempDir::new("unconfigured")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let t0 = ts("2026-12-24T10:00:00Z")?;
    let herdr = StubHerdr {
        snapshot: snapshot(vec![
            blocked_agent("term_outside", "w1", Some("other/unconfigured"))?,
            blocked_agent("term_manual", "w2", None)?,
        ])?,
        worktrees: Vec::new(),
    };
    let policies = configured_policies(&["acme/service"], &[])?;
    let _ = run_pass_with_planning(
        &store,
        t0.clone(),
        &herdr,
        &[&adapter(t0.clone())?],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let state = store.load_state()?.ok_or("state")?;
    assert!(
        state.planning().incidents.incidents.is_empty(),
        "expected no incidents for unconfigured terminals, got: {:?}",
        state.planning().incidents.incidents
    );
    assert!(state.planning().incidents.active.is_empty());

    let state_dir = tmp.path().to_str().ok_or("state dir")?;
    let status = run_bin(&["status", "--state-dir", state_dir, "--at", t0.as_str()])?;
    assert!(!status.contains("ARBIT"), "unexpected ARBIT row: {status}");
    assert!(
        !status.contains("Supervisor incident loop"),
        "unexpected incident row: {status}"
    );
    assert!(
        !status.contains("term_outside"),
        "unexpected outside terminal: {status}"
    );
    assert!(
        !status.contains("term_manual"),
        "unexpected manual terminal: {status}"
    );
    assert!(
        status.contains("Alerts     none"),
        "expected no alerts: {status}"
    );

    let status_json: Value = serde_json::from_str(&run_bin(&[
        "status",
        "--json",
        "--state-dir",
        state_dir,
        "--at",
        t0.as_str(),
    ])?)?;
    assert_eq!(
        status_json
            .pointer("/incidents/incidents")
            .and_then(Value::as_object)
            .map(serde_json::Map::len),
        Some(0)
    );
    assert_eq!(
        status_json
            .pointer("/metrics/incidents/occurrences")
            .and_then(Value::as_u64),
        Some(0)
    );

    let top = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        state_dir,
        "--at",
        t0.as_str(),
    ])?;
    assert!(!top.contains("ARBITRATION"), "unexpected top row: {top}");
    assert!(!top.contains("term_outside"), "unexpected top row: {top}");
    Ok(())
}

#[test]
fn configured_repo_and_declared_worktree_terminals_keep_producing_incidents() -> TestResult {
    let tmp = TempDir::new("configured")?;
    let declared_wt = tmp.path().join("declared-checkout");
    let state_root = tmp.path().join("state");
    fs::create_dir_all(&declared_wt)?;
    let store = StateStore::new(&state_root, RunMode::Live);
    let t0 = ts("2026-12-24T10:00:00Z")?;

    let herdr = StubHerdr {
        snapshot: snapshot(vec![
            blocked_agent("term_configured", "w1", Some("acme/service"))?,
            blocked_agent("term_worktree", "w2", None)?,
            blocked_agent("term_unconfigured", "w3", Some("other/repo"))?,
        ])?,
        worktrees: vec![ActiveWorktree {
            workspace_id: HerdrId::parse("w2")?,
            checkout_path: declared_wt.clone(),
            repo_root: None,
            agent_status: AgentStatus::Blocked,
            repository: None,
            issue_key: None,
        }],
    };
    let mut policies = configured_policies(&["acme/service"], &[declared_wt])?;
    if let Some(rule) = policies
        .planning
        .repositories
        .get_mut(&RepositoryId::parse("acme/service")?)
    {
        rule.policy = RepositoryPolicy::Trusted;
    }
    let _ = run_pass_with_planning(
        &store,
        t0.clone(),
        &herdr,
        &[&adapter(t0.clone())?],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let state = store.load_state()?.ok_or("state")?;
    let tasks: Vec<&str> = state
        .planning()
        .incidents
        .incidents
        .values()
        .map(|inc| inc.task.as_str())
        .collect();
    assert_eq!(tasks.len(), 2, "unexpected incidents: {tasks:?}");
    assert!(tasks.contains(&"herdr:term_configured"));
    assert!(tasks.contains(&"herdr:term_worktree"));
    assert!(!tasks.contains(&"herdr:term_unconfigured"));

    let state_dir = state_root.to_str().ok_or("state dir")?;
    let status = run_bin(&["status", "--state-dir", state_dir, "--at", t0.as_str()])?;
    assert!(status.contains("ARBIT"), "expected ARBIT row: {status}");
    assert!(status.contains("term_configured"), "{status}");
    assert!(status.contains("term_worktree"), "{status}");
    assert!(!status.contains("term_unconfigured"), "{status}");

    let status_json: Value = serde_json::from_str(&run_bin(&[
        "status",
        "--json",
        "--state-dir",
        state_dir,
        "--at",
        t0.as_str(),
    ])?)?;
    assert_eq!(
        status_json
            .pointer("/incidents/incidents")
            .and_then(Value::as_object)
            .map(serde_json::Map::len),
        Some(2)
    );

    let top = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        state_dir,
        "--at",
        t0.as_str(),
    ])?;
    assert!(top.contains("term_configured"), "{top}");
    assert!(top.contains("term_worktree"), "{top}");
    assert!(!top.contains("term_unconfigured"), "{top}");
    Ok(())
}

fn unknown_incident_observation(
    task: &str,
    source: Option<&str>,
) -> Result<Observation, Box<dyn Error>> {
    Ok(Observation {
        task: task.to_owned(),
        epoch: "5".into(),
        source: source.map(RepositoryId::parse).transpose()?,
        step: "agent".into(),
        harness_version: "0.5.0".into(),
        harness_build_id: None,
        attempts: 1,
        blocked: true,
        wait: None,
        evidence: Evidence::Unknown,
    })
}

fn assert_no_incidents_in_views(state_dir: &str, at: &str, forbidden: &[&str]) -> TestResult {
    let status = run_bin(&["status", "--state-dir", state_dir, "--at", at])?;
    assert!(!status.contains("ARBIT"), "{status}");
    assert!(!status.contains("Supervisor incident loop"), "{status}");
    assert!(!status.contains("incident(s)"), "{status}");
    assert!(status.contains("Alerts     none"), "{status}");
    for needle in forbidden {
        assert!(!status.contains(needle), "unexpected {needle}: {status}");
    }

    let status_json: Value = serde_json::from_str(&run_bin(&[
        "status",
        "--json",
        "--state-dir",
        state_dir,
        "--at",
        at,
    ])?)?;
    assert_eq!(
        status_json
            .pointer("/incidents/incidents")
            .and_then(Value::as_object)
            .map(serde_json::Map::len),
        Some(0)
    );
    assert_eq!(
        status_json
            .pointer("/metrics/incidents/occurrences")
            .and_then(Value::as_u64),
        Some(0)
    );

    let top = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        state_dir,
        "--at",
        at,
    ])?;
    assert!(!top.contains("ARBITRATION"), "{top}");
    assert!(!top.contains("INC "), "{top}");
    for needle in forbidden {
        assert!(!top.contains(needle), "unexpected {needle}: {top}");
    }
    Ok(())
}

#[test]
fn existing_incidents_for_unconfigured_repositories_are_resolved_and_hidden() -> TestResult {
    let tmp = TempDir::new("existing")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let t0 = ts("2026-12-24T10:00:00Z")?;
    let t1 = ts("2026-12-24T10:05:00Z")?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    state.planning_mut().incidents.observe(
        &[
            unknown_incident_observation("herdr:term_outside", None)?,
            unknown_incident_observation("other/repo#9", Some("other/repo"))?,
        ],
        &t0,
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let herdr = StubHerdr {
        snapshot: snapshot(vec![blocked_agent(
            "term_outside",
            "w1",
            Some("other/repo"),
        )?])?,
        worktrees: Vec::new(),
    };
    let policies = configured_policies(&["acme/service"], &[])?;
    let _ = run_pass_with_planning(
        &store,
        t1.clone(),
        &herdr,
        &[&adapter(t1.clone())?],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let persisted = store.load_state()?.ok_or("state")?;
    assert!(
        persisted.planning().incidents.active.is_empty(),
        "expected unconfigured incidents to be resolved from active"
    );
    assert!(
        persisted
            .planning()
            .incidents
            .incidents
            .values()
            .all(|inc| inc.resolved),
        "expected existing unconfigured incidents to be marked resolved"
    );

    let state_dir = tmp.path().to_str().ok_or("state dir")?;
    assert_no_incidents_in_views(state_dir, t1.as_str(), &["term_outside", "other/repo"])
}

#[test]
fn pre_upgrade_open_unconfigured_incident_is_hidden_in_status_and_top_before_next_pass()
-> TestResult {
    let tmp = TempDir::new("pre-upgrade")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    let t0 = ts("2026-12-24T10:00:00Z")?;

    let herdr = StubHerdr {
        snapshot: snapshot(vec![
            blocked_agent("term_configured", "w1", Some("acme/service"))?,
            blocked_agent("term_outside", "w2", Some("other/repo"))?,
        ])?,
        worktrees: Vec::new(),
    };
    let policies = configured_policies(&["acme/service"], &[])?;
    let _ = run_pass_with_planning(
        &store,
        t0.clone(),
        &herdr,
        &[&adapter(t0.clone())?],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let mut state = store.load_state()?.ok_or("state")?;
    state.planning_mut().incidents.observe(
        &[Observation {
            task: "herdr:term_outside".into(),
            epoch: "5".into(),
            source: None,
            step: "agent".into(),
            harness_version: "0.5.0".into(),
            harness_build_id: None,
            attempts: 1,
            blocked: true,
            wait: None,
            evidence: Evidence::Unknown,
        }],
        &t0,
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let obs_path = store.paths().observations_file();
    let mut obs_json: Value = serde_json::from_slice(&fs::read(&obs_path)?)?;
    if let Some(obj) = obs_json.as_object_mut() {
        obj.remove("scoped_repositories");
        obj.remove("scoped_terminals");
    }
    fs::write(&obs_path, serde_json::to_vec_pretty(&obs_json)?)?;

    let state_dir = tmp.path().to_str().ok_or("state dir")?;
    let status = run_bin(&["status", "--state-dir", state_dir, "--at", t0.as_str()])?;
    assert!(status.contains("term_configured"), "{status}");
    assert!(!status.contains("term_outside"), "{status}");

    let status_json: Value = serde_json::from_str(&run_bin(&[
        "status",
        "--json",
        "--state-dir",
        state_dir,
        "--at",
        t0.as_str(),
    ])?)?;
    assert_eq!(
        status_json
            .pointer("/incidents/incidents")
            .and_then(Value::as_object)
            .map(serde_json::Map::len),
        Some(1)
    );
    assert_eq!(
        status_json
            .pointer("/metrics/incidents/occurrences")
            .and_then(Value::as_u64),
        Some(1)
    );

    let top = run_bin(&[
        "top",
        "--snapshot",
        "--view",
        "attention",
        "--state-dir",
        state_dir,
        "--at",
        t0.as_str(),
    ])?;
    assert!(top.contains("term_configured"), "{top}");
    assert!(!top.contains("term_outside"), "{top}");
    Ok(())
}
