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

#[test]
fn workspace_summary_reads_optional_repo_root() -> Result<(), Box<dyn std::error::Error>> {
    let raw = include_str!("../../../../../tests/fixtures/herdr/snapshot_mixed_statuses.json");
    let summaries = workspace_summaries(raw)?;
    let linked = summaries
        .iter()
        .find(|workspace| workspace.id.as_str() == "w2")
        .ok_or("linked workspace")?;
    assert_eq!(
        linked
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.repo_root.as_deref()),
        Some(std::path::Path::new("/tmp/example/repo-beta"))
    );
    let mut without_root: Value = serde_json::from_str(raw)?;
    if let Some(worktree) = without_root
        .pointer_mut("/result/snapshot/workspaces/1/worktree")
        .and_then(Value::as_object_mut)
    {
        worktree.remove("repo_root");
    }
    let summaries = workspace_summaries(&without_root.to_string())?;
    let linked = summaries
        .iter()
        .find(|workspace| workspace.id.as_str() == "w2")
        .ok_or("linked workspace")?;
    assert_eq!(
        linked
            .worktree
            .as_ref()
            .and_then(|worktree| worktree.repo_root.as_deref()),
        None
    );
    Ok(())
}

struct StubJsonRunner {
    response: Value,
    calls: std::cell::RefCell<Vec<(String, Vec<String>)>>,
}

impl crate::command::JsonCommandRunner for StubJsonRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        Ok(self.response.clone())
    }
}

#[test]
fn herdr_cli_adapter_close_workspace_runs_exact_command_and_checks_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let id = HerdrId::parse("w266")?;
    let ok_runner = StubJsonRunner {
        response: json!({"id": "cli:workspace:close", "result": {"type": "ok"}}),
        calls: std::cell::RefCell::new(Vec::new()),
    };
    HerdrCliAdapter {
        commands: &ok_runner,
    }
    .close_workspace(&id)?;
    assert_eq!(
        ok_runner.calls.borrow().as_slice(),
        &[(
            "herdr".to_owned(),
            vec![
                "workspace".to_owned(),
                "close".to_owned(),
                "w266".to_owned()
            ]
        )]
    );

    let unconfirmed = StubJsonRunner {
        response: json!({"id": "cli:workspace:close", "result": Value::Null}),
        calls: std::cell::RefCell::new(Vec::new()),
    };
    assert!(
        HerdrCliAdapter {
            commands: &unconfirmed
        }
        .close_workspace(&id)
        .is_err()
    );
    Ok(())
}

#[test]
fn herdr_cli_adapter_snapshot_parses_live_agent_names() -> Result<(), Box<dyn std::error::Error>> {
    let runner = StubJsonRunner {
        response: json!({
            "result": {
                "snapshot": {
                    "workspaces": [],
                    "panes": [],
                    "agents": [
                        {
                            "name": "issue-42",
                            "terminal_id": "term-1",
                            "pane_id": "w1:p1",
                            "agent": "codex",
                            "agent_status": "working",
                            "state_change_seq": 3
                        },
                        {
                            "name": null,
                            "terminal_id": "term-2",
                            "pane_id": "w2:p1",
                            "agent": "claude",
                            "agent_status": "idle",
                            "state_change_seq": 1
                        },
                        {
                            "name": "",
                            "terminal_id": "term-3",
                            "pane_id": "w3:p1",
                            "agent": "codex",
                            "agent_status": "done",
                            "state_change_seq": 2
                        },
                        {
                            "terminal_id": "term-4",
                            "pane_id": "w4:p1",
                            "agent": "agy",
                            "agent_status": "idle",
                            "state_change_seq": 4
                        }
                    ]
                }
            }
        }),
        calls: std::cell::RefCell::new(Vec::new()),
    };
    let snapshot = HerdrCliAdapter { commands: &runner }.snapshot()?;
    assert_eq!(snapshot.agents.len(), 4);
    assert_eq!(
        snapshot.session("term-1").and_then(|session| session.name),
        Some("issue-42".to_owned())
    );
    assert_eq!(
        snapshot.session("term-2").and_then(|session| session.name),
        None
    );
    assert_eq!(
        snapshot.session("term-3").and_then(|session| session.name),
        None
    );
    assert_eq!(
        snapshot.session("term-4").and_then(|session| session.name),
        None
    );
    assert_eq!(
        snapshot.live_agent_names().collect::<Vec<_>>(),
        vec!["issue-42"]
    );
    Ok(())
}
