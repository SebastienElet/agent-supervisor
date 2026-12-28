use std::{path::PathBuf, process::Command, time::Duration};

use agent_supervisor_domain::{AgentStatus, HerdrId};
use serde::Deserialize;
use serde_json::Value;

use crate::command::{CommandOutput, RunnerError, execute_command};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WorkspaceSummary {
    #[serde(rename = "workspace_id")]
    pub id: HerdrId,
    pub label: Option<String>,
    pub agent_status: AgentStatus,
    pub worktree: Option<WorkspaceWorktree>,
    pub tab_count: usize,
    pub pane_count: usize,
    #[serde(skip)]
    pub terminal_id: Option<HerdrId>,
    #[serde(skip)]
    pub pane_id: Option<HerdrId>,
    #[serde(skip)]
    pub agent_name: Option<String>,
    #[serde(skip)]
    pub completion_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WorkspaceWorktree {
    pub checkout_path: PathBuf,
    pub is_linked_worktree: bool,
}

pub trait HerdrWorkspacePort {
    /// # Errors
    /// Returns a machine-readable reason if listing Herdr workspaces fails.
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String>;

    /// # Errors
    /// Returns a machine-readable reason if closing the Herdr workspace fails.
    fn close_workspace(&self, workspace_id: &HerdrId) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy)]
pub struct SystemHerdrWorkspaceAdapter {
    pub timeout: Duration,
}

impl SystemHerdrWorkspaceAdapter {
    fn execute(&self, command: &mut Command) -> Result<CommandOutput, String> {
        execute_command(command, self.timeout).map_err(|error| {
            match error {
                RunnerError::TimedOut { .. } => "command_timeout",
                RunnerError::OutputTooLarge { .. } => "command_output_too_large",
                RunnerError::InvalidUtf8 => "command_invalid_utf8",
                RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "command_unavailable",
            }
            .to_owned()
        })
    }

    pub(super) fn close_workspace_with(
        workspace_id: &HerdrId,
        execute: impl FnOnce(&mut Command) -> Result<CommandOutput, String>,
    ) -> Result<(), String> {
        let output =
            execute(Command::new("herdr").args(["workspace", "close", workspace_id.as_str()]))?;
        if output.exit_code != Some(0) || !output.stderr.is_empty() {
            return Err("workspace_close_failed".to_owned());
        }
        Ok(())
    }
}

impl HerdrWorkspacePort for SystemHerdrWorkspaceAdapter {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        let output = self.execute(Command::new("herdr").args(["api", "snapshot"]))?;
        if output.exit_code != Some(0) || !output.stderr.is_empty() {
            return Err("workspace_snapshot_failed".to_owned());
        }
        workspace_summaries(&output.stdout)
    }

    fn close_workspace(&self, workspace_id: &HerdrId) -> Result<(), String> {
        Self::close_workspace_with(workspace_id, |command| self.execute(command))
    }
}

pub(super) fn workspace_summaries(stdout: &str) -> Result<Vec<WorkspaceSummary>, String> {
    let snapshot =
        super::super::parse_snapshot_str(stdout).map_err(|_| "invalid_workspace_snapshot")?;
    let raw: Value = serde_json::from_str(stdout).map_err(|_| "invalid_workspace_snapshot")?;
    let mut workspaces: Vec<WorkspaceSummary> = serde_json::from_value(
        raw.pointer("/result/snapshot/workspaces")
            .ok_or("invalid_workspace_snapshot")?
            .clone(),
    )
    .map_err(|_| "invalid_workspace_snapshot")?;
    let named_agents = raw
        .pointer("/result/snapshot/agents")
        .and_then(Value::as_array)
        .ok_or("invalid_workspace_snapshot")?;
    for workspace in &mut workspaces {
        if workspace.pane_count == 1
            && workspace.tab_count == 1
            && let Some(agent) = snapshot
                .agents()
                .iter()
                .find(|agent| agent.workspace_id() == &workspace.id)
        {
            workspace.terminal_id = Some(agent.terminal_id().clone());
            workspace.pane_id = Some(agent.pane_id().clone());
            workspace.agent_name = named_agents
                .iter()
                .find(|row| {
                    row.get("terminal_id").and_then(Value::as_str)
                        == Some(agent.terminal_id().as_str())
                })
                .and_then(|row| row.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            workspace.agent_status = agent.status();
            workspace.completion_seq = agent.completion_seq();
        }
    }
    Ok(workspaces)
}
