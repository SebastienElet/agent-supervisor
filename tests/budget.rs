use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_planning::budget::BudgetBlockReason;
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::usage::GROK_BOT_WINDOW_ID;
use agent_supervisor_runtime::run::RunReport;
use serde_json::{Value, json};

mod support;
use support::write_executable;

const HERDR_EMPTY_FIXTURE: &str = include_str!("fixtures/herdr/snapshot_no_agents.json");
const CODEX_USAGE_OK: &str = include_str!("fixtures/codexbar/codex_usage_ok.json");
const CODEX_GUARD_OK: &str = include_str!("fixtures/codexbar/codex_guard_ok.json");
const CURSOR_USAGE_OK: &str = include_str!("fixtures/codexbar/cursor_usage_ok.json");

fn assert_approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "expected {expected}, got {actual}"
    );
}

fn cursor_fixture_with_grok_bot(used_percent: &Value) -> Result<String, Box<dyn Error>> {
    let mut parsed: Value = serde_json::from_str(CURSOR_USAGE_OK)?;
    let extras = parsed
        .as_array_mut()
        .and_then(|arr| arr.first_mut())
        .and_then(|entry| entry.get_mut("usage"))
        .and_then(|usage| usage.get_mut("extraRateWindows"))
        .and_then(Value::as_array_mut)
        .ok_or("cursor fixture missing extraRateWindows")?;
    for item in extras {
        if item.get("id").and_then(Value::as_str) == Some(GROK_BOT_WINDOW_ID) {
            let window = item
                .get_mut("window")
                .and_then(Value::as_object_mut)
                .ok_or("cursor-grok-bot missing window object")?;
            window.insert("usedPercent".to_owned(), used_percent.clone());
        }
    }
    Ok(serde_json::to_string(&parsed)?)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "agent-supervisor-budget-cli-{prefix}-{}-{seq}",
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

fn setup_fake_cli_env(root: &Path) -> Result<(PathBuf, String), Box<dyn Error>> {
    let bin_dir = root.join("bin");
    let state_dir = root.join("state");
    fs::create_dir_all(&bin_dir)?;

    let herdr_file = root.join("herdr.json");
    let gh_file = root.join("gh.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
    fs::write(&herdr_file, HERDR_EMPTY_FIXTURE)?;
    fs::write(
        &gh_file,
        include_str!("fixtures/github_graphql_complete.json"),
    )?;
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!("#!/bin/sh\ncat '{}'\n", herdr_file.display()),
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\ncat > /dev/null\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncat '{}'\n",
            gh_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = \"guard\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    Ok((state_dir, path_env))
}

#[test]
fn cli_uses_configured_weekday_hours_in_run_and_preview() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cli-window")?;
    let (state_dir, path_env) = setup_fake_cli_env(tmp.path())?;
    let config = tmp.path().join("config.toml");
    let wakeup = WakeupPolicy::default().with_weekday_hours(9, 17)?;
    fs::write(
        &config,
        "version = 1\n[wakeup]\nwindow_start_hour = 9\nwindow_end_hour = 17\n",
    )?;
    for command in ["run", "tick"] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                command,
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--config",
            ])
            .arg(&config)
            .arg("--state-dir")
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &path_env)
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: RunReport = serde_json::from_slice(&out.stdout)?;
        let input = report
            .plan
            .and_then(|plan| plan.input)
            .ok_or("plan input")?;
        assert_eq!(input.policy.wakeup, wakeup, "{command}");
    }
    Ok(())
}

#[test]
fn cli_run_validates_configurable_budget_cost_flags() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cli-budget-flags")?;
    let (state_dir, path_env) = setup_fake_cli_env(tmp.path())?;

    for cost in ["0.04", "0.06", "0.09"] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args([
                "run",
                "--dry-run",
                "--json",
                "--repo",
                "acme/service",
                "--wakeup-cost-percent",
                cost,
                "--morning-reports-cost-percent",
                "0.20",
                "--state-dir",
            ])
            .arg(&state_dir)
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", &path_env)
            .output()?;
        assert!(
            out.status.success(),
            "expected success for cost={cost}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: RunReport = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report.counters.wakeups, 0);
    }

    for args in [
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "0",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent=-0.05",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--wakeup-cost-percent",
            "NaN",
        ],
        vec![
            "run",
            "--dry-run",
            "--repo",
            "acme/service",
            "--morning-reports-cost-percent",
            "150",
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(&args)
            .output()?;
        assert_eq!(out.status.code(), Some(1), "expected exit 1 for {args:?}");
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
    }
    Ok(())
}

#[path = "budget/toml_cli.rs"]
mod toml_cli;
