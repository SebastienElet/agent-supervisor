use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::{HerdrId, HerdrRuntime};
use serde_json::json;

use crate::{
    command::{CommandOutput, execute_command},
    git::sanitized_git_command,
};

use super::{
    super::{
        HerdrWorkspacePort, MAX_SNAPSHOT_BYTES, SystemHerdrWorkspaceAdapter, WorkspaceSummary,
        WorkspaceWorktree,
    },
    model::{AppWorld, index_app_terminals, is_managed_terminal},
    rpc::list_terminals_via_connect,
    snapshot::build_workspace_summaries,
};

#[derive(Debug, Clone)]
pub struct HerdrCoreWorkspaceAdapter {
    pub hc_program: PathBuf,
    pub app_program: PathBuf,
    pub git_program: PathBuf,
    pub timeout: Duration,
}

impl HerdrCoreWorkspaceAdapter {
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            hc_program: PathBuf::from("hc"),
            app_program: PathBuf::from("herdr-app"),
            git_program: PathBuf::from("git"),
            timeout,
        }
    }

    fn execute(&self, command: &mut Command) -> Result<CommandOutput, String> {
        execute_command(command, self.timeout).map_err(|error| error.as_code().to_owned())
    }

    fn inspect_worktree(
        &self,
        checkout_path: &Path,
        fallback_repo_root: Option<&Path>,
    ) -> Option<WorkspaceWorktree> {
        if !checkout_path.is_absolute() {
            return None;
        }
        let resolved_checkout = self
            .resolve_toplevel(checkout_path)
            .unwrap_or_else(|| checkout_path.to_path_buf());
        let dot_git = resolved_checkout.join(".git");
        match fs::symlink_metadata(&dot_git) {
            Ok(meta) if meta.is_file() => {
                let repo_root = self
                    .resolve_repo_root(&resolved_checkout)
                    .or_else(|| fallback_repo_root.map(Path::to_path_buf));
                Some(WorkspaceWorktree {
                    checkout_path: resolved_checkout,
                    repo_root,
                    is_linked_worktree: true,
                })
            }
            Ok(meta) if meta.is_dir() => Some(WorkspaceWorktree {
                checkout_path: resolved_checkout.clone(),
                repo_root: Some(resolved_checkout),
                is_linked_worktree: false,
            }),
            _ => fallback_repo_root.map(|root| WorkspaceWorktree {
                checkout_path: resolved_checkout,
                repo_root: Some(root.to_path_buf()),
                is_linked_worktree: true,
            }),
        }
    }

    fn resolve_toplevel(&self, checkout_path: &Path) -> Option<PathBuf> {
        let mut command = sanitized_git_command(&self.git_program);
        command
            .arg("-C")
            .arg(checkout_path)
            .args(["rev-parse", "--show-toplevel"]);
        let output =
            execute_command(&mut command, self.timeout.min(Duration::from_secs(2))).ok()?;
        if output.exit_code != Some(0) {
            return None;
        }
        let top = PathBuf::from(output.stdout.trim());
        top.is_absolute().then_some(top)
    }

    fn resolve_repo_root(&self, checkout_path: &Path) -> Option<PathBuf> {
        let mut command = sanitized_git_command(&self.git_program);
        command.arg("-C").arg(checkout_path).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]);
        let output =
            execute_command(&mut command, self.timeout.min(Duration::from_secs(2))).ok()?;
        if output.exit_code != Some(0) {
            return None;
        }
        let common = PathBuf::from(output.stdout.trim());
        common
            .parent()
            .filter(|parent| parent.is_absolute())
            .map(Path::to_path_buf)
    }

    fn read_app_world_best_effort(&self) -> Option<AppWorld> {
        let output = self
            .execute(Command::new(&self.app_program).arg("ls"))
            .ok()?;
        if output.exit_code != Some(0) {
            return None;
        }
        serde_json::from_str::<AppWorld>(&output.stdout).ok()
    }
}

impl HerdrWorkspacePort for HerdrCoreWorkspaceAdapter {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        let list = list_terminals_via_connect(&self.hc_program, self.timeout, MAX_SNAPSHOT_BYTES)
            .map_err(|_| "workspace_snapshot_failed".to_owned())?;
        let world = self.read_app_world_best_effort();
        Ok(build_workspace_summaries(
            &list,
            world.as_ref(),
            |checkout, fallback_root| self.inspect_worktree(checkout, fallback_root),
        ))
    }

    fn close_workspace(&self, workspace_id: &HerdrId) -> Result<(), String> {
        let list = list_terminals_via_connect(&self.hc_program, self.timeout, MAX_SNAPSHOT_BYTES)
            .map_err(|_| "workspace_snapshot_failed".to_owned())?;
        let world = self.read_app_world_best_effort();
        let app_index = world.as_ref().map(index_app_terminals).unwrap_or_default();
        if let Some(space_id) = workspace_id.core_space_id() {
            let has_unmanaged = list.terminals.iter().any(|terminal| {
                let loc = app_index.get(&terminal.address);
                let in_space = loc.is_some_and(|entry| entry.space_id == space_id)
                    || terminal
                        .labels
                        .get("herdr.space")
                        .is_some_and(|value| value == space_id);
                in_space && !is_managed_terminal(terminal)
            });
            if has_unmanaged {
                return Err("workspace_contains_unmanaged_terminal".to_owned());
            }
            let payload = json!({ "id": space_id, "confirmed": true }).to_string();
            let output = self.execute(Command::new(&self.app_program).args([
                "do",
                "space.close",
                &payload,
            ]))?;
            if output.exit_code != Some(0) {
                return Err("workspace_close_failed".to_owned());
            }
            return Ok(());
        }
        if let Some(addr) = workspace_id.core_detached_terminal_address() {
            if list
                .terminals
                .iter()
                .find(|terminal| terminal.address == addr)
                .is_some_and(|terminal| !is_managed_terminal(terminal))
            {
                return Err("workspace_contains_unmanaged_terminal".to_owned());
            }
            let kill =
                self.execute(Command::new(&self.hc_program).args(["kill", "--json", addr]))?;
            if kill.exit_code != Some(0) {
                return Err("workspace_close_failed".to_owned());
            }
            let rm = self.execute(Command::new(&self.hc_program).args(["rm", "--json", addr]))?;
            if rm.exit_code != Some(0) {
                return Err("workspace_close_failed".to_owned());
            }
            return Ok(());
        }
        Err("workspace_unknown".to_owned())
    }
}

#[derive(Debug, Clone)]
pub struct MultiRuntimeHerdrWorkspaceAdapter {
    tui: Option<SystemHerdrWorkspaceAdapter>,
    core: Option<HerdrCoreWorkspaceAdapter>,
}

impl MultiRuntimeHerdrWorkspaceAdapter {
    #[must_use]
    pub fn for_runtimes(timeout: Duration, use_tui: bool, use_core: bool) -> Self {
        Self {
            tui: use_tui.then_some(SystemHerdrWorkspaceAdapter { timeout }),
            core: use_core.then(|| HerdrCoreWorkspaceAdapter::new(timeout)),
        }
    }
}

impl HerdrWorkspacePort for MultiRuntimeHerdrWorkspaceAdapter {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        match (&self.tui, &self.core) {
            (Some(tui), None) => tui.list_workspaces(),
            (None, Some(core)) => core.list_workspaces(),
            (Some(tui), Some(core)) => match (tui.list_workspaces(), core.list_workspaces()) {
                (Ok(mut tui_ws), Ok(core_ws)) => {
                    tui_ws.extend(core_ws);
                    Ok(tui_ws)
                }
                (Err(_), Ok(core_ws)) => Ok(core_ws),
                (Ok(tui_ws), Err(_)) => Ok(tui_ws),
                (Err(_), Err(core_err)) => Err(core_err),
            },
            (None, None) => Ok(Vec::new()),
        }
    }

    fn close_workspace(&self, workspace_id: &HerdrId) -> Result<(), String> {
        match workspace_id.runtime() {
            HerdrRuntime::Tui => self
                .tui
                .as_ref()
                .ok_or_else(|| "workspace_runtime_unavailable".to_owned())?
                .close_workspace(workspace_id),
            HerdrRuntime::Core => self
                .core
                .as_ref()
                .ok_or_else(|| "workspace_runtime_unavailable".to_owned())?
                .close_workspace(workspace_id),
        }
    }
}
