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
    let err = HerdrCliAdapter {
        commands: &unconfirmed,
    }
    .close_workspace(&id)
    .err()
    .ok_or("expected unconfirmed workspace close error")?;
    assert_eq!(
        err,
        HerdrControlError::UnconfirmedOperation {
            operation: "workspace close"
        }
    );
    assert_eq!(err.to_string(), "workspace close was not confirmed");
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

struct ResultJsonRunner {
    result: Result<Value, String>,
}

impl crate::command::JsonCommandRunner for ResultJsonRunner {
    fn run(&self, _program: &str, _args: &[String]) -> Result<Value, String> {
        self.result.clone()
    }
}

#[test]
fn herdr_control_error_classifies_json_prefix_whitespace_and_non_json_fallback() {
    let prefixed_ws = "  herdr rejected operation: {\"error\":{\"code\":\"agent_name_taken\",\"message\":\"agent name 'issue-42' is already in use\"},\"id\":\"cli:agent:start\"}  ";
    let err = HerdrControlError::from_cli_error(prefixed_ws.to_owned());
    assert_eq!(
        err,
        HerdrControlError::Api {
            code: HERDR_AGENT_NAME_TAKEN_CODE.to_owned(),
            message: Some("agent name 'issue-42' is already in use".to_owned()),
            raw: prefixed_ws.to_owned(),
        }
    );
    assert!(err.is_agent_name_taken());
    assert_eq!(err.to_string(), prefixed_ws);

    let bare_json = r#"{"error":{"code":"agent_name_taken","message":"duplicate"}}"#;
    let err = HerdrControlError::from_cli_error(bare_json.to_owned());
    assert!(err.is_agent_name_taken());
    assert_eq!(err.to_string(), bare_json);

    let other_code_with_text = r#"herdr rejected operation: {"error":{"code":"internal_error","message":"agent_name_taken in text"},"id":"cli:agent:start"}"#;
    let err = HerdrControlError::from_cli_error(other_code_with_text.to_owned());
    assert_eq!(
        err,
        HerdrControlError::Api {
            code: "internal_error".to_owned(),
            message: Some("agent_name_taken in text".to_owned()),
            raw: other_code_with_text.to_owned(),
        }
    );
    assert!(!err.is_agent_name_taken());

    for valid_json_without_code in [
        "  herdr rejected operation: {\"error\":{\"message\":\"agent_name_taken\"}}",
        r#"{"error":{"code":""}}"#,
        r#"{"error":{"code":"   "}}"#,
        r#"{"error":{"code":"","message":"agent_name_taken"}}"#,
    ] {
        let err = HerdrControlError::from_cli_error(valid_json_without_code.to_owned());
        assert_eq!(
            err,
            HerdrControlError::CommandFailed {
                detail: valid_json_without_code.to_owned(),
            },
            "input={valid_json_without_code:?}"
        );
        assert!(
            !err.is_agent_name_taken(),
            "input={valid_json_without_code:?}"
        );
        assert_eq!(err.to_string(), valid_json_without_code);
    }

    for non_json_taken in [
        "agent_name_taken: issue-42 already exists",
        "  herdr rejected operation: agent_name_taken: issue-42 already exists  ",
    ] {
        let err = HerdrControlError::from_cli_error(non_json_taken.to_owned());
        assert_eq!(
            err,
            HerdrControlError::Api {
                code: HERDR_AGENT_NAME_TAKEN_CODE.to_owned(),
                message: None,
                raw: non_json_taken.to_owned(),
            },
            "input={non_json_taken:?}"
        );
        assert!(err.is_agent_name_taken(), "input={non_json_taken:?}");
        assert_eq!(err.to_string(), non_json_taken);
    }

    for failed in [
        "start rejected",
        "{not valid json",
        "  herdr rejected operation: {truncated",
    ] {
        let err = HerdrControlError::from_cli_error(failed.to_owned());
        assert_eq!(
            err,
            HerdrControlError::CommandFailed {
                detail: failed.to_owned(),
            },
            "input={failed:?}"
        );
        assert!(!err.is_agent_name_taken(), "input={failed:?}");
        assert_eq!(err.to_string(), failed);
    }
}

#[test]
fn herdr_cli_adapter_returns_typed_invalid_response_errors()
-> Result<(), Box<dyn std::error::Error>> {
    let cwd = Path::new("/tmp/acme-corp/service");

    let missing_snapshot = ResultJsonRunner {
        result: Ok(json!({ "result": {} })),
    };
    let err = HerdrCliAdapter {
        commands: &missing_snapshot,
    }
    .snapshot()
    .err()
    .ok_or("expected missing snapshot error")?;
    assert_eq!(
        err,
        HerdrControlError::InvalidResponse {
            detail: "missing Herdr snapshot".to_owned(),
        }
    );
    assert_eq!(err.to_string(), "missing Herdr snapshot");

    let incomplete_snapshot = ResultJsonRunner {
        result: Ok(json!({ "result": { "snapshot": { "workspaces": [] } } })),
    };
    let err = HerdrCliAdapter {
        commands: &incomplete_snapshot,
    }
    .snapshot()
    .err()
    .ok_or("expected incomplete snapshot error")?;
    assert_eq!(
        err,
        HerdrControlError::InvalidResponse {
            detail: "incomplete Herdr snapshot".to_owned(),
        }
    );
    assert_eq!(err.to_string(), "incomplete Herdr snapshot");

    let wrong_worktree_type = ResultJsonRunner {
        result: Ok(json!({ "result": { "type": "other" } })),
    };
    let err = HerdrCliAdapter {
        commands: &wrong_worktree_type,
    }
    .create_worktree(cwd, "issue-1", "#1", None)
    .err()
    .ok_or("expected invalid worktree confirmation")?;
    assert_eq!(
        err,
        HerdrControlError::InvalidResponse {
            detail: "missing confirmation of a new Herdr workspace".to_owned(),
        }
    );
    assert_eq!(
        err.to_string(),
        "missing confirmation of a new Herdr workspace"
    );

    let invalid_workspace_id = ResultJsonRunner {
        result: Ok(json!({
            "result": {
                "type": "worktree_opened",
                "workspace": { "workspace_id": "-bad" }
            }
        })),
    };
    let err = HerdrCliAdapter {
        commands: &invalid_workspace_id,
    }
    .open_worktree(cwd, WorktreeTarget::Branch("issue-1"), "#1")
    .err()
    .ok_or("expected invalid workspace id")?;
    assert_eq!(
        err,
        HerdrControlError::InvalidResponse {
            detail: "missing or invalid created workspace ID".to_owned(),
        }
    );
    assert_eq!(err.to_string(), "missing or invalid created workspace ID");
    Ok(())
}

#[test]
fn herdr_cli_adapter_returns_unconfirmed_remove_and_worktree_create_outcomes()
-> Result<(), Box<dyn std::error::Error>> {
    let cwd = Path::new("/tmp/acme-corp/service");
    let id = HerdrId::parse("w266")?;

    let unconfirmed_remove = ResultJsonRunner {
        result: Ok(json!({
            "result": {
                "type": "worktree_removed",
                "workspace_id": "w999"
            }
        })),
    };
    let err = HerdrCliAdapter {
        commands: &unconfirmed_remove,
    }
    .remove_worktree(&id)
    .err()
    .ok_or("expected unconfirmed worktree removal")?;
    assert_eq!(
        err,
        HerdrControlError::UnconfirmedOperation {
            operation: "worktree removal",
        }
    );
    assert_eq!(err.to_string(), "worktree removal was not confirmed");

    let collision_raw =
        "worktree_create_failed: fatal: '/tmp/wt/issue-1' already exists".to_owned();
    let collision_runner = ResultJsonRunner {
        result: Err(collision_raw.clone()),
    };
    let outcome = HerdrCliAdapter {
        commands: &collision_runner,
    }
    .create_worktree(cwd, "issue-1", "#1", None)?;
    assert_eq!(
        outcome,
        WorktreeCreateOutcome::AlreadyExists {
            checkout_path: Some(PathBuf::from("/tmp/wt/issue-1")),
            failure: collision_raw,
        }
    );

    let non_collision_raw =
        r#"herdr rejected operation: {"error":{"code":"timeout","message":"timed out"}}"#
            .to_owned();
    let non_collision_runner = ResultJsonRunner {
        result: Err(non_collision_raw.clone()),
    };
    let err = HerdrCliAdapter {
        commands: &non_collision_runner,
    }
    .create_worktree(cwd, "issue-1", "#1", None)
    .err()
    .ok_or("expected typed create error")?;
    assert_eq!(
        err,
        HerdrControlError::Api {
            code: "timeout".to_owned(),
            message: Some("timed out".to_owned()),
            raw: non_collision_raw,
        }
    );

    let boxed: Box<dyn std::error::Error> = Box::new(err);
    assert!(boxed.to_string().contains("timeout"));
    Ok(())
}
