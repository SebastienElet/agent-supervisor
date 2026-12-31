use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{AgentStatus, HerdrId, NonEmptyText, SCHEMA_VERSION};

use super::{
    super::{
        ActiveWorktree, AgentSnapshot, AgentSnapshotInput, DispatchPane, DispatchSession,
        DispatchSnapshot, DispatchWorkspace, HerdrError, HerdrSnapshot, HerdrSnapshotInput,
        SnapshotCounters, WorkspaceSummary, WorkspaceWorktree,
        sessions::{GitReadOptions, WorkspaceTask, resolve_workspace_tasks},
    },
    model::{
        AppTerminalLocation, AppWorld, CoreListResult, CoreTerminal, LABEL_NAME, LABEL_REPO_ROOT,
        index_app_terminals, infer_harness, is_local_live_terminal, is_local_observable_terminal,
        is_managed_terminal, map_completion_seq, map_state_change_seq, map_terminal_status,
        terminal_checkout_path, terminal_topology_ids,
    },
};

pub(super) fn build_dispatch_snapshot(
    list: &CoreListResult,
    world: Option<&AppWorld>,
) -> DispatchSnapshot {
    let app_index = world.map(index_app_terminals).unwrap_or_default();
    let mut workspaces_by_id: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut panes = Vec::new();
    let mut agents = Vec::new();

    for terminal in &list.terminals {
        if !is_local_observable_terminal(terminal, &app_index) {
            continue;
        }
        let location = app_index.get(&terminal.address);
        let Ok((workspace_id, _tab_id, pane_id, terminal_id)) =
            terminal_topology_ids(terminal, location)
        else {
            continue;
        };
        let checkout = dispatch_checkout_path(terminal, location);
        let entry = workspaces_by_id
            .entry(workspace_id.as_str().to_owned())
            .or_insert(None);
        if entry.is_none() {
            *entry = checkout;
        }
        panes.push(DispatchPane {
            workspace_id: Some(workspace_id.as_str().to_owned()),
            terminal_id: Some(terminal_id.as_str().to_owned()),
            pane_id: Some(pane_id.as_str().to_owned()),
        });
        let agent = infer_harness(terminal);
        let status = map_terminal_status(terminal);
        let name = terminal
            .labels
            .get(LABEL_NAME)
            .cloned()
            .or_else(|| terminal.name.clone())
            .filter(|name| !name.is_empty());
        if agent.is_some() || terminal.status.is_some() {
            agents.push(DispatchSession {
                name,
                terminal_id: terminal_id.as_str().to_owned(),
                pane_id: pane_id.as_str().to_owned(),
                agent,
                status: status.as_str().to_owned(),
                state_change_seq: map_state_change_seq(terminal),
                completion_seq: map_completion_seq(terminal),
                managed: is_managed_terminal(terminal),
            });
        }
    }

    let workspaces = workspaces_by_id
        .into_iter()
        .map(|(workspace_id, checkout_path)| DispatchWorkspace {
            workspace_id: Some(workspace_id),
            checkout_path,
        })
        .collect();

    DispatchSnapshot {
        workspaces,
        panes,
        agents,
    }
}

fn dispatch_checkout_path(
    terminal: &CoreTerminal,
    location: Option<&AppTerminalLocation>,
) -> Option<String> {
    let path = terminal_checkout_path(terminal, location)?;
    if !is_managed_terminal(terminal) && path.is_dir() && !has_git_entry_in_ancestors(&path) {
        return None;
    }
    Some(path.to_string_lossy().into_owned())
}

fn has_git_entry_in_ancestors(path: &Path) -> bool {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved
        .ancestors()
        .any(|ancestor| std::fs::symlink_metadata(ancestor.join(".git")).is_ok())
}

pub(super) fn build_herdr_snapshot(
    list: &CoreListResult,
    world: Option<&AppWorld>,
    version: &str,
    git_options: &GitReadOptions<'_>,
) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
    let app_index = world.map(index_app_terminals).unwrap_or_default();
    let mut agents = Vec::new();
    let mut workspace_ids = BTreeSet::new();
    let mut tab_ids = BTreeSet::new();
    let mut pane_ids = BTreeSet::new();
    let mut git_tasks = Vec::new();
    let mut seen_git_workspaces = BTreeSet::new();

    for terminal in &list.terminals {
        if !is_local_observable_terminal(terminal, &app_index) {
            continue;
        }
        let location = app_index.get(&terminal.address);
        let (workspace_id, tab_id, pane_id, terminal_id) =
            terminal_topology_ids(terminal, location)?;
        let status = map_terminal_status(terminal);
        let agent_kind = infer_harness(terminal)
            .map(NonEmptyText::parse)
            .transpose()?;
        workspace_ids.insert(workspace_id.clone());
        tab_ids.insert(tab_id.clone());
        pane_ids.insert(pane_id.clone());

        if let Some(checkout_path) = terminal_checkout_path(terminal, location)
            && seen_git_workspaces.insert(workspace_id.clone())
        {
            let repo_root = terminal
                .labels
                .get(LABEL_REPO_ROOT)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute());
            git_tasks.push(WorkspaceTask {
                workspace_id: Some(workspace_id.clone()),
                checkout_path,
                repo_root,
                raw_status: status,
            });
        }

        agents.push(AgentSnapshot::new(AgentSnapshotInput {
            terminal_id,
            workspace_id,
            tab_id,
            pane_id,
            agent: agent_kind,
            status,
            focused: location.is_some_and(|loc| loc.focused),
            revision: terminal.turn,
            state_change_seq: map_state_change_seq(terminal),
            completion_seq: map_completion_seq(terminal),
            issue_key: None,
            repository: None,
        }));
    }

    agents.sort_by(|a, b| {
        (a.workspace_id(), a.tab_id(), a.pane_id(), a.terminal_id()).cmp(&(
            b.workspace_id(),
            b.tab_id(),
            b.pane_id(),
            b.terminal_id(),
        ))
    });

    let counters = tally_counters(&agents, workspace_ids.len(), tab_ids.len(), pane_ids.len());
    let herdr_version = NonEmptyText::parse(version.trim())
        .unwrap_or_else(|_| NonEmptyText::parse_or_fallback("herdr-core", "herdr-core"));
    let mut snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version,
        protocol: NonZeroU32::MIN,
        counters,
        agents,
        active_issue_sessions: Vec::new(),
    })?;

    let enrichment = resolve_workspace_tasks(&git_tasks, git_options)?;
    snapshot.apply_session_enrichment(
        &enrichment.identities,
        enrichment.unresolved_workspaces,
        enrichment.partial_errors,
    );
    Ok((snapshot, enrichment.active_worktrees))
}

fn tally_counters(
    agents: &[AgentSnapshot],
    workspaces: usize,
    tabs: usize,
    panes: usize,
) -> SnapshotCounters {
    let mut idle = 0u64;
    let mut working = 0u64;
    let mut blocked = 0u64;
    let mut done = 0u64;
    let mut unknown = 0u64;
    for agent in agents {
        match agent.status() {
            AgentStatus::Idle => idle = idle.saturating_add(1),
            AgentStatus::Working => working = working.saturating_add(1),
            AgentStatus::Blocked => blocked = blocked.saturating_add(1),
            AgentStatus::Done => done = done.saturating_add(1),
            AgentStatus::Unknown => unknown = unknown.saturating_add(1),
        }
    }
    SnapshotCounters {
        workspaces: u64::try_from(workspaces).unwrap_or(u64::MAX),
        tabs: u64::try_from(tabs).unwrap_or(u64::MAX),
        panes: u64::try_from(panes).unwrap_or(u64::MAX),
        agents: u64::try_from(agents.len()).unwrap_or(u64::MAX),
        idle,
        working,
        blocked,
        done,
        unknown,
    }
}

pub(super) fn build_workspace_summaries(
    list: &CoreListResult,
    world: Option<&AppWorld>,
    inspect_worktree: impl Fn(&Path, Option<&Path>) -> Option<WorkspaceWorktree>,
) -> Vec<WorkspaceSummary> {
    let app_index = world.map(index_app_terminals).unwrap_or_default();
    let mut by_workspace: BTreeMap<HerdrId, Vec<(&CoreTerminal, Option<&AppTerminalLocation>)>> =
        BTreeMap::new();

    for terminal in &list.terminals {
        if !is_local_live_terminal(terminal) {
            continue;
        }
        let location = app_index.get(&terminal.address);
        let Ok((workspace_id, _, _, _)) = terminal_topology_ids(terminal, location) else {
            continue;
        };
        by_workspace
            .entry(workspace_id)
            .or_default()
            .push((terminal, location));
    }

    let mut summaries = Vec::with_capacity(by_workspace.len());
    for (workspace_id, members) in by_workspace {
        let first_location = members.first().and_then(|(_, loc)| *loc);
        let tab_count = first_location.map_or(1, |loc| loc.space_tab_count);
        let pane_count = first_location.map_or(members.len(), |loc| loc.space_pane_count);
        let label = first_location
            .map(|loc| loc.space_name.clone())
            .filter(|name| !name.is_empty());

        let worktree = members.iter().find_map(|(terminal, location)| {
            let checkout = terminal_checkout_path(terminal, *location)?;
            let repo_root = terminal
                .labels
                .get(LABEL_REPO_ROOT)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute());
            inspect_worktree(&checkout, repo_root.as_deref())
        });

        let single_managed = (members.len() == 1 && tab_count == 1 && pane_count == 1)
            .then(|| members.first().copied())
            .flatten()
            .filter(|(terminal, _)| is_managed_terminal(terminal));

        let (terminal_id, pane_id, agent_name, agent_status, completion_seq) =
            if let Some((terminal, location)) = single_managed {
                let ids = terminal_topology_ids(terminal, location).ok();
                (
                    ids.as_ref().map(|(_, _, _, tid)| tid.clone()),
                    ids.as_ref().map(|(_, _, pid, _)| pid.clone()),
                    terminal
                        .labels
                        .get(LABEL_NAME)
                        .cloned()
                        .or_else(|| terminal.name.clone()),
                    map_terminal_status(terminal),
                    map_completion_seq(terminal),
                )
            } else {
                let status = members
                    .iter()
                    .map(|(terminal, _)| map_terminal_status(terminal))
                    .next()
                    .unwrap_or(AgentStatus::Unknown);
                (None, None, None, status, None)
            };

        summaries.push(WorkspaceSummary {
            id: workspace_id,
            label,
            agent_status,
            worktree,
            tab_count,
            pane_count,
            terminal_id,
            pane_id,
            agent_name,
            completion_seq,
        });
    }

    summaries
}
