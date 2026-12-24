mod incidents_support;
mod support;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, RepositoryId,
    Timestamp,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
use agent_supervisor_process::{
    command::CommandOutput,
    herdr::{HerdrError, HerdrSnapshot, HerdrSource},
    route::{CodexbarRunner, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::{
    incidents::publish,
    run::{
        AdapterSource, BlockedConfig, DisabledWakeupDispatcher, RunError, RunPassOptions,
        execute_run_pass,
    },
};
use agent_supervisor_store::{
    incidents::{Evidence, Publication},
    session_events::SessionEventConfig,
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};
use incidents_support::{MemoryForge, TestResult, setup, time};
use serde_json::json;
use std::{fs, process::Command};

struct EmptyHerdr {
    snapshot: HerdrSnapshot,
}

impl EmptyHerdr {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let snapshot = serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {
                "workspaces": 0, "tabs": 0, "panes": 0, "agents": 0,
                "idle": 0, "working": 0, "blocked": 0, "done": 0, "unknown": 0
            },
            "agents": []
        }))?;
        Ok(Self { snapshot })
    }
}

impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.snapshot.clone())
    }
}

struct EmptyGithubAdapter;
impl AdapterSource for EmptyGithubAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        AdapterResult::new(AdapterResultInput {
            schema_version: 1,
            adapter: AdapterId::Github,
            collected_at,
            pull_requests: Vec::new(),
            tickets: Vec::new(),
            partial_errors: Vec::new(),
            api_consumption: ApiConsumption::new(
                ConsumptionUnit::Points,
                1,
                Some(99),
                Some(100),
                None,
            )
            .map_err(RunError::Validation)?,
        })
        .map_err(RunError::Validation)
    }
}

struct StubCodexbar;
impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("fixtures/codexbar/codex_usage_ok.json"),
            Provider::Antigravity => include_str!("fixtures/codexbar/antigravity_usage_ok.json"),
            Provider::Cursor => include_str!("fixtures/codexbar/cursor_usage_ok.json"),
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
            Provider::Codex => include_str!("fixtures/codexbar/codex_guard_ok.json"),
            Provider::Antigravity => include_str!("fixtures/codexbar/antigravity_guard_ok.json"),
            Provider::Cursor => include_str!("fixtures/codexbar/cursor_guard_session_ok.json"),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }
}

#[test]
fn runtime_state_survives_cut_and_cli_exposes_arbitration_and_qualification() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-runtime-{}",
        std::process::id()
    ));
    fs::create_dir_all(&root)?;
    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let (mut incidents, config, policy) = setup()?;
    let id = incidents.incidents.keys().next().ok_or("incident")?.clone();
    incidents.qualify(&id, Evidence::Unknown)?;
    let mut state = MachineState::empty(RunMode::Live, time(0)?);
    state.planning_mut().incidents = incidents;
    lock.save_state(&state)?;
    lock.release()?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["top", "--snapshot", "--state-dir"])
        .arg(&root)
        .output()?;
    assert!(output.status.success());
    let frame = String::from_utf8(output.stdout)?;
    assert!(frame.contains("ARBITRATION"));
    assert!(frame.contains("Incident"));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["incidents", "--state-dir"])
        .arg(&root)
        .args(["qualify", &id, "start-unverified"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .planning()
            .incidents
            .incidents
            .get(&id)
            .ok_or("incident")?
            .publication,
        Publication::Local
    );
    let mut incidents = state.planning().incidents.clone();
    let forge = MemoryForge::default();
    forge.cut.set(true);
    assert!(
        publish(&mut incidents, &config, &policy, &forge, &mut |incidents| {
            state.planning_mut().incidents = incidents.clone();
            lock.save_state(&state).map_err(|error| error.to_string())
        })
        .is_err()
    );
    lock.release()?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    let mut incidents = state.planning().incidents.clone();
    forge.cut.set(false);
    publish(&mut incidents, &config, &policy, &forge, &mut |incidents| {
        state.planning_mut().incidents = incidents.clone();
        lock.save_state(&state).map_err(|error| error.to_string())
    })?;
    assert_eq!(forge.writes.borrow().len(), 1);
    assert!(
        lock.load_state()?
            .ok_or("state")?
            .planning()
            .incidents
            .intents
            .values()
            .all(|intent| intent.result.is_some())
    );
    lock.release()?;
    fs::remove_dir_all(root)?;
    Ok(())
}

fn seed_pending_intent(
    store: &StateStore,
    config: &agent_supervisor_store::incidents::PublicationConfig,
    base_policy: &agent_supervisor_runtime::plan::PlanPolicy,
) -> TestResult {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    let mut trusted_policy = base_policy.clone();
    trusted_policy.repositories.insert(
        config.target.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    let mut pending_incidents = state.planning().incidents.clone();
    let forge = MemoryForge::default();
    let mut durable = pending_incidents.clone();
    assert!(
        publish(
            &mut pending_incidents,
            config,
            &trusted_policy,
            &forge,
            &mut |saved| {
                durable = saved.clone();
                Err("Cut before write".into())
            },
        )
        .is_err()
    );
    state.planning_mut().incidents = durable;
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn run_pass_with_incident_config(
    store: &StateStore,
    at: Timestamp,
    policy: &agent_supervisor_runtime::plan::PlanPolicy,
    config: &agent_supervisor_store::incidents::PublicationConfig,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    let wakeup = WakeupPolicy::default();
    let adapter = EmptyGithubAdapter;
    let herdr = EmptyHerdr::new().map_err(|error| RunError::SourceConfig {
        message: error.to_string(),
    })?;
    execute_run_pass(
        store,
        at,
        &herdr,
        &[&adapter],
        &StubCodexbar,
        &DisabledWakeupDispatcher,
        RunPassOptions {
            planning: policy,
            policy: &wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            cleanup: None,
            incidents: Some(config),
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            session_events: SessionEventConfig::default(),
        },
    )
}

#[test]
fn explicit_publish_cli_refuses_observe_target_with_clear_reason_and_zero_forge_calls() -> TestResult
{
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-observe-cli-{}",
        std::process::id()
    ));
    let bin = root.join("bin");
    fs::create_dir_all(&bin)?;
    let gh_log = root.join("gh.log");
    support::write_executable(
        &bin.join("gh"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
            gh_log.display()
        ),
    )?;
    let config_path = root.join("sources.json");
    fs::write(
        &config_path,
        serde_json::to_string_pretty(&json!({
            "github_repos": ["acme-corp/service", "acme-corp/harness"],
            "planning": {
                "repositories": {
                    "acme-corp/service": { "policy": "trusted", "user": "work-bot" },
                    "acme-corp/harness": { "policy": "observe" }
                }
            },
            "incidents": {
                "target": "acme-corp/harness",
                "allowed_sources": ["acme-corp/service"]
            }
        }))?,
    )?;

    let store = StateStore::new(&root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let (incidents, config, policy) = setup()?;
    let mut state = MachineState::empty(RunMode::Live, time(0)?);
    state.planning_mut().incidents = incidents;
    lock.save_state(&state)?;
    lock.release()?;

    let run_publish = || {
        Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["incidents", "--state-dir"])
            .arg(&root)
            .arg("--config")
            .arg(&config_path)
            .arg("publish")
            .env("PATH", &bin)
            .output()
    };

    let output = run_publish()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.to_ascii_lowercase().contains("observe"),
        "expected observe refusal on stderr: {stderr}"
    );
    assert!(!gh_log.exists(), "gh should not be invoked");

    seed_pending_intent(&store, &config, &policy)?;
    let output = run_publish()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.to_ascii_lowercase().contains("observe")
            && stderr.to_ascii_lowercase().contains("pending"),
        "expected pending observe refusal on stderr: {stderr}"
    );
    assert!(
        !gh_log.exists(),
        "gh should not be invoked during refused recovery"
    );
    let reloaded = store.load_state()?.ok_or("state")?;
    assert!(
        reloaded
            .planning()
            .incidents
            .intents
            .values()
            .any(|intent| intent.result.is_none())
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn automatic_run_pass_refuses_observe_target_and_keeps_dry_run_operational() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "supervisor-incident-observe-auto-{}",
        std::process::id()
    ));
    let store = StateStore::new(&root, RunMode::Live);
    let (incidents, config, mut policy) = setup()?;
    policy.repositories.insert(
        RepositoryId::parse("acme-corp/service")?,
        RepositoryRule {
            policy: RepositoryPolicy::Trusted,
            user: Some("work-bot".into()),
            active_cap: None,
        },
    );
    policy.repositories.insert(
        config.target.clone(),
        RepositoryRule {
            policy: RepositoryPolicy::Observe,
            ..RepositoryRule::default()
        },
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy".into());
    };
    let mut state = MachineState::empty(RunMode::Live, time(0)?);
    state.planning_mut().incidents = incidents;
    lock.save_state(&state)?;
    lock.release()?;

    match run_pass_with_incident_config(&store, time(1)?, &policy, &config) {
        Err(RunError::SourceConfig { message }) => {
            assert!(
                message.to_ascii_lowercase().contains("observe"),
                "missing observe reason: {message}"
            );
        }
        other => {
            return Err(format!("expected SourceConfig observe refusal, got: {other:?}").into());
        }
    }
    let persisted = store.load_state()?.ok_or("state")?;
    assert!(persisted.planning().incidents.intents.is_empty());

    seed_pending_intent(&store, &config, &policy)?;
    match run_pass_with_incident_config(&store, time(2)?, &policy, &config) {
        Err(RunError::SourceConfig { message }) => {
            assert!(
                message.to_ascii_lowercase().contains("observe")
                    && message.to_ascii_lowercase().contains("pending"),
                "missing pending observe reason: {message}"
            );
        }
        other => {
            return Err(format!("expected SourceConfig pending refusal, got: {other:?}").into());
        }
    }
    let persisted = store.load_state()?.ok_or("state")?;
    assert!(
        persisted
            .planning()
            .incidents
            .intents
            .values()
            .any(|intent| intent.result.is_none())
    );

    let dry_store = StateStore::new(&root, RunMode::DryRun);
    let dry_report = run_pass_with_incident_config(&dry_store, time(1)?, &policy, &config)?;
    assert_eq!(dry_report.mode, RunMode::DryRun);
    fs::remove_dir_all(root)?;
    Ok(())
}
