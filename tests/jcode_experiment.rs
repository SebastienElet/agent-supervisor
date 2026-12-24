#![cfg(unix)]

mod support;

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agent-supervisor-exp-cli-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn init_repo(repo: &Path) -> Result<String, Box<dyn Error>> {
    fs::create_dir_all(repo)?;
    git(repo, &["init", "-q"])?;
    git(repo, &["config", "user.name", "Test User"])?;
    git(repo, &["config", "user.email", "test@example.invalid"])?;
    fs::write(repo.join("value.txt"), "before\n")?;
    git(repo, &["add", "value.txt"])?;
    git(repo, &["commit", "-q", "-m", "chore: seed"])?;
    git(repo, &["rev-parse", "HEAD"])
}

fn write_spec(path: &Path, repo: &Path, commit: &str) -> Result<(), Box<dyn Error>> {
    let spec = serde_json::json!({
        "repository": repo,
        "commit": commit,
        "provider": "claude",
        "model": "claude-sonnet-4-5",
        "max_budget_usd": "1.00",
        "timeout_secs": 5,
        "tasks": [
            {
                "id": "task-1",
                "prompt": "Set value.txt to after",
                "test_command": ["/bin/sh", "-c", "test \"$(cat value.txt)\" = after"]
            }
        ]
    });
    fs::write(path, serde_json::to_vec_pretty(&spec)?)?;
    Ok(())
}

fn write_fake_claude(path: &Path) -> Result<(), Box<dyn Error>> {
    support::write_executable(
        path,
        r#"#!/bin/sh
printf 'after\n' > value.txt
printf '{"session_id":"cc-1","provider":"claude","model":"claude-sonnet-4-5","is_error":false,"usage":{"input_tokens":50,"output_tokens":15}}\n'
"#,
    )?;
    Ok(())
}

#[test]
fn experiment_jcode_cli_runs_matched_comparison_in_json_and_text_modes() -> TestResult {
    let dir = TempDir::new("cli")?;
    let repo = dir.path().join("repo");
    let commit = init_repo(&repo)?;
    let spec_path = dir.path().join("spec.json");
    write_spec(&spec_path, &repo, &commit)?;

    let fake_claude = dir.path().join("claude");
    write_fake_claude(&fake_claude)?;
    let fake_jcode = dir.path().join("jcode");
    support::write_executable(
        &fake_jcode,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"semver":"1.11.7"}\n'
  exit 0
fi
printf 'after\n' > value.txt
printf '{"session_id":"jc-1","provider":"claude","model":"claude-sonnet-4-5","usage":{"input_tokens":60,"output_tokens":20}}\n'
"#,
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["experiment", "jcode", "--spec"])
        .arg(&spec_path)
        .arg("--claude-bin")
        .arg(&fake_claude)
        .arg("--jcode-bin")
        .arg(&fake_jcode)
        .arg("--json")
        .output()?;
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report.get("default_harness").and_then(Value::as_str),
        Some("claude_code")
    );
    assert_eq!(
        report
            .pointer("/safety/publication_disabled")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        report
            .pointer("/safety/production_writes_disabled")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        report
            .pointer("/summary/claude_code/tests_passed")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        report
            .pointer("/summary/jcode/tests_passed")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        report.pointer("/verdict/decision").and_then(Value::as_str),
        Some("defer")
    );

    let text_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["experiment", "jcode", "--spec"])
        .arg(&spec_path)
        .arg("--claude-bin")
        .arg(&fake_claude)
        .arg("--jcode-bin")
        .arg(&fake_jcode)
        .arg("--dry-run")
        .output()?;
    assert!(text_out.status.success());
    let text = String::from_utf8(text_out.stdout)?;
    assert!(text.contains("default_harness=claude_code"));
    assert!(text.contains("decision=defer"));
    Ok(())
}

#[test]
fn experiment_jcode_cli_flags_silent_provider_drift_as_no_go() -> TestResult {
    let dir = TempDir::new("drift")?;
    let repo = dir.path().join("repo");
    let commit = init_repo(&repo)?;
    let spec_path = dir.path().join("spec.json");
    write_spec(&spec_path, &repo, &commit)?;

    let fake_claude = dir.path().join("claude");
    write_fake_claude(&fake_claude)?;
    let fake_drift = dir.path().join("jcode-drift");
    support::write_executable(
        &fake_drift,
        r#"#!/bin/sh
if [ "$1" = "version" ]; then
  printf '{"semver":"1.11.7"}\n'
  exit 0
fi
printf '{"session_id":"jc-2","provider":"openai","model":"claude-sonnet-4-5"}\n'
"#,
    )?;
    let drift_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["experiment", "jcode", "--spec"])
        .arg(&spec_path)
        .arg("--claude-bin")
        .arg(&fake_claude)
        .arg("--jcode-bin")
        .arg(&fake_drift)
        .arg("--json")
        .output()?;
    assert!(drift_out.status.success());
    let drift_report: Value = serde_json::from_slice(&drift_out.stdout)?;
    assert_eq!(
        drift_report
            .pointer("/summary/jcode/provider_drift_count")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        drift_report
            .pointer("/verdict/decision")
            .and_then(Value::as_str),
        Some("no_go")
    );
    Ok(())
}

#[test]
fn missing_jcode_leaves_existing_config_validation_and_observe_only_unaffected() -> TestResult {
    let dir = TempDir::new("missing-jcode")?;
    let config_dir = dir.path().join("config");
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(config_dir.join("prompts/start.md"), "Handle {{repo}}.\n")?;
    let claude_settings = dir.path().join("claude-settings.json");
    fs::write(&claude_settings, "{}\n")?;
    fs::write(
        config_dir.join("sources.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "github_repos": ["acme-corp/service"],
            "planning": {
                "repositories": {
                    "acme-corp/service": { "policy": "observe" }
                }
            },
            "contexts": {
                "work": {
                    "github": {
                        "repos": ["acme-corp/service"],
                        "bots": ["work-bot"]
                    }
                }
            }
        }))?,
    )?;
    fs::write(
        config_dir.join("workflows.toml"),
        format!(
            r#"version = 1
skills = ["implement"]

[profiles.default_claude]
harness = "claude"
model = "claude-sonnet-4-5"
provider_pool = "local"
settings = "{}"

[global]
prohibited = ["merge"]
[global.defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 50
action = "agent"
profile = "default_claude"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]
required_variables = ["repo"]
"#,
            claude_settings.display()
        ),
    )?;

    let empty_path_dir = dir.path().join("bin-no-jcode");
    fs::create_dir_all(&empty_path_dir)?;

    let validate = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env("PATH", &empty_path_dir)
        .args(["validate", "--config-dir"])
        .arg(&config_dir)
        .output()?;
    assert!(
        validate.status.success(),
        "validate failed without jcode in PATH: {}",
        String::from_utf8_lossy(&validate.stderr)
    );

    let repo = dir.path().join("repo");
    let commit = init_repo(&repo)?;
    let spec_path = dir.path().join("spec.json");
    write_spec(&spec_path, &repo, &commit)?;

    let observe_out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["experiment", "jcode", "--spec"])
        .arg(&spec_path)
        .arg("--jcode-bin")
        .arg(empty_path_dir.join("jcode"))
        .arg("--observe-only")
        .arg("--json")
        .output()?;
    assert!(
        observe_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&observe_out.stderr)
    );
    let observe_report: Value = serde_json::from_slice(&observe_out.stdout)?;
    assert_eq!(
        observe_report.get("observe_only").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        observe_report
            .pointer("/jcode_version/available")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert!(
        observe_report
            .get("tasks")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    Ok(())
}
