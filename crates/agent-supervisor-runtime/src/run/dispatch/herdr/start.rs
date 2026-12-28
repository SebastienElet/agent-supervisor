use agent_supervisor_config::{ResolvedProfile, ResolvedWorkflowConfig};
use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::herdr::HerdrControlPort;
use agent_supervisor_store::store::{MachineState, RunLock};

use super::{
    SubmitReadiness,
    prepare::{PreparedSession, cleanup_created_checkout},
    start_agent, verify_ready_for_submit,
};
use crate::run::{
    RunError, WakeupBatch,
    dispatch::{DispatchPorts, Session, scope, workflow},
};

pub(in crate::run::dispatch) enum VerifyStartOutcome {
    Ready(Session),
    Skipped,
    ParkForHuman(String),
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
        Err(failure) => match prepared.created_checkout() {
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

fn close_ephemeral_workspace(herdr_port: &dyn HerdrControlPort, prepared: &PreparedSession) {
    if let Some(workspace_id) = prepared.ephemeral_workspace() {
        let _ = herdr_port.close_workspace(workspace_id);
    }
}

fn cleanup_aborted_session(herdr_port: &dyn HerdrControlPort, prepared: &PreparedSession) {
    if let Some(workspace_id) = prepared.created_checkout() {
        let _ = herdr_port.remove_worktree(workspace_id);
    } else if let Some(workspace_id) = prepared.opened_workspace() {
        let _ = herdr_port.close_workspace(workspace_id);
    }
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
) -> Result<VerifyStartOutcome, RunError> {
    let session = if prepared.session.agent.is_some() {
        ensure_agent_ready(
            ports.herdr,
            candidate,
            batch,
            prepared,
            &prepared.session,
            launch.profile.as_ref(),
        )?
    } else {
        prepared.session.clone()
    };
    let session = match verify_ready_for_submit(
        ports.herdr,
        ports.git,
        state,
        candidate,
        session,
        forge_kind,
        repo,
        &launch.branch,
        expected_local_head,
    ) {
        SubmitReadiness::Ready(session) => session,
        SubmitReadiness::Skip => {
            if let Some(workspace_id) = prepared.opened_workspace() {
                let _ = ports.herdr.close_workspace(workspace_id);
            }
            return Ok(VerifyStartOutcome::Skipped);
        }
        SubmitReadiness::Mismatch(reason) => {
            close_ephemeral_workspace(ports.herdr, prepared);
            return Ok(VerifyStartOutcome::ParkForHuman(reason));
        }
    };
    match scope::verify_before_submit(ports.forge, batch, candidate.kind, state, resolved) {
        Ok(true) => {}
        Ok(false) => {
            cleanup_aborted_session(ports.herdr, prepared);
            return Ok(VerifyStartOutcome::Skipped);
        }
        Err(err) => {
            close_ephemeral_workspace(ports.herdr, prepared);
            return Err(err);
        }
    }
    persist_profiled_work(lock, state, candidate, launch.profile.as_ref())?;
    let session = if prepared.session.agent.is_some() {
        session
    } else {
        ensure_agent_ready(
            ports.herdr,
            candidate,
            batch,
            prepared,
            &session,
            launch.profile.as_ref(),
        )?
    };
    Ok(VerifyStartOutcome::Ready(session))
}
