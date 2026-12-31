use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{HerdrId, HerdrRuntime};
use serde_json::{Value, json};

use crate::{
    command::CommandRunner,
    git::{GitDispatchPort, JsonGitAdapter},
};

use super::{
    super::{
        AgentStartRequest, AgentStartResult, DispatchPane, DispatchSnapshot, DispatchWorkspace,
        HerdrControlError, HerdrControlPort, PreparedWorktree, WorktreeCreateOutcome,
        WorktreeTarget,
        control::parse::{collision_checkout_path, is_worktree_collision},
    },
    argv::{build_core_agent_argv, resolve_worktree_checkout_path},
    model::{
        AppWorld, CoreListResult, CoreLsSummaryList, CoreTerminal, LABEL_REPO_ROOT,
        index_app_terminals, is_local_live_terminal, is_managed_terminal, terminal_checkout_path,
        terminal_topology_ids,
    },
    snapshot::build_dispatch_snapshot,
    spawn::{extract_terminal_addr, invalid_response, map_core_cli_error, paths_match},
};

#[derive(Debug, Clone)]
pub(super) struct PendingCoreWorkspace {
    pub workspace_id: HerdrId,
    pub pane_id: HerdrId,
    pub terminal_id: HerdrId,
    pub checkout_path: PathBuf,
    pub repo_root: PathBuf,
    pub label: String,
    pub created_checkout: bool,
}

pub struct HerdrCoreControlAdapter<'a> {
    pub commands: &'a dyn CommandRunner,
    pub worktrees_root: Option<PathBuf>,
    pending: RefCell<BTreeMap<HerdrId, PendingCoreWorkspace>>,
    next_seq: RefCell<u64>,
}

impl<'a> HerdrCoreControlAdapter<'a> {
    #[must_use]
    pub const fn new(commands: &'a dyn CommandRunner) -> Self {
        Self {
            commands,
            worktrees_root: None,
            pending: RefCell::new(BTreeMap::new()),
            next_seq: RefCell::new(1),
        }
    }

    #[must_use]
    pub fn with_worktrees_root(mut self, root: PathBuf) -> Self {
        self.worktrees_root = Some(root);
        self
    }

    pub(super) fn run_hc_json(&self, args: &[&str]) -> Result<Value, HerdrControlError> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        self.commands.run("hc", &owned).map_err(map_core_cli_error)
    }

    pub(super) fn run_app_json(&self, args: &[&str]) -> Result<Value, HerdrControlError> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        self.commands
            .run("herdr-app", &owned)
            .map_err(map_core_cli_error)
    }

    fn run_git_text(&self, cwd: &Path, args: &[&str]) -> Result<String, String> {
        let mut full = Vec::with_capacity(args.len() + 2);
        full.push("-C".to_owned());
        full.push(cwd.to_string_lossy().into_owned());
        full.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.commands.run_text("git", &full)
    }

    fn preflight_core_and_app(&self) -> Result<(), HerdrControlError> {
        let _ = self.run_hc_json(&["server", "status", "--json"])?;
        let _ = self.run_app_json(&["status"])?;
        Ok(())
    }

    pub(super) fn list_core_terminals(&self) -> Result<CoreListResult, HerdrControlError> {
        let raw = self.run_hc_json(&["ls", "--json"])?;
        let summary: CoreLsSummaryList =
            serde_json::from_value(raw).map_err(|err| HerdrControlError::InvalidResponse {
                detail: format!("invalid hc ls response: {err}"),
            })?;
        let mut terminals = Vec::new();
        for entry in summary.terminals {
            if entry.state != "live" || entry.address.is_empty() || entry.address.contains('/') {
                continue;
            }
            match self.get_local_terminal(&entry.address) {
                Ok(Some(terminal)) if is_local_live_terminal(&terminal) => terminals.push(terminal),
                Ok(_) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(CoreListResult { terminals })
    }

    pub(super) fn get_local_terminal(
        &self,
        address: &str,
    ) -> Result<Option<CoreTerminal>, HerdrControlError> {
        if address.is_empty() || address.contains('/') {
            return Err(HerdrControlError::InvalidResponse {
                detail: format!("refusing non-local Herdr Core terminal '{address}'"),
            });
        }
        match self.run_hc_json(&["get", "--json", address]) {
            Ok(raw) => serde_json::from_value::<CoreTerminal>(raw)
                .map(Some)
                .map_err(|err| HerdrControlError::InvalidResponse {
                    detail: format!("invalid hc get response for '{address}': {err}"),
                }),
            Err(HerdrControlError::Api { ref code, .. }) if code == "not_found" => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(super) fn require_managed_terminal(&self, address: &str) -> Result<(), HerdrControlError> {
        let Some(terminal) = self.get_local_terminal(address)? else {
            return Err(HerdrControlError::CommandFailed {
                detail: format!("Herdr Core terminal '{address}' not found"),
            });
        };
        if !is_managed_terminal(&terminal) {
            return Err(HerdrControlError::CommandFailed {
                detail: format!("refusing to control unmanaged Herdr Core terminal '{address}'"),
            });
        }
        Ok(())
    }

    pub(super) fn read_app_world_best_effort(&self) -> Option<AppWorld> {
        let raw = self.run_app_json(&["ls"]).ok()?;
        serde_json::from_value(raw).ok()
    }

    pub(super) fn restore_pending(&self, entry: PendingCoreWorkspace) {
        self.pending
            .borrow_mut()
            .insert(entry.workspace_id.clone(), entry);
    }

    fn register_pending(
        &self,
        repo_root: &Path,
        checkout_path: PathBuf,
        label: &str,
        created_checkout: bool,
    ) -> Result<PreparedWorktree, HerdrControlError> {
        let seq = {
            let mut counter = self.next_seq.borrow_mut();
            let current = *counter;
            *counter = current.saturating_add(1);
            current
        };
        let workspace_id = HerdrId::core_pending_workspace(seq).map_err(invalid_response)?;
        let pane_id = HerdrId::core_pending_pane(seq).map_err(invalid_response)?;
        let terminal_id = HerdrId::core_pending_terminal(seq).map_err(invalid_response)?;
        self.pending.borrow_mut().insert(
            workspace_id.clone(),
            PendingCoreWorkspace {
                workspace_id: workspace_id.clone(),
                pane_id: pane_id.clone(),
                terminal_id,
                checkout_path,
                repo_root: repo_root.to_path_buf(),
                label: label.to_owned(),
                created_checkout,
            },
        );
        Ok(PreparedWorktree {
            workspace_id,
            root_pane_id: Some(pane_id.as_str().to_owned()),
            created_checkout,
            already_open: false,
        })
    }

    fn take_pending_by_pane(&self, pane_id: &str) -> Option<PendingCoreWorkspace> {
        let mut pending = self.pending.borrow_mut();
        let key = pending
            .values()
            .find(|entry| entry.pane_id.as_str() == pane_id)
            .map(|entry| entry.workspace_id.clone())?;
        pending.remove(&key)
    }

    fn find_existing_space_for_path(
        &self,
        checkout_path: &Path,
    ) -> Result<Option<PreparedWorktree>, HerdrControlError> {
        let list = self.list_core_terminals()?;
        let world = self.read_app_world_best_effort();
        let app_index = world.as_ref().map(index_app_terminals).unwrap_or_default();
        for terminal in &list.terminals {
            if terminal.state != "live" || terminal.address.contains('/') {
                continue;
            }
            let location = app_index.get(&terminal.address);
            let Some(found_path) = terminal_checkout_path(terminal, location) else {
                continue;
            };
            if paths_match(&found_path, checkout_path)
                && let Ok((workspace_id, _, pane_id, _)) = terminal_topology_ids(terminal, location)
            {
                return Ok(Some(PreparedWorktree {
                    workspace_id,
                    root_pane_id: Some(pane_id.as_str().to_owned()),
                    created_checkout: false,
                    already_open: true,
                }));
            }
        }
        Ok(None)
    }
}

impl HerdrControlPort for HerdrCoreControlAdapter<'_> {
    fn runtime(&self) -> HerdrRuntime {
        HerdrRuntime::Core
    }

    fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError> {
        let list = self.list_core_terminals()?;
        let world = self.read_app_world_best_effort();
        let mut snapshot = build_dispatch_snapshot(&list, world.as_ref());
        for pending in self.pending.borrow().values() {
            snapshot.workspaces.push(DispatchWorkspace {
                workspace_id: Some(pending.workspace_id.as_str().to_owned()),
                checkout_path: Some(pending.checkout_path.to_string_lossy().into_owned()),
            });
            snapshot.panes.push(DispatchPane {
                workspace_id: Some(pending.workspace_id.as_str().to_owned()),
                terminal_id: Some(pending.terminal_id.as_str().to_owned()),
                pane_id: Some(pending.pane_id.as_str().to_owned()),
            });
        }
        Ok(snapshot)
    }

    fn create_worktree(
        &self,
        cwd: &Path,
        branch: &str,
        label: &str,
        base: Option<&str>,
    ) -> Result<WorktreeCreateOutcome, HerdrControlError> {
        self.preflight_core_and_app()?;
        let checkout_path =
            resolve_worktree_checkout_path(self.worktrees_root.as_deref(), cwd, branch)
                .map_err(|detail| HerdrControlError::CommandFailed { detail })?;
        let checkout_str = checkout_path.to_string_lossy();
        let mut args = vec!["worktree", "add", "-b", branch, &checkout_str];
        if let Some(base) = base {
            args.push(base);
        }
        match self.run_git_text(cwd, &args) {
            Ok(_) => Ok(WorktreeCreateOutcome::Created(self.register_pending(
                cwd,
                checkout_path,
                label,
                true,
            )?)),
            Err(failure) if is_worktree_collision(&failure) => {
                let colliding_path = collision_checkout_path(&failure)
                    .or_else(|| checkout_path.exists().then_some(checkout_path.clone()));
                Ok(WorktreeCreateOutcome::AlreadyExists {
                    checkout_path: colliding_path,
                    failure,
                })
            }
            Err(failure) => Err(HerdrControlError::CommandFailed { detail: failure }),
        }
    }

    fn open_worktree(
        &self,
        cwd: &Path,
        target: WorktreeTarget<'_>,
        label: &str,
    ) -> Result<PreparedWorktree, HerdrControlError> {
        self.preflight_core_and_app()?;
        let checkout_path = match target {
            WorktreeTarget::Path(path) => path.to_path_buf(),
            WorktreeTarget::Branch(branch) => {
                let git = JsonGitAdapter {
                    commands: self.commands,
                };
                git.worktree_path(cwd, branch)
                    .map_err(|detail| HerdrControlError::CommandFailed { detail })?
                    .ok_or_else(|| HerdrControlError::CommandFailed {
                        detail: format!("no existing Git worktree for branch '{branch}'"),
                    })?
            }
        };
        if let Some(existing) = self.find_existing_space_for_path(&checkout_path)? {
            return Ok(existing);
        }
        self.register_pending(cwd, checkout_path, label, false)
    }

    fn remove_worktree(&self, workspace: &HerdrId) -> Result<(), HerdrControlError> {
        if let Some(pending) = self.pending.borrow_mut().remove(workspace) {
            let git = JsonGitAdapter {
                commands: self.commands,
            };
            return git
                .remove_worktree(&pending.repo_root, &pending.checkout_path)
                .map_err(|detail| HerdrControlError::CommandFailed { detail });
        }
        let list = self.list_core_terminals()?;
        let world = self.read_app_world_best_effort();
        let app_index = world.as_ref().map(index_app_terminals).unwrap_or_default();
        let target = list.terminals.iter().find(|terminal| {
            let location = app_index.get(&terminal.address);
            terminal_topology_ids(terminal, location).is_ok_and(|(ws, _, _, _)| ws == *workspace)
        });
        let checkout = target.and_then(|terminal| {
            terminal_checkout_path(terminal, app_index.get(&terminal.address))
        });
        let repo_root = target.and_then(|terminal| {
            terminal
                .labels
                .get(LABEL_REPO_ROOT)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        });
        self.close_workspace(workspace)?;
        if let (Some(root), Some(checkout_path)) = (repo_root, checkout) {
            let git = JsonGitAdapter {
                commands: self.commands,
            };
            git.remove_worktree(&root, &checkout_path)
                .map_err(|detail| HerdrControlError::CommandFailed { detail })?;
        }
        Ok(())
    }

    fn close_workspace(&self, workspace: &HerdrId) -> Result<(), HerdrControlError> {
        if self.pending.borrow_mut().remove(workspace).is_some() {
            return Ok(());
        }
        if let Some(space_id) = workspace.core_space_id() {
            let list = self.list_core_terminals()?;
            let world = self.read_app_world_best_effort();
            let app_index = world.as_ref().map(index_app_terminals).unwrap_or_default();
            let has_unmanaged_in_space = list.terminals.iter().any(|terminal| {
                let loc = app_index.get(&terminal.address);
                let in_space = loc.is_some_and(|entry| entry.space_id == space_id)
                    || terminal
                        .labels
                        .get("herdr.space")
                        .is_some_and(|value| value == space_id);
                in_space && !is_managed_terminal(terminal)
            });
            if has_unmanaged_in_space {
                return Err(HerdrControlError::CommandFailed {
                    detail: format!(
                        "refusing to close Herdr Core space '{space_id}' containing an unmanaged terminal"
                    ),
                });
            }
            let payload = json!({ "id": space_id, "confirmed": true }).to_string();
            let _ = self.run_app_json(&["do", "space.close", &payload])?;
            return Ok(());
        }
        if let Some(addr) = workspace.core_detached_terminal_address() {
            if let Some(terminal) = self.get_local_terminal(addr)?
                && !is_managed_terminal(&terminal)
            {
                return Err(HerdrControlError::CommandFailed {
                    detail: format!("refusing to close unmanaged Herdr Core terminal '{addr}'"),
                });
            }
            let _ = self.run_hc_json(&["kill", "--json", addr])?;
            let _ = self.run_hc_json(&["rm", "--json", addr])?;
            return Ok(());
        }
        Err(HerdrControlError::InvalidResponse {
            detail: format!("invalid Herdr Core workspace identifier '{workspace}'"),
        })
    }

    fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError> {
        self.start_agent_session(request).map(|_| ())
    }

    fn start_agent_session(
        &self,
        request: &AgentStartRequest<'_>,
    ) -> Result<AgentStartResult, HerdrControlError> {
        let argv = build_core_agent_argv(request)
            .map_err(|detail| HerdrControlError::CommandFailed { detail })?;
        self.take_pending_by_pane(request.pane_id).map_or_else(
            || self.spawn_in_existing_space(request, &argv),
            |pending| self.spawn_in_new_space(pending, request, &argv),
        )
    }

    fn prompt_agent(&self, pane_id: &str, prompt: &str) -> Result<(), HerdrControlError> {
        let addr = extract_terminal_addr(pane_id)?;
        self.require_managed_terminal(addr)?;
        let _ = self.run_hc_json(&["send", "--json", addr, prompt])?;
        Ok(())
    }

    fn send_keys(&self, pane_id: &str, keys: &[&str]) -> Result<(), HerdrControlError> {
        let addr = extract_terminal_addr(pane_id)?;
        self.require_managed_terminal(addr)?;
        let mut args = vec!["keys", "--json", addr];
        args.extend_from_slice(keys);
        let _ = self.run_hc_json(&args)?;
        Ok(())
    }

    fn focus_pane(&self, pane_id: &str) -> Result<(), HerdrControlError> {
        let addr = extract_terminal_addr(pane_id)?;
        let payload = json!({ "terminal": addr }).to_string();
        let _ = self.run_app_json(&["do", "agent.focus", &payload])?;
        Ok(())
    }
}
