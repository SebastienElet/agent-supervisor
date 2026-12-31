use std::{collections::BTreeSet, path::Path};

use agent_supervisor_domain::{
    CommitSha, ErrorCode, Forge, HerdrId, NonEmptyText, PartialError, PartialErrorScope,
    RepositoryId,
};
use agent_supervisor_planning::{Candidate, CandidateKind};
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{DispatchSnapshot, HerdrControlPort, PreparedWorktree},
};
use agent_supervisor_store::{
    cleanup::WorkspaceLaunch, planning::WorktreeCollision, store::MachineState,
};

use super::{
    PreparedSessionLookup,
    checkout::{sanitize_reason_value, verify_colliding_checkout},
    managed_worktree::{WorktreeOpenResult, WorktreeRequest, acquire_worktree},
    prepared_session,
};
use crate::{
    naming::workspace_label,
    run::{
        RunError, WakeupBatch,
        dispatch::{Session, error, recovery, workflow},
    },
};

pub(super) fn worktree_collision(
    path: &Path,
    forge: Forge,
    repository: &str,
    expected_branch: &str,
) -> Option<WorktreeCollision> {
    if !path.is_absolute() {
        return None;
    }
    Some(WorktreeCollision {
        checkout_path: path.to_path_buf(),
        forge,
        repository: RepositoryId::parse(repository).ok()?,
        expected_branch: NonEmptyText::parse(expected_branch).ok()?,
    })
}

pub(super) fn missing_checkout_park_reason(
    workspace_id: Option<&HerdrId>,
    path: &Path,
    repository: &str,
    branch: &str,
) -> String {
    let display = sanitize_reason_value(&path.to_string_lossy());
    let expected = sanitize_reason_value(branch);
    let prefix = recovery::WORKTREE_DISPATCH_CONFLICT_PREFIX;
    workspace_id.map_or_else(
        || {
            format!(
                "{prefix}worktree checkout '{display}' for {repository} ('{expected}') does not exist; remove or recreate it before relaunch"
            )
        },
        |id| {
            format!(
                "{prefix}workspace '{id}' points to missing checkout '{display}' for {repository} ('{expected}'); remove or recreate it before relaunch"
            )
        },
    )
}

pub(super) fn record_worktree_conflict_diagnostic(
    diagnostics: &mut Vec<PartialError>,
    reason: &str,
) {
    if let (Ok(code), Ok(message)) = (
        ErrorCode::parse("worktree_dispatch_conflict"),
        NonEmptyText::parse(reason),
    ) {
        diagnostics.push(PartialError::new(
            PartialErrorScope::Adapter,
            Some(code),
            message,
        ));
    }
}

pub(in crate::run::dispatch) struct PreparedSession {
    pub session: Session,
    pub workspace_launch: Option<WorkspaceLaunch>,
    pub(super) live_agent_names: BTreeSet<String>,
    created_checkout: Option<HerdrId>,
    opened_workspace: Option<HerdrId>,
}

impl PreparedSession {
    pub(super) const fn created_checkout(&self) -> Option<&HerdrId> {
        self.created_checkout.as_ref()
    }

    pub(super) const fn opened_workspace(&self) -> Option<&HerdrId> {
        self.opened_workspace.as_ref()
    }

    pub(in crate::run::dispatch) fn ephemeral_workspace(&self) -> Option<&HerdrId> {
        self.created_checkout
            .as_ref()
            .or(self.opened_workspace.as_ref())
    }

    #[cfg(test)]
    pub(super) const fn for_test_created(session: Session, workspace_id: HerdrId) -> Self {
        Self {
            session,
            workspace_launch: None,
            live_agent_names: BTreeSet::new(),
            created_checkout: Some(workspace_id),
            opened_workspace: None,
        }
    }

    #[cfg(test)]
    pub(super) const fn for_test_opened(session: Session, workspace_id: HerdrId) -> Self {
        Self {
            session,
            workspace_launch: None,
            live_agent_names: BTreeSet::new(),
            created_checkout: None,
            opened_workspace: Some(workspace_id),
        }
    }
}

pub(in crate::run::dispatch) enum WorkspacePreparation {
    Ready(Box<PreparedSession>),
    IncompatibleProfile,
    Skip,
    SkipWithBackoff,
    ParkForHuman {
        reason: String,
        collision: Option<WorktreeCollision>,
    },
    DeferRemoteHeadMoved(CommitSha),
}

pub(super) fn cleanup_created_checkout(
    herdr_port: &dyn HerdrControlPort,
    workspace_id: &HerdrId,
    failure: RunError,
) -> RunError {
    match herdr_port.remove_worktree(workspace_id) {
        Ok(()) => failure,
        Err(cleanup) => error(format!(
            "{failure}. Cleanup of {workspace_id} failed: {cleanup}"
        )),
    }
}

fn cleanup_prepared_workspace(herdr_port: &dyn HerdrControlPort, prepared: &PreparedWorktree) {
    if prepared.created_checkout {
        let _ = herdr_port.remove_worktree(&prepared.workspace_id);
    } else if !prepared.already_open {
        let _ = herdr_port.close_workspace(&prepared.workspace_id);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "missing prepared session inspects checkout state before closing ephemeral workspaces"
)]
fn handle_missing_prepared_session(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    prepared: &PreparedWorktree,
    checkout: Option<&Path>,
    checkout_missing: bool,
    forge: Forge,
    repository: &str,
    branch: &str,
    is_review: bool,
    diagnostics: &mut Vec<PartialError>,
) -> Result<WorkspacePreparation, RunError> {
    if prepared.created_checkout {
        return Err(cleanup_created_checkout(
            herdr_port,
            &prepared.workspace_id,
            error("prepared worktree has no observable session"),
        ));
    }
    let (reason, collision) = if checkout_missing && let Some(path) = checkout {
        (
            missing_checkout_park_reason(Some(&prepared.workspace_id), path, repository, branch),
            None,
        )
    } else {
        checkout
            .and_then(|path| {
                verify_colliding_checkout(git_port, path, forge, repository, branch)
                    .err()
                    .map(|reason| (reason, worktree_collision(path, forge, repository, branch)))
            })
            .unwrap_or_else(|| {
                (
                    format!(
                        "{}prepared worktree '{}' has no observable session for expected branch '{}'; resolve or remove it before relaunch",
                        recovery::WORKTREE_DISPATCH_CONFLICT_PREFIX,
                        prepared.workspace_id,
                        sanitize_reason_value(branch)
                    ),
                    None,
                )
            })
    };
    if !prepared.already_open
        && let Err(cleanup) = herdr_port.close_workspace(&prepared.workspace_id)
    {
        return Err(error(format!(
            "{reason}. Closing workspace {} failed: {cleanup}",
            prepared.workspace_id
        )));
    }
    if is_review {
        Ok(WorkspacePreparation::ParkForHuman { reason, collision })
    } else {
        record_worktree_conflict_diagnostic(diagnostics, &reason);
        Ok(WorkspacePreparation::SkipWithBackoff)
    }
}

fn build_workspace_launch(
    candidate: &Candidate,
    workspace: HerdrId,
    pane_id: &str,
    checkout: Option<std::path::PathBuf>,
    forge: Forge,
    branch: &str,
    runtime: agent_supervisor_domain::HerdrRuntime,
) -> Option<WorkspaceLaunch> {
    Some(WorkspaceLaunch {
        workspace,
        root_pane: HerdrId::parse(pane_id).ok()?,
        checkout: checkout?,
        legacy_agent_name: None,
        repository: candidate.repository.clone()?,
        forge,
        branch: branch.to_owned(),
        runtime,
    })
}

fn existing_workspace_launch(
    snapshot: &DispatchSnapshot,
    candidate: &Candidate,
    session: &Session,
    forge: Forge,
    branch: &str,
    runtime: agent_supervisor_domain::HerdrRuntime,
) -> Option<WorkspaceLaunch> {
    if session.agent.is_some() {
        return None;
    }
    let workspace_id = snapshot
        .panes
        .iter()
        .find(|pane| {
            pane.terminal_id.as_deref() == Some(session.terminal_id.as_str())
                && pane.pane_id.as_deref() == Some(session.pane_id.as_str())
        })
        .and_then(|pane| pane.workspace_id.as_deref())?;
    let checkout = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id.as_deref() == Some(workspace_id))
        .and_then(|workspace| workspace.checkout_path.as_deref())
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute());
    build_workspace_launch(
        candidate,
        HerdrId::parse(workspace_id).ok()?,
        &session.pane_id,
        checkout,
        forge,
        branch,
        runtime,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "records launch ownership, runtime and workspace cleanup binding from prepared checkout"
)]
fn build_prepared_session(
    candidate: &Candidate,
    prepared: PreparedWorktree,
    session: Session,
    checkout: Option<std::path::PathBuf>,
    live_agent_names: BTreeSet<String>,
    forge: Forge,
    branch: &str,
    runtime: agent_supervisor_domain::HerdrRuntime,
) -> PreparedSession {
    let workspace_launch = (!prepared.already_open || session.agent.is_none())
        .then(|| {
            build_workspace_launch(
                candidate,
                prepared.workspace_id.clone(),
                &session.pane_id,
                checkout,
                forge,
                branch,
                runtime,
            )
        })
        .flatten();
    let opened_workspace = (!prepared.already_open && !prepared.created_checkout)
        .then(|| prepared.workspace_id.clone());
    PreparedSession {
        session,
        workspace_launch,
        live_agent_names,
        created_checkout: prepared.created_checkout.then_some(prepared.workspace_id),
        opened_workspace,
    }
}

fn prepare_existing_session(
    snapshot: &DispatchSnapshot,
    candidate: &Candidate,
    session: Session,
    existing_branch: &str,
    forge: Forge,
    runtime: agent_supervisor_domain::HerdrRuntime,
) -> WorkspacePreparation {
    let workspace_launch = existing_workspace_launch(
        snapshot,
        candidate,
        &session,
        forge,
        existing_branch,
        runtime,
    );
    WorkspacePreparation::Ready(Box::new(PreparedSession {
        session,
        workspace_launch,
        live_agent_names: snapshot.live_agent_names().map(str::to_owned).collect(),
        created_checkout: None,
        opened_workspace: None,
    }))
}

fn unpack_open_result(
    result: WorktreeOpenResult,
) -> Result<PreparedWorktree, WorkspacePreparation> {
    match result {
        WorktreeOpenResult::Prepared(prepared) => Ok(prepared),
        WorktreeOpenResult::Skip => Err(WorkspacePreparation::Skip),
        WorktreeOpenResult::SkipWithBackoff => Err(WorkspacePreparation::SkipWithBackoff),
        WorktreeOpenResult::ParkForHuman { reason, collision } => {
            Err(WorkspacePreparation::ParkForHuman { reason, collision })
        }
        WorktreeOpenResult::DeferRemoteHeadMoved(live_head) => {
            Err(WorkspacePreparation::DeferRemoteHeadMoved(live_head))
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "workspace preparation joins Herdr/Git ports, launch target, checkout alignment and state"
)]
pub(in crate::run::dispatch) fn prepare_workspace(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    snapshot: &DispatchSnapshot,
    candidate: &Candidate,
    batch: &WakeupBatch,
    launch: &workflow::Launch,
    existing: Option<(Session, String)>,
    forge: Forge,
    cwd: &Path,
    state: &MachineState,
    expected_local_head: Option<&CommitSha>,
    diagnostics: &mut Vec<PartialError>,
) -> Result<WorkspacePreparation, RunError> {
    if let Some((session, existing_branch)) = existing {
        return Ok(prepare_existing_session(
            snapshot,
            candidate,
            session,
            &existing_branch,
            forge,
            herdr_port.runtime(),
        ));
    }
    let repository = candidate
        .repository
        .as_ref()
        .ok_or_else(|| error("missing repository"))?;
    let pr = crate::run::dispatch::ci::pull_request(batch, state);
    let request = WorktreeRequest {
        cwd,
        forge,
        repository: repository.as_str(),
        branch: &launch.branch,
        label: workspace_label(&candidate.work_id),
        pr_number: pr.map(|pull_request| pull_request.number().get()),
        base: pr.map(agent_supervisor_domain::PullRequest::head_sha),
        expected_local_head,
        is_review: candidate.kind == CandidateKind::Review,
    };
    let acquired = acquire_worktree(herdr_port, git_port, state, &request, diagnostics)?;
    let prepared = match unpack_open_result(acquired) {
        Ok(prepared) => prepared,
        Err(outcome) => return Ok(outcome),
    };
    let (session, checkout, matched_branch, live_agent_names) = match prepared_session(
        herdr_port,
        git_port,
        cwd,
        &prepared,
        candidate,
        forge,
        &launch.branch,
        diagnostics,
    ) {
        Ok(PreparedSessionLookup::Found {
            session,
            checkout,
            branch,
            live_agent_names,
        }) => (session, checkout, branch, live_agent_names),
        Ok(PreparedSessionLookup::Missing {
            checkout,
            checkout_missing,
        }) => {
            return handle_missing_prepared_session(
                herdr_port,
                git_port,
                &prepared,
                checkout.as_deref(),
                checkout_missing,
                forge,
                repository.as_str(),
                &launch.branch,
                request.is_review,
                diagnostics,
            );
        }
        Err(failure) if prepared.created_checkout => {
            return Err(cleanup_created_checkout(
                herdr_port,
                &prepared.workspace_id,
                failure,
            ));
        }
        Err(failure) => {
            cleanup_prepared_workspace(herdr_port, &prepared);
            return Err(failure);
        }
    };
    if !recovery::session_profile_compatible(
        state,
        candidate,
        Some(&session),
        launch.profile.as_ref(),
    ) {
        cleanup_prepared_workspace(herdr_port, &prepared);
        return Ok(WorkspacePreparation::IncompatibleProfile);
    }
    let ready = build_prepared_session(
        candidate,
        prepared,
        session,
        checkout,
        live_agent_names,
        forge,
        &matched_branch,
        herdr_port.runtime(),
    );
    Ok(WorkspacePreparation::Ready(Box::new(ready)))
}
