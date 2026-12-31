use std::path::PathBuf;

use agent_supervisor_config::{Harness, ResolvedProfile, ResolvedWorkflowConfig};
use agent_supervisor_domain::{CommitSha, Forge};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::herdr::{HerdrControlError, HerdrControlPort};
use agent_supervisor_store::store::{MachineState, RunLock};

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

pub(in crate::run::dispatch) fn start_not_ready_reason(
    err: &HerdrControlError,
    allowed_codes: &[&str],
) -> Option<String> {
    let (code, message) = match err {
        HerdrControlError::Api { code, message, .. } => (code.as_str(), message.as_deref()),
        HerdrControlError::CommandFailed { .. }
        | HerdrControlError::InvalidResponse { .. }
        | HerdrControlError::UnconfirmedOperation { .. } => return None,
    };
    let sanitized_code = sanitize_reason_value(code);
    if !allowed_codes
        .iter()
        .any(|allowed| *allowed == sanitized_code)
    {
        return None;
    }
    let sanitized_message = message.map(sanitize_reason_value);
    let prefix = recovery::AGENT_START_NOT_READY_PREFIX;
    Some(sanitized_message.map_or_else(
        || format!("{prefix}{sanitized_code}; inspect session or configuration before relaunch"),
        |msg| {
            format!(
                "{prefix}{sanitized_code}: {msg}; inspect session or configuration before relaunch"
            )
        },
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
                sanitize_reason_value(&cleanup.to_string())
            ),
        }
    } else if let Some(workspace_id) = prepared.opened_workspace() {
        match herdr_port.close_workspace(workspace_id) {
            Ok(()) => reason,
            Err(cleanup) => format!(
                "{reason} (closing workspace {workspace_id} failed: {})",
                sanitize_reason_value(&cleanup.to_string())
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
    use std::path::Path;

    use agent_supervisor_domain::{HerdrId, NonEmptyText};
    use agent_supervisor_process::herdr::{
        AgentStartRequest, DispatchSnapshot, HerdrControlError, HerdrControlPort, PreparedWorktree,
        WorktreeCreateOutcome, WorktreeTarget,
    };

    use super::{cleanup_ephemeral_for_parked_start, start_not_ready_reason};
    use crate::run::dispatch::{Session, herdr::prepare::PreparedSession};

    struct CleanupErrorHerdr(HerdrControlError);

    impl HerdrControlPort for CleanupErrorHerdr {
        fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError> {
            Err(self.0.clone())
        }
        fn create_worktree(
            &self,
            _cwd: &Path,
            _branch: &str,
            _label: &str,
            _base: Option<&str>,
        ) -> Result<WorktreeCreateOutcome, HerdrControlError> {
            Err(self.0.clone())
        }
        fn open_worktree(
            &self,
            _cwd: &Path,
            _target: WorktreeTarget<'_>,
            _label: &str,
        ) -> Result<PreparedWorktree, HerdrControlError> {
            Err(self.0.clone())
        }
        fn remove_worktree(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
            Err(self.0.clone())
        }
        fn close_workspace(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
            Err(self.0.clone())
        }
        fn start_agent(&self, _request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn prompt_agent(&self, _pane_id: &str, _prompt: &str) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn send_keys(&self, _pane_id: &str, _keys: &[&str]) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn focus_pane(&self, _pane_id: &str) -> Result<(), HerdrControlError> {
            Ok(())
        }
    }

    #[test]
    fn start_not_ready_reason_parses_sanitizes_and_enforces_allowlists()
    -> Result<(), Box<dyn std::error::Error>> {
        let with_ws_and_newlines = "  herdr rejected operation: {\"error\":{\"code\":\"agent_prompt_stalled\",\"message\":\"stalled\\non\\tdialog\"}}\n";
        let err = HerdrControlError::from_cli_error(with_ws_and_newlines.to_owned());
        assert_eq!(err.to_string(), with_ws_and_newlines);
        let reason = start_not_ready_reason(&err, &["agent_prompt_stalled", "agent_blocked"])
            .ok_or("expected stalled prompt reason")?;
        assert!(NonEmptyText::parse(reason.clone()).is_ok(), "{reason}");
        assert!(reason.contains("agent_prompt_stalled: stalled\\non\\tdialog"));
        assert!(
            start_not_ready_reason(&err, &["agent_not_ready", "agent_blocked", "timeout"])
                .is_none()
        );

        let without_message = HerdrControlError::from_cli_error(
            "  herdr rejected operation: {\"error\":{\"code\":\"timeout\"}}  ".to_owned(),
        );
        let timeout_reason =
            start_not_ready_reason(&without_message, &["agent_not_ready", "timeout"])
                .ok_or("expected timeout")?;
        assert!(
            timeout_reason
                .starts_with("agent start did not reach a ready prompt: timeout; inspect session"),
            "{timeout_reason}"
        );
        assert!(
            start_not_ready_reason(&without_message, &["agent_prompt_stalled", "agent_blocked"])
                .is_none()
        );

        let blocked = HerdrControlError::from_cli_error(
            r#"{"error":{"code":"agent_blocked","message":"waiting"}}"#.to_owned(),
        );
        assert!(start_not_ready_reason(&blocked, &["agent_not_ready", "agent_blocked"]).is_some());
        assert!(
            start_not_ready_reason(&blocked, &["agent_prompt_stalled", "agent_blocked"]).is_some()
        );

        let raw_control_code = HerdrControlError::Api {
            code: "time\nout".to_owned(),
            message: Some("bad\r\nmsg".to_owned()),
            raw: "raw\ncontrol".to_owned(),
        };
        assert_eq!(raw_control_code.to_string(), "raw\ncontrol");
        let sanitized = start_not_ready_reason(&raw_control_code, &["time\\nout"])
            .ok_or("expected sanitized code match")?;
        assert!(
            NonEmptyText::parse(sanitized.clone()).is_ok(),
            "{sanitized}"
        );
        assert!(sanitized.contains("time\\nout: bad\\r\\nmsg"));

        for rejected in [
            HerdrControlError::from_cli_error("not json".to_owned()),
            HerdrControlError::from_cli_error(r#"{"error":{"code":""}}"#.to_owned()),
            HerdrControlError::from_cli_error(
                r#"herdr rejected operation: {"error":{"code":"agent_not_found","message":"missing"}}"#
                    .to_owned(),
            ),
            HerdrControlError::InvalidResponse {
                detail: "missing Herdr snapshot".to_owned(),
            },
            HerdrControlError::UnconfirmedOperation {
                operation: "workspace close",
            },
        ] {
            assert!(
                start_not_ready_reason(
                    &rejected,
                    &["agent_not_ready", "agent_prompt_stalled", "agent_blocked", "timeout"],
                )
                .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn cleanup_ephemeral_for_parked_start_sanitizes_cleanup_error_while_display_stays_raw()
    -> Result<(), Box<dyn std::error::Error>> {
        let cleanup_raw = "remove failed\nwith\tcontrol".to_owned();
        let cleanup_err = HerdrControlError::CommandFailed {
            detail: cleanup_raw.clone(),
        };
        assert_eq!(cleanup_err.to_string(), cleanup_raw);
        let herdr = CleanupErrorHerdr(cleanup_err);
        let session = Session {
            terminal_id: "term-1".to_owned(),
            pane_id: "w1:p1".to_owned(),
            agent: None,
            status: "idle".to_owned(),
            state_change_seq: 0,
            completion_seq: None,
        };
        let created = PreparedSession::for_test_created(session.clone(), HerdrId::parse("w1")?);
        let parked_created = cleanup_ephemeral_for_parked_start(
            &herdr,
            &created,
            "agent start did not reach a ready prompt: timeout".to_owned(),
        );
        assert!(
            NonEmptyText::parse(parked_created.clone()).is_ok(),
            "{parked_created}"
        );
        assert!(parked_created.contains("cleanup of w1 failed: remove failed\\nwith\\tcontrol"));

        let opened = PreparedSession::for_test_opened(session, HerdrId::parse("w2")?);
        let parked_opened = cleanup_ephemeral_for_parked_start(
            &herdr,
            &opened,
            "agent start did not reach a ready prompt: timeout".to_owned(),
        );
        assert!(
            NonEmptyText::parse(parked_opened.clone()).is_ok(),
            "{parked_opened}"
        );
        assert!(
            parked_opened.contains("closing workspace w2 failed: remove failed\\nwith\\tcontrol")
        );
        Ok(())
    }
}
