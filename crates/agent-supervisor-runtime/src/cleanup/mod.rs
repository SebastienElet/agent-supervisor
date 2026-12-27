mod discover;
pub mod tab_close;

use std::{collections::BTreeMap, ops::Range, time::Duration};

use agent_supervisor_domain::{
    AdapterId, Forge, HerdrId, PullRequestState, RepositoryId, Timestamp,
};
use agent_supervisor_forge::cleanup::{CleanupForgePort, GithubCleanupAdapter};
use agent_supervisor_process::{
    git::{GitRepositoryPort, SystemGitAdapter, github_repository},
    herdr::{AgentStatus, HerdrWorkspacePort, SystemHerdrWorkspaceAdapter, WorkspaceSummary},
};
use agent_supervisor_store::{
    cleanup::{CleanupRecord, Target},
    store::{AdapterMemory, MachineState, RunLock, RunMode},
};

#[derive(Debug, Clone)]
pub struct CleanupConfig {
    pub repositories: Vec<String>,
    pub timeout: Duration,
    pub bkt_context: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
    pub repo_owners: BTreeMap<RepositoryId, Vec<String>>,
    pub exclude_tickets: Vec<String>,
    pub exclude_labels: Vec<String>,
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            repositories: Vec::new(),
            timeout: Duration::from_secs(20),
            bkt_context: None,
            linear_workspace: None,
            linear_assignee_id: None,
            repo_owners: BTreeMap::new(),
            exclude_tickets: Vec::new(),
            exclude_labels: Vec::new(),
        }
    }
}

pub fn track(state: &mut MachineState, config: &CleanupConfig) {
    let keys: Vec<_> = state
        .adapter_memory(AdapterId::Github)
        .into_iter()
        .flat_map(AdapterMemory::pull_requests)
        .filter(|pr| {
            pr.forge() == Forge::Github
                && config
                    .repositories
                    .iter()
                    .any(|repo| repo.eq_ignore_ascii_case(pr.repository().as_str()))
        })
        .map(|pr| (pr.repository().clone(), pr.number()))
        .collect();
    for (repository, number) in keys {
        if !state
            .cleanups()
            .iter()
            .any(|record| record.repository == repository && record.number == number)
        {
            state.cleanups_mut().push(CleanupRecord {
                repository,
                number,
                target: None,
                complete: false,
                events: Vec::new(),
            });
        }
    }
}

/// Executes finished-tab closure for supervisor-launched sessions followed by merged GitHub PR
/// worktree cleanup.
///
/// # Errors
/// Returns [`crate::run::RunError`] if reading markers or persisting updated state fails.
pub fn run_pass_cleanup(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    herdr_snapshot: &agent_supervisor_process::herdr::HerdrSnapshot,
    policy: &crate::plan::PlanPolicy,
    obsoleted_pr_executions: &[(String, agent_supervisor_store::planning::Execution)],
) -> Result<(), crate::run::RunError> {
    tab_close::close_finished_tabs(
        lock,
        state,
        herdr_snapshot,
        policy,
        config,
        obsoleted_pr_executions,
    )?;
    run_with_unresolved(lock, state, config, herdr_snapshot.unresolved_workspaces())
}

/// Executes safe worktree and branch cleanup for tracked merged pull requests.
///
/// # Errors
/// Returns [`crate::run::RunError`] if persisting updated cleanup records fails.
pub fn run(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
) -> Result<(), crate::run::RunError> {
    run_with_unresolved(lock, state, config, &[])
}

/// Executes safe worktree and branch cleanup while skipping workspaces with unresolved metadata.
///
/// # Errors
/// Returns [`crate::run::RunError`] if persisting updated cleanup records fails.
pub fn run_with_unresolved(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    unresolved_workspaces: &[HerdrId],
) -> Result<(), crate::run::RunError> {
    let forge = GithubCleanupAdapter {
        timeout: config.timeout,
    };
    let herdr = SystemHerdrWorkspaceAdapter {
        timeout: config.timeout,
    };
    let git = SystemGitAdapter {
        timeout: config.timeout,
    };
    run_with_ports_and_unresolved(
        lock,
        state,
        config,
        &forge,
        &herdr,
        &git,
        unresolved_workspaces,
    )
}

/// Executes safe worktree and branch cleanup using explicit forge, Herdr, and Git adapters.
///
/// # Errors
/// Returns [`crate::run::RunError`] if persisting updated cleanup records fails.
pub fn run_with_ports(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    forge: &dyn CleanupForgePort,
    herdr: &dyn HerdrWorkspacePort,
    git: &dyn GitRepositoryPort,
) -> Result<(), crate::run::RunError> {
    run_with_ports_and_unresolved(lock, state, config, forge, herdr, git, &[])
}

/// Executes safe worktree and branch cleanup using explicit adapters while skipping unresolved
/// workspaces.
///
/// # Errors
/// Returns [`crate::run::RunError`] if persisting updated cleanup records fails.
pub fn run_with_ports_and_unresolved(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    forge: &dyn CleanupForgePort,
    herdr: &dyn HerdrWorkspacePort,
    git: &dyn GitRepositoryPort,
    unresolved_workspaces: &[HerdrId],
) -> Result<(), crate::run::RunError> {
    if state.mode() == RunMode::DryRun || config.repositories.is_empty() {
        return Ok(());
    }
    let ports = CleanupPorts {
        forge,
        herdr,
        git,
        unresolved_workspaces,
    };
    let initial_len = state.cleanups().len();
    process_records(lock, state, config, &ports, 0..initial_len)?;
    discover::discover_untracked_worktrees(state, config, &ports);
    let total_len = state.cleanups().len();
    if total_len > initial_len {
        process_records(lock, state, config, &ports, initial_len..total_len)?;
    }
    Ok(())
}

fn process_records(
    lock: &RunLock,
    state: &mut MachineState,
    config: &CleanupConfig,
    ports: &CleanupPorts<'_>,
    indices: Range<usize>,
) -> Result<(), crate::run::RunError> {
    for index in indices {
        let Some(mut record) = state.cleanups().get(index).cloned() else {
            continue;
        };
        if record.complete
            || !config
                .repositories
                .iter()
                .any(|repo| repo.eq_ignore_ascii_case(record.repository.as_str()))
        {
            continue;
        }
        if state.adapter(AdapterId::Github).is_some_and(|adapter| {
            adapter.pull_requests().iter().any(|pr| {
                pr.repository() == &record.repository
                    && pr.number() == record.number
                    && pr.state() == PullRequestState::Open
            })
        }) {
            continue;
        }
        let now = state.updated_at().clone();
        let mut persist =
            |record: &CleanupRecord| {
                let slot = state.cleanups_mut().get_mut(index).ok_or(
                    crate::run::RunError::InvalidConfig {
                        reason: "cleanup record disappeared",
                    },
                )?;
                slot.clone_from(record);
                lock.save_state(state).map_err(crate::run::RunError::Store)
            };
        if let Err(reason) = attempt(ports, &mut record, &now, &mut persist)? {
            record.event(&now, &format!("skipped:{reason}"));
        }
        persist(&record)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct CleanupPorts<'a> {
    pub(super) forge: &'a dyn CleanupForgePort,
    pub(super) herdr: &'a dyn HerdrWorkspacePort,
    pub(super) git: &'a dyn GitRepositoryPort,
    pub(super) unresolved_workspaces: &'a [HerdrId],
}

pub(super) fn is_workspace_unknown(ports: &CleanupPorts<'_>, workspace: &WorkspaceSummary) -> bool {
    workspace.agent_status == AgentStatus::Unknown
        || ports
            .unresolved_workspaces
            .iter()
            .any(|id| id == &workspace.id)
}

fn discover(ports: &CleanupPorts<'_>, record: &CleanupRecord) -> Result<Option<Target>, String> {
    let pr = ports
        .forge
        .view_pull_request(&record.repository, record.number.get())?;
    match pr.state.as_str() {
        "MERGED" => {}
        "OPEN" | "CLOSED" => return Ok(None),
        _ => return Err("invalid_pull_request".to_owned()),
    }
    if pr.base_ref_name != "main" || pr.is_cross_repository || pr.head_ref_name == "main" {
        return Err("unsupported_pull_request".to_owned());
    }
    let merge = pr.merge_commit.ok_or("missing_merge_commit")?.oid;
    let mut matches = Vec::new();
    for workspace in ports.herdr.list_workspaces()? {
        if is_workspace_unknown(ports, &workspace) {
            continue;
        }
        let Some(worktree) = workspace.worktree else {
            continue;
        };
        if !worktree.is_linked_worktree || !worktree.checkout_path.is_absolute() {
            continue;
        }
        let path = worktree
            .checkout_path
            .canonicalize()
            .map_err(|_| "checkout_unavailable")?;
        let remote = ports.git.origin_url(&path)?;
        if !github_repository(&remote)
            .is_some_and(|repo| repo.eq_ignore_ascii_case(record.repository.as_str()))
        {
            continue;
        }
        let trees = ports.git.worktrees(&path)?;
        let Some(tree) = trees.iter().find(|tree| {
            tree.path.canonicalize().ok().as_ref() == Some(&path)
                && tree.branch.as_deref() == Some(&pr.head_ref_name)
        }) else {
            continue;
        };
        let root = trees
            .first()
            .ok_or("missing_primary_checkout")?
            .path
            .canonicalize()
            .map_err(|_| "primary_checkout_unavailable")?;
        if root == path {
            return Err("primary_checkout".to_owned());
        }
        matches.push(Target {
            root,
            remote: remote.trim().to_owned(),
            checkout: tree.path.clone(),
            workspace: workspace.id.to_string(),
            branch: pr.head_ref_name.clone(),
            head: pr.head_ref_oid.clone(),
            merge: merge.clone(),
        });
    }
    match matches.len() {
        1 => Ok(matches.pop()),
        0 => Err("workspace_not_found".to_owned()),
        _ => Err("ambiguous_workspace".to_owned()),
    }
}

fn attempt(
    ports: &CleanupPorts<'_>,
    record: &mut CleanupRecord,
    now: &Timestamp,
    persist: &mut impl FnMut(&CleanupRecord) -> Result<(), crate::run::RunError>,
) -> Result<Result<(), String>, crate::run::RunError> {
    if record.target.is_none() {
        match discover(ports, record) {
            Ok(Some(target)) => {
                record.target = Some(target);
                persist(record)?;
            }
            Ok(None) => return Ok(Ok(())),
            Err(reason) => return Ok(Err(reason)),
        }
    }
    let Some(target) = record.target.clone() else {
        return Ok(Err("missing_target".to_owned()));
    };
    if let Err(reason) = prepare(ports, record, &target) {
        return Ok(Err(reason));
    }
    if target.checkout.exists()
        && let Err(reason) = ports.herdr.remove_worktree(&target.workspace)
    {
        return Ok(Err(reason));
    }
    match ports.git.worktrees(&target.root) {
        Ok(trees)
            if !target.checkout.exists()
                && !trees.iter().any(|tree| tree.path == target.checkout) => {}
        _ => return Ok(Err("worktree_removal_unconfirmed".to_owned())),
    }
    record.event(now, "workspace_worktree_removed");
    persist(record)?;
    match ports.git.branch_tip(&target.root, &target.branch) {
        Ok(Some(tip)) => {
            if tip != target.head.as_str() {
                return Ok(Err("branch_changed".to_owned()));
            }
            if let Err(reason) = ports.git.delete_local_branch(&target.root, &target.branch) {
                return Ok(Err(reason));
            }
        }
        Ok(None) => {}
        Err(reason) => return Ok(Err(reason)),
    }
    record.event(now, "local_branch_deleted");
    persist(record)?;
    if let Err(reason) = delete_remote(ports.git, &target) {
        return Ok(Err(reason));
    }
    record.event(now, "remote_branch_deleted");
    record.complete = true;
    Ok(Ok(()))
}

fn prepare(
    ports: &CleanupPorts<'_>,
    record: &CleanupRecord,
    target: &Target,
) -> Result<(), String> {
    let remote = ports.git.origin_url(&target.root)?;
    if remote.trim() != target.remote
        || !github_repository(&remote)
            .is_some_and(|repo| repo.eq_ignore_ascii_case(record.repository.as_str()))
    {
        return Err("repository_changed".to_owned());
    }
    ports.git.fetch_origin_main(&target.root)?;
    let main = ports.git.origin_main_commit(&target.root)?;
    if !ports
        .git
        .is_ancestor(&target.root, target.merge.as_str(), &main)?
    {
        return Err("merge_not_on_main".to_owned());
    }
    if let Some(tip) = ports.git.branch_tip(&target.root, &target.branch)?
        && tip != target.head.as_str()
    {
        return Err("branch_changed".to_owned());
    }
    let trees = ports.git.worktrees(&target.root)?;
    if let Some(tree) = trees.iter().find(|tree| tree.path == target.checkout) {
        if tree.locked {
            return Err("worktree_locked".to_owned());
        }
        if tree.branch.as_deref() != Some(&target.branch) {
            return Err("checkout_branch_changed".to_owned());
        }
        let checkout = target
            .checkout
            .canonicalize()
            .map_err(|_| "checkout_unavailable")?;
        if ports.git.git_common_dir(&target.checkout)? != ports.git.git_common_dir(&target.root)? {
            return Err("foreign_checkout".to_owned());
        }
        if !ports.git.is_worktree_clean(&target.checkout)? {
            return Err("dirty_worktree".to_owned());
        }
        let matches: Vec<_> = ports
            .herdr
            .list_workspaces()?
            .into_iter()
            .filter(|workspace| {
                workspace.worktree.as_ref().is_some_and(|tree| {
                    tree.checkout_path.canonicalize().ok().as_ref() == Some(&checkout)
                })
            })
            .collect();
        let workspace = match matches.as_slice() {
            [workspace] if workspace.id.as_str() == target.workspace => workspace,
            _ => return Err("workspace_changed".to_owned()),
        };
        if is_workspace_unknown(ports, workspace) {
            return Err("workspace_unknown".to_owned());
        }
        if workspace.agent_status == AgentStatus::Working {
            return Err("agent_working".to_owned());
        }
    } else if target.checkout.exists() {
        return Err("foreign_checkout".to_owned());
    }
    Ok(())
}

fn delete_remote(git: &dyn GitRepositoryPort, target: &Target) -> Result<(), String> {
    let reference = format!("refs/heads/{}", target.branch);
    let raw = git.remote_branch_ls(&target.root, &target.branch)?;
    if raw.is_empty() {
        return Ok(());
    }
    if raw.trim() != format!("{}\t{reference}", target.head) {
        return Err("remote_branch_changed".to_owned());
    }
    git.delete_remote_branch(
        &target.root,
        &target.remote,
        &target.branch,
        target.head.as_str(),
    )
}
