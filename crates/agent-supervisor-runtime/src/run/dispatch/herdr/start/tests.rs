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
        start_not_ready_reason(&err, &["agent_not_ready", "agent_blocked", "timeout"]).is_none()
    );

    let without_message = HerdrControlError::from_cli_error(
        "  herdr rejected operation: {\"error\":{\"code\":\"timeout\"}}  ".to_owned(),
    );
    let timeout_reason = start_not_ready_reason(&without_message, &["agent_not_ready", "timeout"])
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
    assert!(start_not_ready_reason(&blocked, &["agent_prompt_stalled", "agent_blocked"]).is_some());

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
                &[
                    "agent_not_ready",
                    "agent_prompt_stalled",
                    "agent_blocked",
                    "timeout"
                ],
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
        managed: true,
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
    assert!(parked_opened.contains("closing workspace w2 failed: remove failed\\nwith\\tcontrol"));
    Ok(())
}
