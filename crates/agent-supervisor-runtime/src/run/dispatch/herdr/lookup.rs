use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use agent_supervisor_domain::{Forge, PartialError, naming::branch_matches_github_issue_number};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{DispatchSnapshot, HerdrControlPort, PreparedWorktree},
};

use super::{
    super::{Session, error},
    checkout_state::{
        WorkspaceCheckoutInspection, inspect_workspace_checkout, missing_checkout_partial_error,
    },
    session, to_session,
};
use crate::run::RunError;

pub(in crate::run::dispatch) struct VerifiedTerminal {
    pub session: Session,
    pub checkout_path: String,
}

pub(in crate::run::dispatch) enum TerminalCheckoutLookup {
    Ready(VerifiedTerminal),
    Busy,
    Unverifiable,
}

pub(in crate::run::dispatch) fn terminal_checkout(
    snapshot: &DispatchSnapshot,
    expected: &Session,
) -> TerminalCheckoutLookup {
    let mut agents = snapshot
        .agents
        .iter()
        .filter(|agent| agent.terminal_id == expected.terminal_id);
    let session = match (expected.agent.is_some(), agents.next()) {
        (_, Some(observed)) => {
            if agents.next().is_some()
                || observed.pane_id != expected.pane_id
                || (expected.agent.is_none() && observed.agent.is_some())
            {
                return TerminalCheckoutLookup::Unverifiable;
            }
            if !["idle", "done"].contains(&observed.status.as_str()) {
                return TerminalCheckoutLookup::Busy;
            }
            to_session(observed.clone())
        }
        (true, None) => return TerminalCheckoutLookup::Unverifiable,
        (false, None) => expected.clone(),
    };
    let mut panes = snapshot
        .panes
        .iter()
        .filter(|pane| pane.terminal_id.as_deref() == Some(expected.terminal_id.as_str()));
    let Some(pane) = panes.next() else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    if panes.next().is_some() || pane.pane_id.as_deref() != Some(expected.pane_id.as_str()) {
        return TerminalCheckoutLookup::Unverifiable;
    }
    let Some(workspace_id) = pane.workspace_id.as_deref().filter(|id| !id.is_empty()) else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    let mut workspaces = snapshot
        .workspaces
        .iter()
        .filter(|workspace| workspace.workspace_id.as_deref() == Some(workspace_id));
    let Some(workspace) = workspaces.next() else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    if workspaces.next().is_some() {
        return TerminalCheckoutLookup::Unverifiable;
    }
    let Some(checkout_path) = workspace
        .checkout_path
        .as_deref()
        .filter(|path| !path.is_empty() && Path::new(path).is_absolute())
    else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    TerminalCheckoutLookup::Ready(VerifiedTerminal {
        session,
        checkout_path: checkout_path.to_owned(),
    })
}

pub(super) enum PreparedSessionLookup {
    Found {
        session: Session,
        checkout: Option<PathBuf>,
        branch: String,
        live_agent_names: BTreeSet<String>,
    },
    Missing {
        checkout: Option<PathBuf>,
        checkout_missing: bool,
    },
}

#[expect(
    clippy::too_many_arguments,
    reason = "prepared session lookup checks Herdr snapshot workspaces against the repo worktree list"
)]
pub(super) fn prepared_session(
    herdr: &dyn HerdrControlPort,
    git: &dyn GitDispatchPort,
    cwd: &Path,
    prepared: &PreparedWorktree,
    candidate: &Candidate,
    forge: Forge,
    branch: &str,
    diagnostics: &mut Vec<PartialError>,
) -> Result<PreparedSessionLookup, RunError> {
    let snapshot = herdr.snapshot().map_err(error)?;
    let checkout = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id.as_deref() == Some(prepared.workspace_id.as_str()))
        .and_then(|workspace| workspace.checkout_path.as_deref())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let lookup = find(git, cwd, &snapshot, candidate, forge, branch, diagnostics)?;
    let checkout_missing = lookup
        .missing_workspace_ids
        .iter()
        .any(|id| id == prepared.workspace_id.as_str());
    let Some(session) = lookup
        .session
        .filter(|session| prepared.root_pane_id.as_deref() == Some(session.pane_id.as_str()))
    else {
        return Ok(PreparedSessionLookup::Missing {
            checkout,
            checkout_missing,
        });
    };
    let live_agent_names = snapshot
        .live_agent_names()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    Ok(PreparedSessionLookup::Found {
        session,
        checkout,
        branch: lookup.branch.unwrap_or_else(|| branch.to_owned()),
        live_agent_names,
    })
}

fn matches_work_branch(candidate: &Candidate, branch: &str, current: &str) -> bool {
    if current == branch {
        return true;
    }
    if !candidate.issue {
        return false;
    }
    if let Some((_, number)) = candidate.work_id.rsplit_once('#') {
        return branch_matches_github_issue_number(current, number);
    }
    matches_linear_branch(current, &candidate.work_id)
}

fn matches_linear_branch(current: &str, work_id: &str) -> bool {
    if work_id.is_empty() || current.len() < work_id.len() {
        return false;
    }
    let Some((prefix, rest)) = current.split_at_checked(work_id.len()) else {
        return false;
    };
    prefix.eq_ignore_ascii_case(work_id)
        && (rest.is_empty() || rest.starts_with('-') || rest.starts_with('/'))
}

pub(in crate::run::dispatch) struct FindOutcome {
    pub session: Option<Session>,
    pub branch: Option<String>,
    pub missing_workspace_ids: Vec<String>,
}

fn collect_workspace_sessions(
    snapshot: &DispatchSnapshot,
    workspace_id: Option<&str>,
    branch_name: &str,
    sessions: &mut Vec<(Session, String)>,
) -> Result<(), RunError> {
    for pane in snapshot
        .panes
        .iter()
        .filter(|pane| pane.workspace_id.as_deref() == workspace_id)
    {
        let Some(terminal) = pane.terminal_id.as_deref() else {
            return Err(error("missing terminal ID"));
        };
        let found = if let Some(session) = session(snapshot, terminal) {
            session
        } else {
            let Some(pane_id) = pane.pane_id.clone() else {
                return Err(error("missing pane ID"));
            };
            Session {
                terminal_id: terminal.to_owned(),
                pane_id,
                agent: None,
                status: "idle".to_owned(),
                state_change_seq: 0,
                completion_seq: None,
                managed: true,
            }
        };
        sessions.push((found, branch_name.to_owned()));
    }
    Ok(())
}

pub(in crate::run::dispatch) fn find(
    git: &dyn GitDispatchPort,
    cwd: &Path,
    snapshot: &DispatchSnapshot,
    candidate: &Candidate,
    forge: Forge,
    branch: &str,
    diagnostics: &mut Vec<PartialError>,
) -> Result<FindOutcome, RunError> {
    let Some(repo) = candidate.repository.as_ref() else {
        return Err(error("missing repository"));
    };
    let mut sessions = Vec::new();
    let mut missing_workspace_ids = Vec::new();
    let mut prunable_worktrees: Option<Vec<PathBuf>> = None;
    for workspace in &snapshot.workspaces {
        let Some(path) = workspace.checkout_path.as_deref() else {
            continue;
        };
        let workspace_id = workspace.workspace_id.as_deref();
        let mut matched_branch = None;
        match inspect_workspace_checkout(git, path, forge, repo.as_str(), |current| {
            let ok = matches_work_branch(candidate, branch, current);
            if ok {
                matched_branch = Some(current.to_owned());
            }
            ok
        }) {
            WorkspaceCheckoutInspection::Matched => {}
            WorkspaceCheckoutInspection::Unmatched => continue,
            WorkspaceCheckoutInspection::Missing { path } => {
                let partial = missing_checkout_partial_error(workspace_id, &path)?;
                if !diagnostics.contains(&partial) {
                    diagnostics.push(partial);
                }
                if let Some(id) = workspace_id {
                    missing_workspace_ids.push(id.to_owned());
                }
                continue;
            }
            WorkspaceCheckoutInspection::Error { path, detail } => {
                let prunable = prunable_worktrees.get_or_insert_with(|| {
                    git.list_worktrees(cwd)
                        .map(|trees| {
                            trees
                                .into_iter()
                                .skip(1)
                                .filter(|tree| tree.prunable && !tree.locked)
                                .map(|tree| tree.path)
                                .collect()
                        })
                        .unwrap_or_default()
                });
                if prunable.iter().any(|prunable_path| {
                    super::checkout_state::same_path(prunable_path, Path::new(&path))
                }) {
                    let partial = missing_checkout_partial_error(workspace_id, &path)?;
                    if !diagnostics.contains(&partial) {
                        diagnostics.push(partial);
                    }
                    if let Some(id) = workspace_id {
                        missing_workspace_ids.push(id.to_owned());
                    }
                    continue;
                }
                return Err(error(detail));
            }
        }
        let branch_name = matched_branch.as_deref().unwrap_or(branch);
        collect_workspace_sessions(snapshot, workspace_id, branch_name, &mut sessions)?;
    }
    if sessions.len() > 1 {
        return Err(error(
            "ambiguous existing Herdr session; human selection required",
        ));
    }
    let (session, matched_branch) = sessions.pop().map_or((None, None), |(session, branch)| {
        (Some(session), Some(branch))
    });
    Ok(FindOutcome {
        session,
        branch: matched_branch,
        missing_workspace_ids,
    })
}
