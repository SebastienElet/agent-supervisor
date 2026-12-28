use agent_supervisor_domain::AgentStatus;
use serde_json::json;

use super::*;
use crate::command::CommandOutput;

#[test]
fn workspace_close_accepts_herdr_success_with_exact_arguments()
-> Result<(), Box<dyn std::error::Error>> {
    let id = HerdrId::parse("w266")?;
    SystemHerdrWorkspaceAdapter::close_workspace_with(&id, |command| {
        assert_eq!(command.get_program(), "herdr");
        assert!(command.get_args().eq(["workspace", "close", "w266"]));
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: json!({"id": "cli:workspace:close", "result": {"type": "ok"}}).to_string(),
            stderr: String::new(),
        })
    })?;
    Ok(())
}

#[test]
fn workspace_summary_reads_live_name_from_agent_snapshot() -> Result<(), Box<dyn std::error::Error>>
{
    let mut raw: Value = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/herdr/snapshot_no_agents.json"
    ))?;
    let snapshot = raw.pointer_mut("/result/snapshot").ok_or("snapshot")?;
    *snapshot
        .pointer_mut("/panes/0/agent_status")
        .ok_or("pane status")? = json!("done");
    let agents = snapshot.get_mut("agents").ok_or("agents")?;
    *agents = json!([{
        "name": "work-bot-example",
        "agent": "codex",
        "agent_status": "done",
        "workspace_id": "w1",
        "tab_id": "w1:t1",
        "pane_id": "w1:p1",
        "terminal_id": "term_shell_1",
        "revision": 1,
        "completion_seq": 7,
        "focused": true
    }]);
    let summaries = workspace_summaries(&raw.to_string())?;
    let workspace = summaries.first().ok_or("workspace summary")?;
    assert_eq!(workspace.agent_name.as_deref(), Some("work-bot-example"));
    assert_eq!(workspace.label.as_deref(), Some("shell-only"));
    assert_eq!(
        workspace.pane_id.as_ref().map(HerdrId::as_str),
        Some("w1:p1")
    );
    assert_eq!(workspace.agent_status, AgentStatus::Done);
    assert_eq!(workspace.completion_seq, Some(7));
    Ok(())
}
