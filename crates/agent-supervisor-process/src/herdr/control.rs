mod error;
pub(super) mod parse;
mod workspaces;

pub use error::{HERDR_AGENT_NAME_TAKEN_CODE, HerdrControlError};
#[cfg(test)]
use workspaces::workspace_summaries;
pub use workspaces::{
    HerdrWorkspacePort, SystemHerdrWorkspaceAdapter, WorkspaceSummary, WorkspaceWorktree,
};

use std::path::{Path, PathBuf};

use agent_supervisor_domain::{HerdrId, HerdrRuntime};
use serde_json::Value;

use crate::command::JsonCommandRunner;

use parse::{
    collision_checkout_path, is_worktree_collision, parse_dispatch_snapshot,
    parse_prepared_worktree,
};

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
    pub name: Option<String>,
    pub terminal_id: String,
    pub pane_id: String,
    pub agent: Option<String>,
    pub status: String,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    pub managed: bool,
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

    pub fn live_agent_names(&self) -> impl Iterator<Item = &str> {
        self.agents
            .iter()
            .filter_map(|agent| agent.name.as_deref())
            .filter(|name| !name.is_empty())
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
    pub session_id: Option<&'a str>,
    pub append_system_prompt_file: Option<&'a Path>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedAgent {
    pub workspace_id: HerdrId,
    pub terminal_id: HerdrId,
    pub pane_id: HerdrId,
    pub checkout_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStartResult {
    Unchanged,
    Spawned(StartedAgent),
    NotReadyLive {
        started: StartedAgent,
        code: String,
        message: Option<String>,
    },
}

pub trait HerdrControlPort {
    #[must_use]
    fn runtime(&self) -> HerdrRuntime {
        HerdrRuntime::Tui
    }

    /// # Errors
    /// Returns an error if reading or validating the Herdr snapshot fails.
    fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError>;

    /// # Errors
    /// Returns an error if creating the Herdr worktree fails for a reason other than an existing
    /// checkout or branch collision.
    fn create_worktree(
        &self,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, HerdrControlError>;

    /// # Errors
    /// Returns an error if opening the Herdr worktree is unconfirmed.
    fn open_worktree(
        &self,
        cwd: &Path,
        target: WorktreeTarget<'_>,
        label: &str,
    ) -> Result<PreparedWorktree, HerdrControlError>;

    /// # Errors
    /// Returns an error if worktree removal is unconfirmed.
    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), HerdrControlError>;

    /// # Errors
    /// Returns an error if closing the Herdr workspace fails.
    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), HerdrControlError>;

    /// # Errors
    /// Returns an error if starting the Herdr agent fails.
    fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError>;

    /// Starts an agent and optionally returns updated session topology (used by Herdr Core).
    ///
    /// # Errors
    /// Returns an error if starting the Herdr agent fails before a live session exists.
    fn start_agent_session(
        &self,
        request: &AgentStartRequest<'_>,
    ) -> Result<AgentStartResult, HerdrControlError> {
        self.start_agent(request)
            .map(|()| AgentStartResult::Unchanged)
    }

    /// # Errors
    /// Returns an error if prompting the Herdr agent fails.
    fn prompt_agent(&self, pane_id: &str, prompt: &str) -> Result<(), HerdrControlError>;

    /// # Errors
    /// Returns an error if sending logical keys to the Herdr agent fails.
    fn send_keys(&self, pane_id: &str, keys: &[&str]) -> Result<(), HerdrControlError>;

    /// # Errors
    /// Returns an error if focusing the Herdr pane fails.
    fn focus_pane(&self, pane_id: &str) -> Result<(), HerdrControlError>;
}

pub struct HerdrCliAdapter<'a> {
    pub commands: &'a dyn JsonCommandRunner,
}

impl HerdrCliAdapter<'_> {
    fn run_herdr_raw(&self, args: &[&str]) -> Result<Value, String> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        self.commands.run("herdr", &owned)
    }

    fn run_herdr(&self, args: &[&str]) -> Result<Value, HerdrControlError> {
        self.run_herdr_raw(args)
            .map_err(HerdrControlError::from_cli_error)
    }
}

impl HerdrControlPort for HerdrCliAdapter<'_> {
    fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError> {
        let value = self.run_herdr(&["api", "snapshot"])?;
        parse_dispatch_snapshot(&value)
    }

    fn create_worktree(
        &self,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, HerdrControlError> {
        let cwd_str = cwd.to_string_lossy();
        let mut args = vec![
            "worktree",
            "create",
            "--cwd",
            &cwd_str,
            "--branch",
            branch,
            "--label",
            label,
            "--no-focus",
        ];
        if let Some(base) = base {
            args.extend(["--base", base]);
        }
        match self.run_herdr_raw(&args) {
            Ok(created) => Ok(WorktreeCreateOutcome::Created(parse_prepared_worktree(
                &created, true,
            )?)),
            Err(failure) if is_worktree_collision(&failure) => {
                Ok(WorktreeCreateOutcome::AlreadyExists {
                    checkout_path: collision_checkout_path(&failure),
                    failure,
                })
            }
            Err(failure) => Err(HerdrControlError::from_cli_error(failure)),
        }
    }

    fn open_worktree(
        &self,
        cwd: &Path,
        target: WorktreeTarget<'_>,
        label: &str,
    ) -> Result<PreparedWorktree, HerdrControlError> {
        let cwd_str = cwd.to_string_lossy();
        let (flag, owned_path);
        let value = match target {
            WorktreeTarget::Branch(branch) => {
                flag = "--branch";
                branch
            }
            WorktreeTarget::Path(path) => {
                flag = "--path";
                owned_path = path.to_string_lossy();
                &owned_path
            }
        };
        let opened = self.run_herdr(&[
            "worktree",
            "open",
            "--cwd",
            &cwd_str,
            flag,
            value,
            "--label",
            label,
            "--no-focus",
        ])?;
        parse_prepared_worktree(&opened, false)
    }

    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), HerdrControlError> {
        let response =
            self.run_herdr(&["worktree", "remove", "--workspace", workspace.as_str()])?;
        if response.pointer("/result/type").and_then(Value::as_str) != Some("worktree_removed")
            || response
                .pointer("/result/workspace_id")
                .and_then(Value::as_str)
                != Some(workspace.as_str())
        {
            return Err(HerdrControlError::UnconfirmedOperation {
                operation: "worktree removal",
            });
        }
        Ok(())
    }

    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), HerdrControlError> {
        let response = self.run_herdr(&["workspace", "close", workspace.as_str()])?;
        if response.get("result").is_none_or(Value::is_null) {
            return Err(HerdrControlError::UnconfirmedOperation {
                operation: "workspace close",
            });
        }
        Ok(())
    }

    fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError> {
        let settings_owned = request.settings.map(|path| path.to_string_lossy());
        let prompt_file_owned = request
            .append_system_prompt_file
            .map(|path| path.to_string_lossy());
        let mut args = vec![
            "agent",
            "start",
            request.name,
            "--kind",
            request.kind,
            "--pane",
            request.pane_id,
            "--timeout",
            "10000",
        ];
        if request.model.is_some()
            || settings_owned.is_some()
            || request.session_id.is_some()
            || prompt_file_owned.is_some()
        {
            args.push("--");
            if let Some(model) = request.model {
                args.extend(["--model", model]);
            }
            if let Some(settings) = settings_owned.as_deref() {
                args.extend(["--settings", settings]);
            }
            if let Some(session_id) = request.session_id {
                args.extend(["--session-id", session_id]);
            }
            if let Some(prompt_file) = prompt_file_owned.as_deref() {
                args.extend(["--append-system-prompt-file", prompt_file]);
            }
        }
        self.run_herdr(&args)?;
        Ok(())
    }

    fn prompt_agent(&self, pane_id: &str, prompt: &str) -> Result<(), HerdrControlError> {
        self.run_herdr(&[
            "agent",
            "prompt",
            pane_id,
            prompt,
            "--wait",
            "--until",
            "working",
            "--until",
            "blocked",
            "--timeout",
            "10000",
        ])?;
        Ok(())
    }

    fn send_keys(&self, pane_id: &str, keys: &[&str]) -> Result<(), HerdrControlError> {
        let mut args = vec!["agent", "send-keys", pane_id];
        args.extend_from_slice(keys);
        self.run_herdr(&args)?;
        Ok(())
    }

    fn focus_pane(&self, pane_id: &str) -> Result<(), HerdrControlError> {
        self.run_herdr(&["agent", "focus", pane_id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
