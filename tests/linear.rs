use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

mod support;

const COMPLETE: &str = include_str!("fixtures/linear/complete.json");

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
            include_str!("fixtures/herdr/snapshot_no_agents.json")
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
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args([
            "run",
            "--repo",
            "owner/repo",
            "--linear-team",
            "ENG",
            "--dry-run",
        ])
        .output()?;
    assert!(!output.status.success());
    Ok(())
}
