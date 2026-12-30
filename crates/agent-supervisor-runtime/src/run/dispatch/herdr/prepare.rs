use std::path::Path;

use agent_supervisor_domain::{
    CommitSha, Forge, HerdrId, NonEmptyText, PartialError, RepositoryId,
};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{HerdrControlPort, PreparedWorktree, WorktreeCreateOutcome, WorktreeTarget},
};
use agent_supervisor_store::{
    cleanup::WorkspaceLaunch, planning::WorktreeCollision, store::MachineState,
};

use super::{
    PreparedSessionLookup,
    checkout::{
        BaseCommitCheck, CheckoutAlignment, align_existing_checkout, ensure_base_commit_available,
        sanitize_reason_value, verify_colliding_checkout,
    },
    checkout_state::{WorkspaceCheckoutState, workspace_checkout_state},
    prepared_session, workspace_label,
};
use crate::run::{
    RunError, WakeupBatch,
    dispatch::{Session, error, recovery, workflow},
};

pub(in crate::run::dispatch) struct PreparedSession {
    pub session: Session,
    pub created_workspace: Option<WorkspaceLaunch>,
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

    pub(super) fn ephemeral_workspace(&self) -> Option<&HerdrId> {
        self.created_checkout
            .as_ref()
            .or(self.opened_workspace.as_ref())
    }
}

pub(in crate::run::dispatch) enum WorkspacePreparation {
    Ready(Box<PreparedSession>),
    IncompatibleProfile,
    ParkForHuman {
        reason: String,
        collision: Option<WorktreeCollision>,
    },
    DeferRemoteHeadMoved,
}

enum WorktreeOpenResult {
    Prepared(PreparedWorktree),
    ParkForHuman {
        reason: String,
        collision: Option<WorktreeCollision>,
    },
    DeferRemoteHeadMoved,
}

fn worktree_collision(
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

fn missing_checkout_park_reason(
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

#[expect(
    clippy::too_many_arguments,
    reason = "verifies and optionally fast-forwards an existing checkout before opening Herdr"
)]
fn open_aligned_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    cwd: &Path,
    checkout_path: &Path,
    target: WorktreeTarget<'_>,
    forge: Forge,
    repository: &str,
    branch: &str,
    label: &str,
    expected_local_head: Option<&CommitSha>,
) -> Result<WorktreeOpenResult, RunError> {
    if let Some(expected_head) = expected_local_head {
        match align_existing_checkout(
            git_port,
            checkout_path,
            forge,
            repository,
            branch,
            expected_head,
        ) {
            CheckoutAlignment::Aligned => {}
            CheckoutAlignment::RemoteHeadMoved => {
                return Ok(WorktreeOpenResult::DeferRemoteHeadMoved);
            }
            CheckoutAlignment::Unalignable(reason) => {
                return Ok(WorktreeOpenResult::ParkForHuman {
                    reason,
                    collision: None,
                });
            }
        }
    }
    match herdr_port.open_worktree(cwd, target, label) {
        Ok(prepared) => Ok(WorktreeOpenResult::Prepared(prepared)),
        Err(err) => {
            if workspace_checkout_state(&checkout_path.to_string_lossy())
                == WorkspaceCheckoutState::Missing
            {
                return Ok(WorktreeOpenResult::ParkForHuman {
                    reason: missing_checkout_park_reason(None, checkout_path, repository, branch),
                    collision: None,
                });
            }
            Err(error(err))
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "acquires, aligns or verifies a worktree checkout against repository, branch and commit invariants"
)]
fn acquire_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    cwd: &Path,
    forge: Forge,
    repository: &str,
    branch: &str,
    label: &str,
    pr_number: Option<u64>,
    base: Option<&CommitSha>,
    expected_local_head: Option<&CommitSha>,
) -> Result<WorktreeOpenResult, RunError> {
    match git_port.worktree_path(cwd, branch) {
        Ok(Some(existing_path)) => {
            return open_aligned_worktree(
                herdr_port,
                git_port,
                cwd,
                &existing_path,
                WorktreeTarget::Branch(branch),
                forge,
                repository,
                branch,
                label,
                expected_local_head,
            );
        }
        Err(_) => {
            return herdr_port
                .open_worktree(cwd, WorktreeTarget::Branch(branch), label)
                .map(WorktreeOpenResult::Prepared)
                .map_err(error);
        }
        Ok(None) => {}
    }
    if let Some(base_sha) = base {
        match ensure_base_commit_available(
            git_port, cwd, forge, repository, branch, pr_number, base_sha,
        ) {
            BaseCommitCheck::Available => {}
            BaseCommitCheck::Unavailable(reason) => {
                return Ok(WorktreeOpenResult::ParkForHuman {
                    reason,
                    collision: None,
                });
            }
        }
    }
    match herdr_port
        .create_worktree(cwd, branch, label, base.map(CommitSha::as_str))
        .map_err(error)?
    {
        WorktreeCreateOutcome::Created(prepared) => Ok(WorktreeOpenResult::Prepared(prepared)),
        WorktreeCreateOutcome::AlreadyExists {
            checkout_path: Some(path),
            ..
        } => {
            if workspace_checkout_state(&path.to_string_lossy()) == WorkspaceCheckoutState::Missing
            {
                return Ok(WorktreeOpenResult::ParkForHuman {
                    reason: missing_checkout_park_reason(None, &path, repository, branch),
                    collision: None,
                });
            }
            if let Err(reason) =
                verify_colliding_checkout(git_port, &path, forge, repository, branch)
            {
                return Ok(WorktreeOpenResult::ParkForHuman {
                    reason,
                    collision: worktree_collision(&path, forge, repository, branch),
                });
            }
            open_aligned_worktree(
                herdr_port,
                git_port,
                cwd,
                &path,
                WorktreeTarget::Path(&path),
                forge,
                repository,
                branch,
                label,
                expected_local_head,
            )
        }
        WorktreeCreateOutcome::AlreadyExists {
            checkout_path: None,
            failure,
        } => match git_port.worktree_path(cwd, branch) {
            Ok(Some(existing_path)) => open_aligned_worktree(
                herdr_port,
                git_port,
                cwd,
                &existing_path,
                WorktreeTarget::Branch(branch),
                forge,
                repository,
                branch,
                label,
                expected_local_head,
            ),
            _ => Err(error(failure)),
        },
    }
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
    reason = "missing prepared session inspects checkout state before parking and closing ephemeral workspaces"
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
    Ok(WorkspacePreparation::ParkForHuman { reason, collision })
}

fn build_prepared_session(
    candidate: &Candidate,
    prepared: PreparedWorktree,
    session: Session,
    checkout: Option<std::path::PathBuf>,
    forge: Forge,
    branch: &str,
) -> PreparedSession {
    let created_workspace = candidate
        .repository
        .as_ref()
        .filter(|_| !prepared.already_open)
        .and_then(|repository| {
            Some(WorkspaceLaunch {
                workspace: prepared.workspace_id.clone(),
                root_pane: HerdrId::parse(&session.pane_id).ok()?,
                checkout: checkout?,
                legacy_agent_name: None,
                repository: repository.clone(),
                forge,
                branch: branch.to_owned(),
            })
        });
    let opened_workspace = (!prepared.already_open && !prepared.created_checkout)
        .then(|| prepared.workspace_id.clone());
    PreparedSession {
        session,
        created_workspace,
        created_checkout: prepared.created_checkout.then_some(prepared.workspace_id),
        opened_workspace,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "workspace preparation joins Herdr/Git ports, launch target, checkout alignment and state"
)]
pub(in crate::run::dispatch) fn prepare_workspace(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    candidate: &Candidate,
    batch: &WakeupBatch,
    launch: &workflow::Launch,
    existing: Option<Session>,
    forge: Forge,
    cwd: &Path,
    state: &MachineState,
    expected_local_head: Option<&CommitSha>,
    diagnostics: &mut Vec<PartialError>,
) -> Result<WorkspacePreparation, RunError> {
    if let Some(session) = existing {
        return Ok(WorkspacePreparation::Ready(Box::new(PreparedSession {
            session,
            created_workspace: None,
            created_checkout: None,
            opened_workspace: None,
        })));
    }
    let repository = candidate
        .repository
        .as_ref()
        .ok_or_else(|| error("missing repository"))?;
    let pr = crate::run::dispatch::ci::pull_request(batch, state);
    let base = pr.map(agent_supervisor_domain::PullRequest::head_sha);
    let pr_number = pr.map(|pull_request| pull_request.number().get());
    let prepared = match acquire_worktree(
        herdr_port,
        git_port,
        cwd,
        forge,
        repository.as_str(),
        &launch.branch,
        workspace_label(&candidate.work_id),
        pr_number,
        base,
        expected_local_head,
    )? {
        WorktreeOpenResult::Prepared(prepared) => prepared,
        WorktreeOpenResult::ParkForHuman { reason, collision } => {
            return Ok(WorkspacePreparation::ParkForHuman { reason, collision });
        }
        WorktreeOpenResult::DeferRemoteHeadMoved => {
            return Ok(WorkspacePreparation::DeferRemoteHeadMoved);
        }
    };
    let (session, checkout) = match prepared_session(
        herdr_port,
        git_port,
        &prepared,
        candidate,
        forge,
        &launch.branch,
        diagnostics,
    ) {
        Ok(PreparedSessionLookup::Found { session, checkout }) => (session, checkout),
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
    Ok(WorkspacePreparation::Ready(Box::new(
        build_prepared_session(
            candidate,
            prepared,
            session,
            checkout,
            forge,
            &launch.branch,
        ),
    )))
}
