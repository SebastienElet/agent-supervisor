use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::support;

const COMPLETE: &str = include_str!("../fixtures/linear/complete.json");

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("linear-cli-test-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
    fn script(&self, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join(name);
        support::write_executable(&path, &format!("#!/bin/sh\nset -eu\n{body}\n"))?;
        Ok(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn standalone_command_and_run_flags_are_usable() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let _ = dir.script(
        "linear",
        &format!("cat <<'LINEAR_RESPONSE'\n{COMPLETE}\nLINEAR_RESPONSE"),
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["digest-linear", "--team", "ENG", "--json"])
        .env("HOME", &dir.0)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pass: agent_supervisor_collect::linear::LinearPass =
        serde_json::from_slice(&output.stdout)?;
    assert_eq!(pass.result.tickets().len(), 1);
    let _ = dir.script(
        "herdr",
        &format!(
            "cat <<'HERDR_RESPONSE'\n{}\nHERDR_RESPONSE",
            include_str!("../fixtures/herdr/snapshot_no_agents.json")
        ),
    )?;
    let _ = dir.script("codexbar", "exit 1")?;
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--linear-team",
            "ENG",
            "--dry-run",
            "--json",
            "--state-dir",
        ])
        .arg(&dir.0)
        .env("HOME", &dir.0)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: agent_supervisor_runtime::run::RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report.status,
        agent_supervisor_runtime::run::RunStatus::BaselineInitialized
    );
    Ok(())
}

#[test]
fn combined_repo_and_linear_team_flags_are_usable() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let _ = dir.script(
        "linear",
        &format!("cat <<'LINEAR_RESPONSE'\n{COMPLETE}\nLINEAR_RESPONSE"),
    )?;
    let _ = dir.script(
        "herdr",
        &format!(
            "cat <<'HERDR_RESPONSE'\n{}\nHERDR_RESPONSE",
            include_str!("../fixtures/herdr/snapshot_no_agents.json")
        ),
    )?;
    let _ = dir.script("codexbar", "exit 1")?;
    let _ = dir.script(
        "gh",
        &format!(
            "printf 'HTTP/2.0 200 OK\\n\\n'\ncat <<'GITHUB_RESPONSE'\n{}\nGITHUB_RESPONSE",
            include_str!("../fixtures/github_graphql_complete.json")
        ),
    )?;
    let combined_state = dir.0.join("combined-state");
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "acme/service",
            "--linear-team",
            "ENG",
            "--no-issues",
            "--min-remaining-percent",
            "10",
            "--dry-run",
            "--json",
            "--state-dir",
        ])
        .arg(&combined_state)
        .env("HOME", &dir.0)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let combined: agent_supervisor_runtime::run::RunReport =
        serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        combined.status,
        agent_supervisor_runtime::run::RunStatus::BaselineInitialized
    );
    let state = agent_supervisor_store::store::StateStore::new(
        combined_state,
        agent_supervisor_store::store::RunMode::DryRun,
    )
    .load_state()?
    .ok_or("combined state")?;
    assert!(
        state
            .adapter_memory(agent_supervisor_domain::AdapterId::Github)
            .is_some()
    );
    assert!(
        state
            .adapter_memory(agent_supervisor_domain::AdapterId::Linear)
            .is_some()
    );
    Ok(())
}
