#[path = "support/planning.rs"]
#[expect(
    dead_code,
    reason = "integration suites use different scheduling entry points"
)]
mod scheduling;
use scheduling::run_pass;
use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str};
use agent_supervisor_process::route::{
    Agent, CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError,
};
use agent_supervisor_runtime::run::{
    AdapterSource, HerdrSource, RunError, RunReport, RunStatus, WakeupBatch, WakeupDispatcher,
    WakeupOutcome,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, RunLockAcquisition, RunMode, StateStore,
};

#[path = "run/inspection.rs"]
mod inspection;

const HERDR_EMPTY_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_no_agents.json");
const GITHUB_COMPLETE_FIXTURE: &str = include_str!("fixtures/github_graphql_complete.json");
const CODEX_USAGE_OK: &str = include_str!("fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("fixtures/codexbar/codex_guard_ok.json");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-run-{prefix}-{}-{seq}",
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

struct StaticHerdr {
    snapshot: Result<HerdrSnapshot, String>,
}

impl StaticHerdr {
    fn ok() -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            snapshot: Ok(parse_snapshot_str(HERDR_EMPTY_FIXTURE)?),
        })
    }

    fn failing(message: &str) -> Self {
        Self {
            snapshot: Err(message.to_owned()),
        }
    }
}

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        match &self.snapshot {
            Ok(snapshot) => Ok(snapshot.clone()),
            Err(message) => Err(HerdrError::CommandFailed {
                status_code: Some(1),
                stderr: message.clone(),
            }),
        }
    }
}

struct StubCodexbar {
    usage: HashMap<Provider, Result<CommandOutput, RunnerError>>,
    guard: HashMap<(Provider, GuardWindow), Result<CommandOutput, RunnerError>>,
}

impl StubCodexbar {
    fn all_unavailable() -> Self {
        Self {
            usage: HashMap::new(),
            guard: HashMap::new(),
        }
    }
}

impl CodexbarRunner for StubCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        self.usage
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }

    fn run_guard(
        &self,
        provider: Provider,
        window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        self.guard
            .get(&(provider, window))
            .cloned()
            .unwrap_or_else(|| Err(RunnerError::SpawnFailed("codexbar unavailable".to_owned())))
    }
}

struct StubAdapter {
    adapter: AdapterId,
    result: Result<AdapterResult, String>,
}

impl StubAdapter {
    fn failing(adapter: AdapterId, message: &str) -> Self {
        Self {
            adapter,
            result: Err(message.to_owned()),
        }
    }
}

impl AdapterSource for StubAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.adapter
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        match &self.result {
            Ok(result) => Ok(result.clone()),
            Err(message) => Err(RunError::Digest(DigestError::CommandFailed {
                exit_code: Some(1),
                stderr: message.clone(),
            })),
        }
    }
}

struct RecordingDispatcher {
    outcome: Result<WakeupOutcome, String>,
    batches: Mutex<Vec<WakeupBatch>>,
}

impl RecordingDispatcher {
    const fn accepting() -> Self {
        Self {
            outcome: Ok(WakeupOutcome::Sent),
            batches: Mutex::new(Vec::new()),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            outcome: Err(message.to_owned()),
            batches: Mutex::new(Vec::new()),
        }
    }
}

impl WakeupDispatcher for RecordingDispatcher {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        if let Ok(mut guard) = self.batches.lock() {
            guard.push(batch.clone());
        }
        match &self.outcome {
            Ok(outcome) => Ok(*outcome),
            Err(message) => Err(RunError::WakeupDispatch {
                message: message.clone(),
            }),
        }
    }
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

#[path = "support/github.rs"]
mod github;
mod support;

use support::write_executable;

#[test]
fn cli_run_dry_run_and_live_switch_work_end_to_end_with_fake_binaries() -> Result<(), Box<dyn Error>>
{
    let tmp = TempDir::new("cli-e2e")?;
    let (state_root, herdr_log, gh_fixture_file, path_env) = setup_fake_cli_env(tmp.path())?;

    let pass1_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
            "--state-dir",
        ])
        .arg(&state_root)
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", &path_env)
        .output()?;
    assert!(pass1_out.status.success());
    let report1: RunReport = serde_json::from_slice(&pass1_out.stdout)?;
    assert!(report1.partial_errors.is_empty());
    assert_eq!(report1.mode, RunMode::DryRun);
    assert_eq!(report1.status, RunStatus::BaselineInitialized);
    assert_eq!(report1.route.as_ref().map(|r| r.agent), Some(Agent::Codex));
    assert!(state_root.join("dry-run").join("state.json").exists());
    assert!(!state_root.join("state.json").exists());

    let mut modified_gh: serde_json::Value = serde_json::from_slice(&fs::read(&gh_fixture_file)?)?;
    let comments = modified_gh
        .pointer_mut("/data/r0/pullRequests/nodes/0/comments/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("expected comments array in fixture")?;
    comments.push(serde_json::json!({
        "id": "IC_NEW_DRY_RUN_COMMENT",
        "author": { "login": "reviewer" },
        "createdAt": "2026-12-15T14:05:00Z",
        "updatedAt": "2026-12-15T14:05:00Z"
    }));
    fs::write(&gh_fixture_file, serde_json::to_string(&modified_gh)?)?;

    let pass2_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--json",
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
            "--state-dir",
        ])
        .arg(&state_root)
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", &path_env)
        .output()?;
    assert!(pass2_out.status.success());
    let report2: RunReport = serde_json::from_slice(&pass2_out.stdout)?;
    assert_eq!(report2.status, RunStatus::Evaluated);
    assert_eq!(report2.counters.events_detected, 1);
    assert_eq!(report2.counters.decisions_needed, 1);
    assert_eq!(report2.counters.wakeups, 0);
    assert!(!state_root.join("state.json").exists());

    let live_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "acme/service",
            "--repo",
            "acme/docs",
            "--state-dir",
        ])
        .arg(&state_root)
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", &path_env)
        .output()?;
    assert!(live_out.status.success());
    let summary = String::from_utf8(live_out.stdout)?;
    assert!(summary.contains("run [live baseline_initialized]"));
    assert!(summary.contains("wakeups=0"));

    let live_state = StateStore::new(&state_root, RunMode::Live)
        .load_state()?
        .ok_or("expected live state.json")?;
    assert!(live_state.decisions().is_empty());
    assert!(live_state.history().is_empty());
    for line in fs::read_to_string(&herdr_log)?.lines() {
        assert_eq!(line.trim(), "api snapshot");
    }

    Ok(())
}

#[test]
fn cli_rejects_a_zero_timeout() -> Result<(), Box<dyn Error>> {
    let bad_timeout = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--timeout-secs",
            "0",
        ])
        .output()?;
    assert_eq!(bad_timeout.status.code(), Some(1));
    assert!(bad_timeout.stdout.is_empty());
    assert!(!bad_timeout.stderr.is_empty());
    Ok(())
}

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let herdr_log = root.join("herdr.log");
    let gh_fixture_file = root.join("gh_body.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    let herdr_fixture_file = root.join("herdr_snapshot.json");

    fs::write(&herdr_fixture_file, HERDR_EMPTY_FIXTURE)?;
    fs::write(
        &gh_fixture_file,
        github::response(GITHUB_COMPLETE_FIXTURE, "service")?.body,
    )?;
    let docs = root.join("gh_docs.json");
    fs::write(
        &docs,
        github::response(GITHUB_COMPLETE_FIXTURE, "docs")?.body,
    )?;
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncat '{}'\n",
            herdr_log.display(),
            herdr_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\nif grep -q docs; then cat '{}'; else cat '{}'; fi\n",
            docs.display(),
            gh_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then\n  cat '{}'\n  exit 0\nfi\nif [ \"$1\" = \"guard\" ]; then\n  cat '{}'\n  exit 0\nfi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    Ok((state_root, herdr_log, gh_fixture_file, path_env))
}

#[test]
fn health_keeps_http_status_but_never_copies_raw_error_bodies() -> Result<(), Box<dyn Error>> {
    struct Unauthorized;
    impl AdapterSource for Unauthorized {
        fn adapter_id(&self) -> AdapterId {
            AdapterId::Github
        }
        fn collect(
            &self,
            _: Option<&ApiConsumption>,
            _: Timestamp,
        ) -> Result<AdapterResult, RunError> {
            Err(RunError::Digest(DigestError::HttpStatus {
                status: 401,
                body: "synthetic-private-diagnostic".to_owned(),
            }))
        }
    }
    let tmp = TempDir::new("health-errors")?;
    let store = StateStore::new(tmp.path(), RunMode::Live);
    assert!(
        run_pass(
            &store,
            ts("2026-12-15T14:00:00Z")?,
            &StaticHerdr::ok()?,
            &Unauthorized,
            &StubCodexbar::all_unavailable(),
            &RecordingDispatcher::accepting()
        )
        .is_err()
    );
    let observed = fs::read_to_string(tmp.path().join("observations.json"))?;
    assert!(observed.contains("http_401"));
    assert!(!observed.contains("synthetic-private-diagnostic"));
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["status", "--json", "--state-dir"])
        .arg(tmp.path())
        .env_clear()
        .output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("http_401"));
    Ok(())
}
