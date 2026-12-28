use std::path::Path;

use agent_supervisor_config::{ResolvedProfile, ResolvedWorkflowConfig};
use agent_supervisor_domain::{CommitSha, Forge, HerdrId};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{HerdrControlPort, PreparedWorktree, WorktreeCreateOutcome, WorktreeTarget},
};
use agent_supervisor_store::{
    cleanup::WorkspaceLaunch,
    store::{MachineState, RunLock},
};

use super::{prepared_session, start_agent, verify_ready_for_submit, workspace_label};
use crate::run::{
    RunError, WakeupBatch,
    dispatch::{DispatchPorts, Session, error, recovery, scope, workflow},
};

pub(in crate::run::dispatch) struct PreparedSession {
    pub session: Session,
    pub created_workspace: Option<WorkspaceLaunch>,
    created_checkout: Option<HerdrId>,
}

pub(in crate::run::dispatch) enum WorkspacePreparation {
    Ready(Box<PreparedSession>),
    IncompatibleProfile,
    CheckoutCollision(String),
}

enum WorktreeOpenResult {
    Prepared(PreparedWorktree),
    Collision(String),
}

fn sanitize_reason_value(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.chars().any(char::is_control) {
        trimmed
            .chars()
            .flat_map(char::escape_default)
            .collect::<String>()
    } else {
        trimmed.to_owned()
    }
}

fn verify_colliding_checkout(
    git_port: &dyn GitDispatchPort,
    path: &Path,
    forge: Forge,
    repository: &str,
    expected_branch: &str,
) -> Result<(), String> {
    let display = sanitize_reason_value(&path.to_string_lossy());
    let expected = sanitize_reason_value(expected_branch);
    let prefix = recovery::WORKTREE_COLLISION_PREFIX;
    if !path.is_absolute() || !path.is_dir() {
        return Err(format!(
            "{prefix}'{display}' is not an accessible checkout directory for {repository} ('{expected}'); resolve or remove it before relaunch"
        ));
    }
    let path_str = path.to_string_lossy();
    match git_port.repository_matches(&path_str, forge, repository) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{prefix}'{display}' does not belong to {repository}; resolve or remove it before relaunch"
            ));
        }
        Err(_) => {
            return Err(format!(
                "{prefix}'{display}' repository could not be verified for {repository}; resolve or remove it before relaunch"
            ));
        }
    }
    let current = git_port.current_branch(&path_str).map_err(|_| {
        format!(
            "{prefix}'{display}' branch could not be verified (expected '{expected}'); resolve or remove it before relaunch"
        )
    })?;
    let trimmed = current.trim();
    if trimmed.is_empty() {
        Err(format!(
            "{prefix}'{display}' is on a detached HEAD instead of expected branch '{expected}'; resolve or remove it before relaunch"
        ))
    } else if trimmed != expected_branch || expected_branch.is_empty() {
        let actual = sanitize_reason_value(trimmed);
        Err(format!(
            "{prefix}'{display}' is on branch '{actual}' instead of expected branch '{expected}'; resolve or remove it before relaunch"
        ))
    } else {
        Ok(())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "acquires or verifies a worktree checkout against repository and branch invariants"
)]
fn acquire_worktree(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    cwd: &Path,
    forge: Forge,
    repository: &str,
    branch: &str,
    label: &str,
    base: Option<&str>,
) -> Result<WorktreeOpenResult, RunError> {
    let open = git_port.worktree_exists(cwd, branch).unwrap_or(true);
    if open {
        return herdr_port
            .open_worktree(cwd, WorktreeTarget::Branch(branch), label)
            .map(WorktreeOpenResult::Prepared)
            .map_err(error);
    }
    match herdr_port
        .create_worktree(cwd, branch, label, base)
        .map_err(error)?
    {
        WorktreeCreateOutcome::Created(prepared) => Ok(WorktreeOpenResult::Prepared(prepared)),
        WorktreeCreateOutcome::AlreadyExists {
            checkout_path: Some(path),
            ..
        } => {
            if let Err(reason) =
                verify_colliding_checkout(git_port, &path, forge, repository, branch)
            {
                return Ok(WorktreeOpenResult::Collision(reason));
            }
            herdr_port
                .open_worktree(cwd, WorktreeTarget::Path(&path), label)
                .map(WorktreeOpenResult::Prepared)
                .map_err(error)
        }
        WorktreeCreateOutcome::AlreadyExists {
            checkout_path: None,
            failure,
        } => {
            if git_port.worktree_exists(cwd, branch).unwrap_or(false) {
                herdr_port
                    .open_worktree(cwd, WorktreeTarget::Branch(branch), label)
                    .map(WorktreeOpenResult::Prepared)
                    .map_err(error)
            } else {
                Err(error(failure))
            }
        }
    }
}

fn cleanup_created_checkout(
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

#[expect(
    clippy::too_many_arguments,
    reason = "workspace preparation joins Herdr/Git ports, launch target, checkout and state"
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
) -> Result<WorkspacePreparation, RunError> {
    if let Some(session) = existing {
        return Ok(WorkspacePreparation::Ready(Box::new(PreparedSession {
            session,
            created_workspace: None,
            created_checkout: None,
        })));
    }
    let repository = candidate
        .repository
        .as_ref()
        .ok_or_else(|| error("missing repository"))?;
    let base =
        crate::run::dispatch::ci::pull_request(batch, state).map(|pr| pr.head_sha().as_str());
    let prepared = match acquire_worktree(
        herdr_port,
        git_port,
        cwd,
        forge,
        repository.as_str(),
        &launch.branch,
        workspace_label(&candidate.work_id),
        base,
    )? {
        WorktreeOpenResult::Prepared(prepared) => prepared,
        WorktreeOpenResult::Collision(reason) => {
            return Ok(WorkspacePreparation::CheckoutCollision(reason));
        }
    };
    let (session, checkout) = match prepared_session(
        herdr_port,
        git_port,
        &prepared,
        candidate,
        forge,
        &launch.branch,
    ) {
        Ok(found) => found,
        Err(failure) if prepared.created_checkout => {
            return Err(cleanup_created_checkout(
                herdr_port,
                &prepared.workspace_id,
                failure,
            ));
        }
        Err(failure) => return Err(failure),
    };
    if !recovery::session_profile_compatible(
        state,
        candidate,
        Some(&session),
        launch.profile.as_ref(),
    ) {
        if prepared.created_checkout {
            let _ = herdr_port.remove_worktree(&prepared.workspace_id);
        }
        return Ok(WorkspacePreparation::IncompatibleProfile);
    }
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
                branch: launch.branch.clone(),
            })
        });
    Ok(WorkspacePreparation::Ready(Box::new(PreparedSession {
        session,
        created_workspace,
        created_checkout: prepared.created_checkout.then_some(prepared.workspace_id),
    })))
}

fn ensure_agent_ready(
    herdr_port: &dyn HerdrControlPort,
    candidate: &Candidate,
    batch: &WakeupBatch,
    prepared: &PreparedSession,
    session: &Session,
    profile: Option<&ResolvedProfile>,
) -> Result<Session, RunError> {
    match start_agent(herdr_port, candidate, batch, session, profile) {
        Ok(session) => Ok(session),
        Err(failure) => match prepared.created_checkout.as_ref() {
            Some(workspace_id) => Err(cleanup_created_checkout(herdr_port, workspace_id, failure)),
            None => Err(failure),
        },
    }
}

fn persist_profiled_work(
    lock: &RunLock,
    state: &mut MachineState,
    candidate: &Candidate,
    profile: Option<&ResolvedProfile>,
) -> Result<(), RunError> {
    if profile.is_some()
        && state
            .planning_mut()
            .profiled_work
            .insert(candidate.work_id.clone())
    {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "orders pre-submit verification before agent startup for untracked panes"
)]
pub(in crate::run::dispatch) fn verify_and_start_session(
    ports: DispatchPorts<'_>,
    lock: &RunLock,
    state: &mut MachineState,
    batch: &WakeupBatch,
    candidate: &Candidate,
    prepared: &PreparedSession,
    forge_kind: Forge,
    repo: &str,
    launch: &workflow::Launch,
    resolved: &ResolvedWorkflowConfig,
    expected_local_head: Option<&CommitSha>,
) -> Result<Option<Session>, RunError> {
    if prepared.session.agent.is_some() {
        let session = ensure_agent_ready(
            ports.herdr,
            candidate,
            batch,
            prepared,
            &prepared.session,
            launch.profile.as_ref(),
        )?;
        let Some(session) = verify_ready_for_submit(
            ports.herdr,
            ports.git,
            state,
            candidate,
            session,
            forge_kind,
            repo,
            &launch.branch,
            expected_local_head,
        ) else {
            return Ok(None);
        };
        if !scope::verify_before_submit(ports.forge, batch, candidate.kind, state, resolved)? {
            return Ok(None);
        }
        persist_profiled_work(lock, state, candidate, launch.profile.as_ref())?;
        return Ok(Some(session));
    }
    let Some(session) = verify_ready_for_submit(
        ports.herdr,
        ports.git,
        state,
        candidate,
        prepared.session.clone(),
        forge_kind,
        repo,
        &launch.branch,
        expected_local_head,
    ) else {
        return Ok(None);
    };
    if !scope::verify_before_submit(ports.forge, batch, candidate.kind, state, resolved)? {
        return Ok(None);
    }
    persist_profiled_work(lock, state, candidate, launch.profile.as_ref())?;
    let session = ensure_agent_ready(
        ports.herdr,
        candidate,
        batch,
        prepared,
        &session,
        launch.profile.as_ref(),
    )?;
    Ok(Some(session))
}
