use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_process::herdr::{AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrId};
use serde_json::{Map, Value, json};

use crate::support;

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

pub(crate) const MIXED_FIXTURE: &str =
    include_str!("../../../../../tests/fixtures/herdr/snapshot_mixed_statuses.json");
pub(crate) const NO_AGENTS_FIXTURE: &str =
    include_str!("../../../../../tests/fixtures/herdr/snapshot_no_agents.json");
pub(crate) const ERROR_FIXTURE: &str =
    include_str!("../../../../../tests/fixtures/herdr/error_response.json");

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path =
            std::env::temp_dir().join(format!("agent-supervisor-process-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn write_executable(
    dir: &Path,
    name: &str,
    body: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join(name);
    support::write_executable(&path, body)?;
    Ok(path)
}

pub(crate) fn parse_fixture_json(raw: &str) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_str(raw)?)
}

pub(crate) fn snapshot_map_mut(
    payload: &mut Value,
) -> Result<&mut Map<String, Value>, Box<dyn Error>> {
    payload
        .get_mut("result")
        .and_then(|v| v.get_mut("snapshot"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "expected result.snapshot JSON object".into())
}

pub(crate) fn set_snapshot_field(payload: &mut Value, field: &str, value: Value) -> TestResult {
    snapshot_map_mut(payload)?.insert(field.to_owned(), value);
    Ok(())
}

pub(crate) fn set_snapshot_item_field(
    payload: &mut Value,
    collection: &str,
    index: usize,
    field: &str,
    value: Value,
) -> TestResult {
    snapshot_map_mut(payload)?
        .get_mut(collection)
        .and_then(Value::as_array_mut)
        .and_then(|items| items.get_mut(index))
        .and_then(Value::as_object_mut)
        .ok_or("expected target object in snapshot array")?
        .insert(field.to_owned(), value);
    Ok(())
}

pub(crate) fn sample_agent(
    terminal_id: &str,
    pane_id: &str,
    status: AgentStatus,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        issue_key: None,
        repository: None,
        workspace_id: HerdrId::parse("w1")?,
        tab_id: HerdrId::parse("w1:t1")?,
        pane_id: HerdrId::parse(pane_id)?,
        agent: Some(NonEmptyText::parse("codex")?),
        status,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
    }))
}

pub(crate) fn run_git(checkout: &Path, args: &[&str]) -> TestResult {
    let status = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(checkout)
        .args(args)
        .status()?;
    assert!(status.success(), "git {args:?} failed with {status}");
    Ok(())
}

pub(crate) fn init_git_checkout(checkout: &Path, branch: &str, remote: &str) -> TestResult {
    fs::create_dir(checkout)?;
    run_git(checkout, &["init", "--quiet", "--initial-branch", branch])?;
    run_git(checkout, &["remote", "add", "origin", remote])?;
    Ok(())
}

pub(crate) fn write_snapshot_herdr(dir: &Path, payload: &Value) -> Result<PathBuf, Box<dyn Error>> {
    let fixture = dir.join("snapshot.json");
    fs::write(&fixture, serde_json::to_vec(payload)?)?;
    write_executable(
        dir,
        "herdr",
        &format!("#!/bin/sh\n/bin/cat '{}'\n", fixture.display()),
    )
}

pub(crate) fn two_workspace_payload(ws1: &Path, ws2: &Path) -> Result<Value, Box<dyn Error>> {
    let mut raw: Value = serde_json::from_str(MIXED_FIXTURE)?;
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/checkout_path")
        .ok_or("checkout path 0")? = json!(ws1);
    *raw.pointer_mut("/result/snapshot/workspaces/1/worktree/checkout_path")
        .ok_or("checkout path 1")? = json!(ws2);
    Ok(raw)
}
