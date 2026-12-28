mod workspaces;
#[cfg(test)]
use workspaces::workspace_summaries;
pub use workspaces::{
    HerdrWorkspacePort, SystemHerdrWorkspaceAdapter, WorkspaceSummary, WorkspaceWorktree,
};

use std::path::{Path, PathBuf};

use agent_supervisor_domain::HerdrId;
use serde_json::Value;

use crate::command::JsonCommandRunner;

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
    pub created_checkout: bool,
    pub already_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeTarget<'a> {
    Branch(&'a str),
    Path(&'a Path),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCreateOutcome {
    Created(PreparedWorktree),
    AlreadyExists {
        checkout_path: Option<PathBuf>,
        failure: String,
    },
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
    /// Returns an error if creating the Herdr worktree fails for a reason other than an existing
    /// checkout or branch collision.
    fn create_worktree(
        &self,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, String>;

    /// # Errors
    /// Returns an error if opening the Herdr worktree is unconfirmed.
    fn open_worktree(
        &self,
        cwd: &Path,
        target: WorktreeTarget<'_>,
        label: &str,
    ) -> Result<PreparedWorktree, String>;

    /// # Errors
    /// Returns an error if worktree removal is unconfirmed.
    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), String>;

    /// # Errors
    /// Returns an error if closing the Herdr workspace fails.
    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), String>;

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

fn is_worktree_collision(failure: &str) -> bool {
    failure.contains("already exists")
        || failure.contains("already checked out at")
        || failure.contains("already used by worktree at")
}

fn collision_checkout_path(failure: &str) -> Option<PathBuf> {
    let path = if let Some((_, rest)) = failure
        .split_once("already checked out at '")
        .or_else(|| failure.split_once("already used by worktree at '"))
    {
        rest.lines().next()?.rsplit_once('\'')?.0
    } else {
        let (before, _) = failure.split_once("' already exists")?;
        before.rsplit_once("fatal: '")?.1
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn parse_prepared_worktree(
    response: &Value,
    created_checkout: bool,
) -> Result<PreparedWorktree, String> {
    let expected = if created_checkout {
        "worktree_created"
    } else {
        "worktree_opened"
    };
    if response.pointer("/result/type").and_then(Value::as_str) != Some(expected) {
        return Err("missing confirmation of a new Herdr workspace".to_owned());
    }
    let workspace_id = response
        .pointer("/result/workspace/workspace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.starts_with('-'))
        .and_then(|id| HerdrId::parse(id).ok())
        .ok_or_else(|| "missing or invalid created workspace ID".to_owned())?;
    let root_pane_id = response
        .pointer("/result/root_pane/pane_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(PreparedWorktree {
        workspace_id,
        root_pane_id,
        created_checkout,
        already_open: response
            .pointer("/result/already_open")
            .and_then(Value::as_bool)
            == Some(true),
    })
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

    fn create_worktree(
        &self,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, String> {
        let mut args = vec![
            "worktree".to_owned(),
            "create".to_owned(),
            "--cwd".to_owned(),
            cwd.to_string_lossy().into_owned(),
            "--branch".to_owned(),
            branch.to_owned(),
            "--label".to_owned(),
            label.to_owned(),
            "--no-focus".to_owned(),
        ];
        if let Some(base) = base {
            args.extend(["--base".to_owned(), base.to_owned()]);
        }
        match self.commands.run("herdr", &args) {
            Ok(created) => Ok(WorktreeCreateOutcome::Created(parse_prepared_worktree(
                &created, true,
            )?)),
            Err(failure) if is_worktree_collision(&failure) => {
                Ok(WorktreeCreateOutcome::AlreadyExists {
                    checkout_path: collision_checkout_path(&failure),
                    failure,
                })
            }
            Err(failure) => Err(failure),
        }
    }

    fn open_worktree(
        &self,
        cwd: &Path,
        target: WorktreeTarget<'_>,
        label: &str,
    ) -> Result<PreparedWorktree, String> {
        let (flag, value) = match target {
            WorktreeTarget::Branch(branch) => ("--branch", branch.to_owned()),
            WorktreeTarget::Path(path) => ("--path", path.to_string_lossy().into_owned()),
        };
        let args = vec![
            "worktree".to_owned(),
            "open".to_owned(),
            "--cwd".to_owned(),
            cwd.to_string_lossy().into_owned(),
            flag.to_owned(),
            value,
            "--label".to_owned(),
            label.to_owned(),
            "--no-focus".to_owned(),
        ];
        let opened = self.commands.run("herdr", &args)?;
        parse_prepared_worktree(&opened, false)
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

    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), String> {
        let response = self.commands.run(
            "herdr",
            &[
                "workspace".to_owned(),
                "close".to_owned(),
                workspace.as_str().to_owned(),
            ],
        )?;
        if response.get("result").is_none_or(Value::is_null) {
            return Err("workspace close was not confirmed".to_owned());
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
mod tests;
