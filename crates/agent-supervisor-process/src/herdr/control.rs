use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::{AgentStatus, HerdrId};
use serde::Deserialize;
use serde_json::Value;

use crate::command::{CommandOutput, JsonCommandRunner, RunnerError, execute_command};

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

    fn close_workspace_with(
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

fn workspace_summaries(stdout: &str) -> Result<Vec<WorkspaceSummary>, String> {
    let snapshot = super::parse_snapshot_str(stdout).map_err(|_| "invalid_workspace_snapshot")?;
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
        }
    }
    Ok(workspaces)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchWorkspace {
    pub workspace_id: Option<String>,
    pub checkout_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPane {
    pub workspace_id: Option<String>,
    pub terminal_id: Option<String>,
    pub pane_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchSession {
    pub terminal_id: String,
    pub pane_id: String,
    pub agent: Option<String>,
    pub status: String,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchSnapshot {
    pub workspaces: Vec<DispatchWorkspace>,
    pub panes: Vec<DispatchPane>,
    pub agents: Vec<DispatchSession>,
}

impl DispatchSnapshot {
    #[must_use]
    pub fn session(&self, terminal: &str) -> Option<DispatchSession> {
        self.agents
            .iter()
            .find(|agent| agent.terminal_id == terminal)
            .cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedWorktree {
    pub workspace_id: HerdrId,
    pub root_pane_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct AgentStartRequest<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub pane_id: &'a str,
    pub model: Option<&'a str>,
    pub settings: Option<&'a Path>,
}

pub trait HerdrControlPort {
    /// # Errors
    /// Returns an error if reading or validating the Herdr snapshot fails.
    fn snapshot(&self) -> Result<DispatchSnapshot, String>;

    /// # Errors
    /// Returns an error if opening or creating the Herdr worktree is unconfirmed.
    fn prepare_worktree(
        &self,
        open: bool,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<PreparedWorktree, String>;

    /// # Errors
    /// Returns an error if worktree removal is unconfirmed.
    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), String>;

    /// # Errors
    /// Returns an error if starting the Herdr agent fails.
    fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), String>;

    /// # Errors
    /// Returns an error if prompting the Herdr agent fails.
    fn prompt_agent(&self, pane_id: &str, prompt: &str) -> Result<(), String>;

    /// # Errors
    /// Returns an error if focusing the Herdr pane fails.
    fn focus_pane(&self, pane_id: &str) -> Result<(), String>;
}

pub struct HerdrCliAdapter<'a> {
    pub commands: &'a dyn JsonCommandRunner,
}

impl HerdrControlPort for HerdrCliAdapter<'_> {
    fn snapshot(&self) -> Result<DispatchSnapshot, String> {
        let value = self
            .commands
            .run("herdr", &["api".to_owned(), "snapshot".to_owned()])?;
        let snapshot = value
            .pointer("/result/snapshot")
            .ok_or_else(|| "missing Herdr snapshot".to_owned())?;
        let raw_workspaces = snapshot
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or_else(|| "incomplete Herdr snapshot".to_owned())?;
        let raw_panes = snapshot
            .get("panes")
            .and_then(Value::as_array)
            .ok_or_else(|| "incomplete Herdr snapshot".to_owned())?;
        let raw_agents = snapshot
            .get("agents")
            .and_then(Value::as_array)
            .ok_or_else(|| "incomplete Herdr snapshot".to_owned())?;

        let workspaces = raw_workspaces
            .iter()
            .map(|workspace| DispatchWorkspace {
                workspace_id: workspace
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                checkout_path: workspace
                    .pointer("/worktree/checkout_path")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
            .collect();
        let panes = raw_panes
            .iter()
            .map(|pane| DispatchPane {
                workspace_id: pane
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                terminal_id: pane
                    .get("terminal_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                pane_id: pane
                    .get("pane_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
            .collect();
        let agents = raw_agents
            .iter()
            .filter_map(|agent| {
                Some(DispatchSession {
                    terminal_id: agent.get("terminal_id")?.as_str()?.to_owned(),
                    pane_id: agent.get("pane_id")?.as_str()?.to_owned(),
                    agent: agent
                        .get("agent")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    status: agent.get("agent_status")?.as_str()?.to_owned(),
                    state_change_seq: agent
                        .get("state_change_seq")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    completion_seq: agent.get("completion_seq").and_then(Value::as_u64),
                })
            })
            .collect();

        Ok(DispatchSnapshot {
            workspaces,
            panes,
            agents,
        })
    }

    fn prepare_worktree(
        &self,
        open: bool,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<PreparedWorktree, String> {
        let mut operation = vec![
            "worktree".to_owned(),
            if open { "open" } else { "create" }.to_owned(),
            "--cwd".to_owned(),
            cwd.to_string_lossy().into_owned(),
            "--branch".to_owned(),
            branch.to_owned(),
            "--label".to_owned(),
            label.to_owned(),
            "--no-focus".to_owned(),
        ];
        if let Some(base) = base.filter(|_| !open) {
            operation.extend(["--base".to_owned(), base.to_owned()]);
        }
        let created = self.commands.run("herdr", &operation)?;
        let expected = if open {
            "worktree_opened"
        } else {
            "worktree_created"
        };
        if created.pointer("/result/type").and_then(Value::as_str) != Some(expected) {
            return Err("missing confirmation of a new Herdr workspace".to_owned());
        }
        let workspace_id = created
            .pointer("/result/workspace/workspace_id")
            .and_then(Value::as_str)
            .filter(|id| !id.starts_with('-'))
            .and_then(|id| HerdrId::parse(id).ok())
            .ok_or_else(|| "missing or invalid created workspace ID".to_owned())?;
        let root_pane_id = created
            .pointer("/result/root_pane/pane_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(PreparedWorktree {
            workspace_id,
            root_pane_id,
        })
    }

    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), String> {
        let response = self.commands.run(
            "herdr",
            &[
                "worktree".to_owned(),
                "remove".to_owned(),
                "--workspace".to_owned(),
                workspace.as_str().to_owned(),
            ],
        )?;
        if response.pointer("/result/type").and_then(Value::as_str) != Some("worktree_removed")
            || response
                .pointer("/result/workspace_id")
                .and_then(Value::as_str)
                != Some(workspace.as_str())
        {
            return Err("worktree removal was not confirmed".to_owned());
        }
        Ok(())
    }

    fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), String> {
        let mut arguments = vec![
            "agent".to_owned(),
            "start".to_owned(),
            request.name.to_owned(),
            "--kind".to_owned(),
            request.kind.to_owned(),
            "--pane".to_owned(),
            request.pane_id.to_owned(),
            "--timeout".to_owned(),
            "10000".to_owned(),
        ];
        if request.model.is_some() || request.settings.is_some() {
            arguments.push("--".to_owned());
            if let Some(model) = request.model {
                arguments.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(settings) = request.settings {
                arguments.extend([
                    "--settings".to_owned(),
                    settings.to_string_lossy().into_owned(),
                ]);
            }
        }
        self.commands.run("herdr", &arguments)?;
        Ok(())
    }

    fn prompt_agent(&self, pane_id: &str, prompt: &str) -> Result<(), String> {
        self.commands.run(
            "herdr",
            &[
                "agent".to_owned(),
                "prompt".to_owned(),
                pane_id.to_owned(),
                prompt.to_owned(),
                "--wait".to_owned(),
                "--until".to_owned(),
                "working".to_owned(),
                "--until".to_owned(),
                "blocked".to_owned(),
                "--timeout".to_owned(),
                "10000".to_owned(),
            ],
        )?;
        Ok(())
    }

    fn focus_pane(&self, pane_id: &str) -> Result<(), String> {
        self.commands.run(
            "herdr",
            &["agent".to_owned(), "focus".to_owned(), pane_id.to_owned()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn workspace_close_accepts_herdr_success_with_exact_arguments()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = HerdrId::parse("w266")?;
        SystemHerdrWorkspaceAdapter::close_workspace_with(&id, |command| {
            assert_eq!(command.get_program(), "herdr");
            assert!(command.get_args().eq(["workspace", "close", "w266"]));
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: json!({"id": "cli:workspace:close", "result": {"type": "ok"}}).to_string(),
                stderr: String::new(),
            })
        })?;
        Ok(())
    }

    #[test]
    fn workspace_summary_reads_live_name_from_agent_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut raw: Value = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))?;
        let snapshot = raw.pointer_mut("/result/snapshot").ok_or("snapshot")?;
        *snapshot
            .pointer_mut("/panes/0/agent_status")
            .ok_or("pane status")? = json!("done");
        let agents = snapshot.get_mut("agents").ok_or("agents")?;
        *agents = json!([{
            "name": "work-bot-example",
            "agent": "codex",
            "agent_status": "done",
            "workspace_id": "w1",
            "tab_id": "w1:t1",
            "pane_id": "w1:p1",
            "terminal_id": "term_shell_1",
            "revision": 1,
            "focused": true
        }]);
        let summaries = workspace_summaries(&raw.to_string())?;
        let workspace = summaries.first().ok_or("workspace summary")?;
        assert_eq!(workspace.agent_name.as_deref(), Some("work-bot-example"));
        assert_eq!(workspace.label.as_deref(), Some("shell-only"));
        assert_eq!(
            workspace.pane_id.as_ref().map(HerdrId::as_str),
            Some("w1:p1")
        );
        assert_eq!(workspace.agent_status, AgentStatus::Done);
        Ok(())
    }
}
