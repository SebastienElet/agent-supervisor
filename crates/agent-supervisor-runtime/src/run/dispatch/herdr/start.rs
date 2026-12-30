use std::path::PathBuf;

use agent_supervisor_config::{Harness, ResolvedProfile, ResolvedWorkflowConfig};
use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::herdr::HerdrControlPort;
use agent_supervisor_store::store::{MachineState, RunLock};

use serde_json::Value;

use super::{
    StartAgentOptions, StartAgentOutcome, SubmitReadiness,
    prepare::{PreparedSession, cleanup_created_checkout},
    sanitize_reason_value, start_agent, verify_ready_for_submit,
};
use crate::run::{
    RunError, WakeupBatch,
    dispatch::{DispatchPorts, Session, entry_skill, recovery, scope, workflow},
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
    PrHeadChanged(CommitSha),
    ParkForHuman(String),
}

fn parse_herdr_api_error(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    let payload = trimmed
        .strip_prefix("herdr rejected operation:")
        .map_or(trimmed, str::trim);
    let parsed: Value = serde_json::from_str(payload).ok()?;
    let code = parsed
        .pointer("/error/code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let message = parsed
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(sanitize_reason_value);
    Some((sanitize_reason_value(code), message))
}

pub(in crate::run::dispatch) fn start_not_ready_reason(
    raw: &str,
    allowed_codes: &[&str],
) -> Option<String> {
    let (code, message) = parse_herdr_api_error(raw)?;
    if !allowed_codes.iter().any(|allowed| *allowed == code) {
        return None;
    }
    let prefix = recovery::AGENT_START_NOT_READY_PREFIX;
    Some(message.map_or_else(
        || format!("{prefix}{code}; inspect session or configuration before relaunch"),
        |msg| format!("{prefix}{code}: {msg}; inspect session or configuration before relaunch"),
    ))
}

pub(in crate::run::dispatch) fn cleanup_ephemeral_for_parked_start(
    herdr_port: &dyn HerdrControlPort,
    prepared: &PreparedSession,
    reason: String,
) -> String {
    if let Some(workspace_id) = prepared.created_checkout() {
        match herdr_port.remove_worktree(workspace_id) {
            Ok(()) => reason,
            Err(cleanup) => format!(
                "{reason} (cleanup of {workspace_id} failed: {})",
                sanitize_reason_value(&cleanup)
            ),
        }
    } else if let Some(workspace_id) = prepared.opened_workspace() {
        match herdr_port.close_workspace(workspace_id) {
            Ok(()) => reason,
            Err(cleanup) => format!(
                "{reason} (closing workspace {workspace_id} failed: {})",
                sanitize_reason_value(&cleanup)
            ),
        }
    } else {
        reason
    }
}

fn ensure_agent_ready(
    herdr_port: &dyn HerdrControlPort,
    candidate: &Candidate,
    batch: &WakeupBatch,
    prepared: &PreparedSession,
    session: &Session,
    profile: Option<&ResolvedProfile>,
    options: StartAgentOptions<'_>,
) -> Result<StartAgentOutcome, RunError> {
    match start_agent(
        herdr_port,
        candidate,
        batch,
        session,
        profile,
        &prepared.live_agent_names,
        options,
    ) {
        Ok(StartAgentOutcome::Ready(session)) => Ok(StartAgentOutcome::Ready(session)),
        Ok(StartAgentOutcome::NotReady(reason)) => Ok(StartAgentOutcome::NotReady(
            cleanup_ephemeral_for_parked_start(herdr_port, prepared, reason),
        )),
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
        match ensure_agent_ready(
            ports.herdr,
            candidate,
            batch,
            prepared,
            &prepared.session,
            launch.profile.as_ref(),
            StartAgentOptions::default(),
        )? {
            StartAgentOutcome::Ready(session) => session,
            StartAgentOutcome::NotReady(reason) => {
                return Ok(VerifyStartOutcome::ParkForHuman(reason));
            }
        }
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
        Ok(scope::PreSubmitVerification::Proceed) => {}
        Ok(scope::PreSubmitVerification::Skip) => {
            cleanup_aborted_session(ports.herdr, prepared);
            return Ok(VerifyStartOutcome::Skipped);
        }
        Ok(scope::PreSubmitVerification::PrHeadChanged(live_head)) => {
            close_ephemeral_workspace(ports.herdr, prepared);
            return Ok(VerifyStartOutcome::PrHeadChanged(live_head));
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
            context_file: written_context,
            started_with_system_prompt_file: false,
            claude_session_id,
        }));
    }
    let fresh_claude_session_id = is_claude_entry_skill
        .then(|| entry_skill::generate_claude_session_id(&candidate.id, &session.terminal_id));
    let start_options = if is_claude_entry_skill {
        StartAgentOptions {
            session_id: fresh_claude_session_id.as_deref(),
            append_system_prompt_file: written_context.as_deref(),
        }
    } else {
        StartAgentOptions::default()
    };
    let session = match ensure_agent_ready(
        herdr_port,
        candidate,
        batch,
        prepared,
        &session,
        launch.profile.as_ref(),
        start_options,
    )? {
        StartAgentOutcome::Ready(session) => session,
        StartAgentOutcome::NotReady(reason) => return Ok(VerifyStartOutcome::ParkForHuman(reason)),
    };
    if let Some(session_id) = fresh_claude_session_id.as_ref() {
        state
            .planning_mut()
            .claude_sessions
            .insert(session.terminal_id.clone(), session_id.clone());
    }
    Ok(VerifyStartOutcome::Ready(StartedSession {
        session,
        context_file: written_context,
        started_with_system_prompt_file: is_claude_entry_skill,
        claude_session_id: fresh_claude_session_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::start_not_ready_reason;
    use agent_supervisor_domain::NonEmptyText;

    #[test]
    fn start_not_ready_reason_parses_sanitizes_and_rejects_unrelated_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let with_newlines = "herdr rejected operation: {\"error\":{\"code\":\"agent_prompt_stalled\",\"message\":\"stalled\\non dialog\"}}\n";
        let reason = start_not_ready_reason(with_newlines, &["agent_prompt_stalled"])
            .ok_or("expected stalled prompt reason")?;
        assert!(NonEmptyText::parse(reason.clone()).is_ok(), "{reason}");
        assert!(reason.contains("agent_prompt_stalled: stalled\\non dialog"));

        let without_message = r#"{"error":{"code":"timeout"}}"#;
        let timeout_reason =
            start_not_ready_reason(without_message, &["timeout"]).ok_or("expected timeout")?;
        assert!(
            timeout_reason
                .starts_with("agent start did not reach a ready prompt: timeout; inspect session"),
            "{timeout_reason}"
        );

        assert!(start_not_ready_reason("not json", &["timeout"]).is_none());
        assert!(start_not_ready_reason(r#"{"error":{"code":""}}"#, &["timeout"]).is_none());
        assert!(
            start_not_ready_reason(
                r#"herdr rejected operation: {"error":{"code":"agent_not_found","message":"missing"}}"#,
                &["agent_prompt_stalled", "agent_blocked"],
            )
            .is_none()
        );
        Ok(())
    }
}
