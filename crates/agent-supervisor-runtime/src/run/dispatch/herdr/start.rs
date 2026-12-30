use std::path::PathBuf;

use agent_supervisor_config::{Harness, ResolvedProfile, ResolvedWorkflowConfig};
use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::herdr::HerdrControlPort;
use agent_supervisor_store::store::{MachineState, RunLock};

use super::{
    StartAgentOptions, SubmitReadiness,
    prepare::{PreparedSession, cleanup_created_checkout},
    start_agent, verify_ready_for_submit,
};
use crate::run::{
    RunError, WakeupBatch,
    dispatch::{DispatchPorts, Session, entry_skill, scope, workflow},
};

pub(in crate::run::dispatch) struct StartedSession {
    pub session: Session,
    pub context_file: Option<PathBuf>,
    pub started_with_system_prompt_file: bool,
    pub claude_session_id: Option<String>,
}

pub(in crate::run::dispatch) enum VerifyStartOutcome {
    Ready(StartedSession),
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
    options: StartAgentOptions<'_>,
) -> Result<Session, RunError> {
    match start_agent(herdr_port, candidate, batch, session, profile, options) {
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
            StartAgentOptions::default(),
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
    finalize_session_start(
        ports.herdr,
        lock,
        state,
        batch,
        candidate,
        prepared,
        session,
        launch,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "writes entry skill context, starts untracked agents and records Claude session identity"
)]
fn finalize_session_start(
    herdr_port: &dyn HerdrControlPort,
    lock: &RunLock,
    state: &mut MachineState,
    batch: &WakeupBatch,
    candidate: &Candidate,
    prepared: &PreparedSession,
    session: Session,
    launch: &workflow::Launch,
) -> Result<VerifyStartOutcome, RunError> {
    let written_context = match &launch.prompt {
        workflow::LaunchPrompt::Direct(_) => None,
        workflow::LaunchPrompt::EntrySkill(dispatch) => Some(entry_skill::write_context_file(
            lock.paths().root(),
            &candidate.id,
            &dispatch.context,
        )?),
    };
    let is_claude_entry_skill = matches!(
        &launch.prompt,
        workflow::LaunchPrompt::EntrySkill(dispatch) if dispatch.harness == Harness::Claude
    );
    if prepared.session.agent.is_some() {
        let claude_session_id = state
            .planning()
            .claude_sessions
            .get(&session.terminal_id)
            .cloned();
        return Ok(VerifyStartOutcome::Ready(StartedSession {
            session,
            context_file: written_context.map(|written| written.path),
            started_with_system_prompt_file: false,
            claude_session_id,
        }));
    }
    let fresh_claude_session_id = is_claude_entry_skill
        .then(|| entry_skill::generate_claude_session_id(&candidate.id, &session.terminal_id));
    let start_options = if is_claude_entry_skill {
        StartAgentOptions {
            session_id: fresh_claude_session_id.as_deref(),
            append_system_prompt_file: written_context.as_ref().map(|file| file.path.as_path()),
            add_dir: written_context.as_ref().map(|file| file.dir.as_path()),
        }
    } else {
        StartAgentOptions::default()
    };
    let session = ensure_agent_ready(
        herdr_port,
        candidate,
        batch,
        prepared,
        &session,
        launch.profile.as_ref(),
        start_options,
    )?;
    if let Some(session_id) = fresh_claude_session_id.as_ref() {
        state
            .planning_mut()
            .claude_sessions
            .insert(session.terminal_id.clone(), session_id.clone());
    }
    Ok(VerifyStartOutcome::Ready(StartedSession {
        session,
        context_file: written_context.map(|written| written.path),
        started_with_system_prompt_file: is_claude_entry_skill,
        claude_session_id: fresh_claude_session_id,
    }))
}
