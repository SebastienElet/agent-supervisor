use std::{
    cell::RefCell,
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use agent_supervisor_domain::{AgentStatus, HerdrId, HerdrRuntime, TicketKey};
use agent_supervisor_process::{
    command::{JsonCommandRunner, TextCommandRunner},
    herdr::{
        AgentStartRequest, AgentStartResult, CompositeHerdrSnapshotReader, HerdrControlError,
        HerdrControlPort, HerdrCoreControlAdapter, HerdrCoreSnapshotReader,
        HerdrCoreWorkspaceAdapter, HerdrSnapshotReader, HerdrSource, HerdrWorkspacePort,
        WorktreeCreateOutcome, build_core_agent_argv, resolve_worktree_checkout_path,
    },
};
use serde_json::{Value, json};

use super::support::{MIXED_FIXTURE, TempDir, TestResult, write_executable};

struct ScriptedRunner {
    json_replies: RefCell<VecDeque<Result<Value, String>>>,
    text_replies: RefCell<VecDeque<Result<String, String>>>,
    calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl ScriptedRunner {
    fn new(
        json_replies: Vec<Result<Value, String>>,
        text_replies: Vec<Result<String, String>>,
    ) -> Self {
        Self {
            json_replies: RefCell::new(VecDeque::from(json_replies)),
            text_replies: RefCell::new(VecDeque::from(text_replies)),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.borrow().clone()
    }
}

impl JsonCommandRunner for ScriptedRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        self.json_replies
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(format!("unexpected json call: {program} {args:?}")))
    }
}

impl TextCommandRunner for ScriptedRunner {
    fn run_text(&self, program: &str, args: &[String]) -> Result<String, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        self.text_replies
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err(format!("unexpected text call: {program} {args:?}")))
    }
}

fn init_git_repo(dir: &Path, remote: &str, branch: &str) -> TestResult {
    for args in [
        vec!["init", "-b", branch],
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.com"],
        vec!["remote", "add", "origin", remote],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .status()?;
        assert!(status.success(), "git {args:?} failed");
    }
    Ok(())
}

fn write_fake_hc_connect(
    dir: &Path,
    name: &str,
    list_result: &Value,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let rpc_reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": list_result,
    })
    .to_string()
    .replace('\'', "'\\''");
    write_executable(
        dir,
        name,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"read\" ]; then printf 'recent core output'; exit 0; fi\nif [ \"$1\" = \"connect\" ]; then IFS= read -r req || exit 1; case \"$req\" in *'\"method\":\"terminal.list\"'*) printf '%s\\n' '{rpc_reply}'; IFS= read -r _rest || true; exit 0 ;; *) exit 2 ;; esac; fi\nexit 3\n"
        ),
    )
}

#[test]
fn core_argv_enforces_codex_no_daemon_and_preserves_flags() -> TestResult {
    let settings = PathBuf::from("/tmp/claude-settings.json");
    let prompt_file = PathBuf::from("/tmp/context.md");
    let claude = build_core_agent_argv(&AgentStartRequest {
        name: "work",
        kind: "claude",
        pane_id: "hc:pending:pane:1",
        model: Some("claude-sonnet-4-6"),
        settings: Some(&settings),
        session_id: Some("11111111-2222-4333-8444-555555555555"),
        append_system_prompt_file: Some(&prompt_file),
    })?;
    assert_eq!(
        claude,
        vec![
            "claude",
            "--model",
            "claude-sonnet-4-6",
            "--settings",
            "/tmp/claude-settings.json",
            "--session-id",
            "11111111-2222-4333-8444-555555555555",
            "--append-system-prompt-file",
            "/tmp/context.md",
        ]
    );

    let codex = build_core_agent_argv(&AgentStartRequest {
        name: "work",
        kind: "codex",
        pane_id: "hc:pending:pane:1",
        model: Some("gpt-5.4"),
        settings: None,
        session_id: None,
        append_system_prompt_file: None,
    })?;
    assert_eq!(codex, vec!["codex", "--no-daemon", "--model", "gpt-5.4"]);
    assert_eq!(
        codex
            .iter()
            .filter(|arg| arg.as_str() == "--no-daemon")
            .count(),
        1
    );

    let agy = build_core_agent_argv(&AgentStartRequest {
        name: "work",
        kind: "agy",
        pane_id: "hc:pending:pane:1",
        model: Some("gemini-4-neon-high"),
        settings: None,
        session_id: None,
        append_system_prompt_file: None,
    })?;
    assert_eq!(agy, vec!["agy", "--model", "gemini-4-neon-high"]);

    let cursor = build_core_agent_argv(&AgentStartRequest {
        name: "work",
        kind: "cursor",
        pane_id: "hc:pending:pane:1",
        model: None,
        settings: None,
        session_id: None,
        append_system_prompt_file: None,
    })?;
    assert_eq!(cursor, vec!["cursor-agent"]);
    for non_codex in [&claude, &agy, &cursor] {
        assert!(!non_codex.iter().any(|arg| arg == "--no-daemon"));
    }

    let checkout = resolve_worktree_checkout_path(
        Some(Path::new("/tmp/worktrees")),
        Path::new("/Users/dev/Code/agent-supervisor"),
        "feat/issue-476",
    )?;
    assert_eq!(
        checkout,
        PathBuf::from("/tmp/worktrees/agent-supervisor/feat-issue-476")
    );
    assert!(
        resolve_worktree_checkout_path(
            Some(Path::new("relative/worktrees")),
            Path::new("/Users/dev/Code/agent-supervisor"),
            "issue-476"
        )
        .is_err()
    );
    Ok(())
}

fn reader_fixture_payloads(wt_active: &Path, wt_nostatus: &Path) -> (Value, Value) {
    let hc_json = json!({
        "terminals": [
            {
                "address": "t1",
                "name": null,
                "argv": ["codex", "--no-daemon"],
                "cwd": wt_active.to_string_lossy(),
                "labels": {
                    "herdr.space": "sp1",
                    "herdr.tab": "tb1",
                    "agent-supervisor.managed": "1",
                    "agent-supervisor.harness": "codex"
                },
                "state": "live",
                "status": { "state": "done", "app": "codex" },
                "status_ms": 1_700_000_005_000_u64,
                "reported": true,
                "turn": 1
            },
            {
                "address": "t2",
                "name": null,
                "argv": ["claude"],
                "cwd": wt_nostatus.to_string_lossy(),
                "labels": {
                    "herdr.space": "sp2",
                    "herdr.tab": "tb2",
                    "agent-supervisor.managed": "1",
                    "agent-supervisor.harness": "claude"
                },
                "state": "live",
                "status": null,
                "status_ms": null,
                "reported": false,
                "turn": 0
            },
            {
                "address": "vps/t9",
                "argv": ["claude"],
                "cwd": "/srv/app",
                "labels": { "herdr.space": "sp9", "agent-supervisor.managed": "1" },
                "state": "live",
                "status": { "state": "working" },
                "reported": true,
                "turn": 0
            },
            {
                "address": "t3",
                "argv": ["claude"],
                "cwd": wt_active.to_string_lossy(),
                "labels": {},
                "parent": "t1",
                "state": "live",
                "status": { "state": "working" },
                "reported": true,
                "turn": 0
            }
        ],
        "hidden_finished": 0,
        "machines": []
    });
    let app_json = json!({
        "spaces": [
            {
                "id": "sp1",
                "name": "agent-supervisor#476",
                "folder": wt_active.to_string_lossy(),
                "machine": null,
                "active": false,
                "tabs": [{ "id": "tb1", "active": true, "terminals": [{ "terminal": "t1", "pane": "p1" }] }]
            },
            {
                "id": "sp2",
                "name": "agent-supervisor#477",
                "folder": wt_nostatus.to_string_lossy(),
                "machine": null,
                "active": true,
                "tabs": [{ "id": "tb2", "active": true, "terminals": [{ "terminal": "t2", "pane": "p2" }] }]
            }
        ],
        "recent": []
    });
    (hc_json, app_json)
}

#[test]
fn core_reader_uses_hc_connect_filters_remote_and_degrades_missing_tui() -> TestResult {
    let temp = TempDir::new("core-reader")?;
    let wt_active = temp.path().join("wt-active");
    let wt_nostatus = temp.path().join("wt-nostatus");
    std::fs::create_dir_all(&wt_active)?;
    std::fs::create_dir_all(&wt_nostatus)?;
    init_git_repo(
        &wt_active,
        "git@github.com:SebastienElet/agent-supervisor.git",
        "issue-476-herdr-core-app",
    )?;
    init_git_repo(
        &wt_nostatus,
        "git@github.com:SebastienElet/agent-supervisor.git",
        "issue-477-missing-status",
    )?;

    let (hc_json, app_json) = reader_fixture_payloads(&wt_active, &wt_nostatus);
    let hc_bin = write_fake_hc_connect(temp.path(), "fake-hc", &hc_json)?;
    let app_bin = write_executable(
        temp.path(),
        "fake-app",
        &format!(
            "#!/bin/sh\nprintf '%s' '{}'\n",
            app_json.to_string().replace('\'', "'\\''")
        ),
    )?;

    let reader = HerdrCoreSnapshotReader::with_programs(&hc_bin, &app_bin);
    let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;

    assert_eq!(snapshot.agents().len(), 2);
    let done_agent = snapshot
        .agent_by_terminal(&HerdrId::core_terminal("t1")?)
        .ok_or("expected t1")?;
    assert_eq!(done_agent.status(), AgentStatus::Done);
    assert_eq!(done_agent.completion_seq(), Some(1));
    assert_eq!(
        done_agent.issue_key().map(TicketKey::as_str),
        Some("SebastienElet/agent-supervisor#476")
    );
    assert_eq!(
        reader.read_recent_agent_output(done_agent).as_deref(),
        Some("recent core output")
    );

    let nostatus_agent = snapshot
        .agent_by_terminal(&HerdrId::core_terminal("t2")?)
        .ok_or("expected t2")?;
    assert_eq!(nostatus_agent.status(), AgentStatus::Unknown);
    assert_eq!(nostatus_agent.completion_seq(), None);
    assert!(worktrees.iter().any(|wt| {
        wt.workspace_id
            == HerdrId::core_space("sp2").unwrap_or_else(|_| done_agent.workspace_id().clone())
    }));

    let tui_ok = write_executable(
        temp.path(),
        "fake-tui-ok",
        &format!(
            "#!/bin/sh\nprintf '%s' '{}'\n",
            MIXED_FIXTURE.replace('\'', "'\\''")
        ),
    )?;
    let merged = CompositeHerdrSnapshotReader::new(
        Some(HerdrSnapshotReader::with_program(&tui_ok)),
        Some(reader.clone()),
    )
    .read_snapshot()?;
    assert!(
        merged
            .agent_by_terminal(&HerdrId::core_terminal("t1")?)
            .is_some()
    );
    assert!(
        merged
            .agent_by_terminal(&HerdrId::parse("term_0001")?)
            .is_some()
    );
    assert!(merged.unavailable_runtimes().is_empty());

    let tui_down = write_executable(temp.path(), "fake-tui-down", "#!/bin/sh\nexit 1\n")?;
    let degraded = CompositeHerdrSnapshotReader::new(
        Some(HerdrSnapshotReader::with_program(&tui_down)),
        Some(reader),
    )
    .read_snapshot()?;
    assert!(
        degraded
            .agent_by_terminal(&HerdrId::core_terminal("t1")?)
            .is_some()
    );
    assert!(degraded.is_runtime_unavailable(HerdrRuntime::Tui));
    assert!(!degraded.is_runtime_unavailable(HerdrRuntime::Core));
    Ok(())
}

#[test]
fn core_control_uses_compact_ls_plus_local_get_and_filters_remote_before_get() -> TestResult {
    let runner = ScriptedRunner::new(
        vec![
            Ok(json!({
                "hidden_finished": 0,
                "terminals": [
                    { "address": "vps/t9", "agent": "claude", "cwd": "/srv/app", "state": "live", "status": "working", "turn": 0, "where": "vps" },
                    { "address": "t5", "agent": "codex", "cwd": "/tmp/wt-5", "state": "live", "status": "working", "turn": 1 }
                ]
            })),
            Ok(json!({
                "address": "t5",
                "argv": ["codex", "--no-daemon"],
                "cwd": "/tmp/wt-5",
                "labels": {
                    "herdr.space": "sp5",
                    "herdr.tab": "tb5",
                    "agent-supervisor.managed": "1",
                    "agent-supervisor.harness": "codex"
                },
                "state": "live",
                "status": { "state": "working", "app": "codex" },
                "status_ms": 1_700_000_005_000_u64,
                "reported": true,
                "turn": 1
            })),
            Ok(json!({
                "spaces": [{
                    "id": "sp5",
                    "name": "repo#5",
                    "folder": "/tmp/wt-5",
                    "machine": null,
                    "active": false,
                    "tabs": [{ "id": "tb5", "active": true, "terminals": [{ "terminal": "t5", "pane": "p5" }] }]
                }]
            })),
        ],
        vec![],
    );
    let adapter = HerdrCoreControlAdapter::new(&runner);
    let snapshot = adapter.snapshot()?;
    assert_eq!(snapshot.agents.len(), 1);
    assert_eq!(
        snapshot.agents.first().map(|a| a.terminal_id.as_str()),
        Some("hc:t5")
    );
    assert_eq!(
        snapshot.agents.first().map(|a| a.status.as_str()),
        Some("working")
    );
    let calls = runner.calls();
    assert!(calls.iter().all(|(prog, args)| {
        !(prog == "hc"
            && args.first().map(String::as_str) == Some("get")
            && args.iter().any(|a| a.contains('/')))
    }));
    Ok(())
}

#[test]
fn core_control_enforces_preflight_no_focus_theft_delayed_start_and_safe_close() -> TestResult {
    let missing_runner = ScriptedRunner::new(
        vec![Err("hc execution failed: not found".to_owned())],
        vec![],
    );
    let missing_core = HerdrCoreControlAdapter::new(&missing_runner)
        .with_worktrees_root(PathBuf::from("/tmp/worktrees"));
    let err = missing_core
        .create_worktree(
            Path::new("/tmp/repo"),
            "issue-476",
            "agent-supervisor#476",
            None,
        )
        .err()
        .ok_or("expected missing runtime error")?;
    assert!(err.to_string().contains("hc execution failed"));
    assert_eq!(missing_runner.calls().len(), 1);

    let delayed_runner = ScriptedRunner::new(
        vec![
            Ok(json!({"version": "0.1.23", "live": 0})),
            Ok(json!({"space": "sp0"})),
            Ok(json!({"space": "sp42", "tab": "tb42", "terminal": "t42"})),
            Ok(json!({"address": "t42"})),
            Ok(
                json!({"spaces": [{"id": "sp42", "name": "agent-supervisor#476", "folder": "/tmp/worktrees/repo/issue-476", "machine": null, "active": false, "tabs": [{"id": "tb42", "active": true, "terminals": [{"terminal": "t42", "pane": "p42"}]}]}]}),
            ),
            Ok(
                json!({"terminal": "t42", "ended": false, "reason": "timeout", "status": null, "turn": 0, "children": []}),
            ),
            Ok(json!({"ok": true})),
            Ok(
                json!({"hidden_finished": 0, "terminals": [{"address": "t42", "agent": "codex", "cwd": "/tmp/worktrees/repo/issue-476", "state": "live", "turn": 0}]}),
            ),
            Ok(
                json!({"address": "t42", "argv": ["codex", "--no-daemon"], "cwd": "/tmp/worktrees/repo/issue-476", "labels": {"herdr.space": "sp42", "agent-supervisor.managed": "1"}, "state": "live", "status": null, "reported": false, "turn": 0}),
            ),
            Ok(
                json!({"spaces": [{"id": "sp42", "name": "agent-supervisor#476", "folder": "/tmp/worktrees/repo/issue-476", "machine": null, "active": false, "tabs": [{"id": "tb42", "active": true, "terminals": [{"terminal": "t42", "pane": "p42"}]}]}]}),
            ),
            Ok(json!({"ok": true})),
        ],
        vec![Ok(String::new())],
    );
    let adapter = HerdrCoreControlAdapter::new(&delayed_runner)
        .with_worktrees_root(PathBuf::from("/tmp/worktrees"));
    assert_eq!(adapter.runtime(), HerdrRuntime::Core);
    let WorktreeCreateOutcome::Created(prepared) = adapter.create_worktree(
        Path::new("/tmp/repo"),
        "issue-476",
        "agent-supervisor#476",
        None,
    )?
    else {
        return Err("expected created worktree".into());
    };
    let pending_pane = prepared.root_pane_id.ok_or("expected pending pane")?;
    let started = adapter.start_agent_session(&AgentStartRequest {
        name: "sup-476",
        kind: "codex",
        pane_id: &pending_pane,
        model: Some("gpt-5.4"),
        settings: None,
        session_id: None,
        append_system_prompt_file: None,
    })?;
    let AgentStartResult::NotReadyLive {
        started: live,
        code,
        ..
    } = started
    else {
        return Err("expected NotReadyLive on delayed start".into());
    };
    assert_eq!(code, "timeout");
    assert_eq!(live.workspace_id.as_str(), "hc:space:sp42");
    assert_eq!(live.terminal_id.as_str(), "hc:t42");
    assert_eq!(live.pane_id.as_str(), "hc:pane:p42:t42");

    adapter.focus_pane(live.pane_id.as_str())?;
    adapter.close_workspace(&live.workspace_id)?;

    let calls = delayed_runner.calls();
    assert!(calls.iter().all(|(prog, _)| prog != "herdr"));
    let space_new = calls
        .iter()
        .find(|(prog, args)| {
            prog == "herdr-app" && args.get(1).map(String::as_str) == Some("space.new")
        })
        .ok_or("expected space.new call")?;
    let payload: Value = serde_json::from_str(space_new.1.get(2).ok_or("missing payload")?)?;
    assert_eq!(payload.get("focus"), Some(&json!(false)));
    assert_eq!(payload.get("machine"), Some(&json!("")));
    assert_eq!(
        payload.get("argv"),
        Some(&json!(["codex", "--no-daemon", "--model", "gpt-5.4"]))
    );
    Ok(())
}

#[test]
fn core_session_replacement_preserves_unowned_panes_and_rejects_active_sessions() -> TestResult {
    let unowned_runner = ScriptedRunner::new(
        vec![
            Ok(json!({
                "address": "t10",
                "argv": ["fish"],
                "cwd": "/tmp/wt-10",
                "labels": { "herdr.space": "sp10" },
                "state": "live",
                "status": null,
                "reported": false,
                "turn": 0
            })),
            Ok(json!({
                "spaces": [{
                    "id": "sp10",
                    "name": "repo#10",
                    "folder": "/tmp/wt-10",
                    "machine": null,
                    "active": false,
                    "tabs": [{ "id": "tb10", "active": true, "terminals": [{ "terminal": "t10", "pane": "p10" }] }]
                }]
            })),
            Ok(json!({ "tab": "tb11", "terminal": "t11" })),
            Ok(json!({ "address": "t11" })),
            Ok(json!({
                "spaces": [{
                    "id": "sp10",
                    "name": "repo#10",
                    "folder": "/tmp/wt-10",
                    "machine": null,
                    "active": false,
                    "tabs": [
                        { "id": "tb10", "active": false, "terminals": [{ "terminal": "t10", "pane": "p10" }] },
                        { "id": "tb11", "active": true, "terminals": [{ "terminal": "t11", "pane": "p11" }] }
                    ]
                }]
            })),
            Ok(
                json!({ "terminal": "t11", "ended": true, "reason": "status", "status": "idle", "turn": 0, "children": [] }),
            ),
        ],
        vec![],
    );
    let adapter = HerdrCoreControlAdapter::new(&unowned_runner);
    let res = adapter.start_agent_session(&AgentStartRequest {
        name: "sup-10",
        kind: "codex",
        pane_id: "hc:pane:p10:t10",
        model: None,
        settings: None,
        session_id: None,
        append_system_prompt_file: None,
    })?;
    assert!(matches!(res, AgentStartResult::Spawned(_)));
    assert!(
        unowned_runner.calls().iter().all(|(prog, args)| {
            !(prog == "herdr-app" && args.get(1).map(String::as_str) == Some("pane.close"))
        }),
        "must never close a pre-existing unowned pane"
    );

    let busy_runner = ScriptedRunner::new(
        vec![Ok(json!({
            "address": "t12",
            "argv": ["codex", "--no-daemon"],
            "cwd": "/tmp/wt-12",
            "labels": { "herdr.space": "sp12", "agent-supervisor.managed": "1" },
            "state": "live",
            "status": { "state": "working", "app": "codex" },
            "status_ms": 1_700_000_001_000_u64,
            "reported": true,
            "turn": 0
        }))],
        vec![],
    );
    let busy_adapter = HerdrCoreControlAdapter::new(&busy_runner);
    let err = busy_adapter
        .start_agent_session(&AgentStartRequest {
            name: "sup-12",
            kind: "codex",
            pane_id: "hc:pane:p12:t12",
            model: None,
            settings: None,
            session_id: None,
            append_system_prompt_file: None,
        })
        .err()
        .ok_or("expected active session refusal")?;
    assert!(matches!(err, HerdrControlError::Api { ref code, .. } if code == "agent_busy"));
    assert_eq!(busy_runner.calls().len(), 1);
    Ok(())
}

#[test]
fn core_control_refuses_send_keys_and_close_on_unmanaged_terminal_or_space() -> TestResult {
    let manual_codex = json!({
        "address": "t20",
        "argv": ["codex", "--no-daemon"],
        "cwd": "/tmp/wt-20",
        "labels": { "herdr.space": "sp20" },
        "state": "live",
        "status": { "state": "idle", "app": "codex" },
        "status_ms": 1_700_000_002_000_u64,
        "reported": true,
        "turn": 0
    });
    let runner = ScriptedRunner::new(
        vec![
            Ok(manual_codex.clone()),
            Ok(manual_codex.clone()),
            Ok(json!({
                "hidden_finished": 0,
                "terminals": [{ "address": "t20", "agent": "codex", "cwd": "/tmp/wt-20", "state": "live", "status": "idle", "turn": 0 }]
            })),
            Ok(manual_codex),
            Ok(json!({
                "spaces": [{
                    "id": "sp20",
                    "name": "manual",
                    "folder": "/tmp/wt-20",
                    "machine": null,
                    "active": false,
                    "tabs": [{ "id": "tb20", "active": true, "terminals": [{ "terminal": "t20", "pane": "p20" }] }]
                }]
            })),
        ],
        vec![],
    );
    let adapter = HerdrCoreControlAdapter::new(&runner);
    assert!(adapter.prompt_agent("hc:pane:p20:t20", "hello").is_err());
    assert!(adapter.send_keys("hc:pane:p20:t20", &["enter"]).is_err());
    assert!(
        adapter
            .close_workspace(&HerdrId::core_space("sp20")?)
            .is_err()
    );
    let calls = runner.calls();
    assert!(!calls.iter().any(|(prog, args)| {
        let sub = args.first().map(String::as_str);
        let action = args.get(1).map(String::as_str);
        (prog == "hc" && matches!(sub, Some("send" | "keys" | "kill" | "rm")))
            || (prog == "herdr-app" && matches!(action, Some("space.close" | "pane.close")))
    }));
    Ok(())
}

fn setup_linked_worktree_fixture(
    temp: &TempDir,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let main_repo = temp.path().join("repo");
    let wt_dir = temp.path().join("wt-476");
    let wt_sub = wt_dir.join("nested");
    std::fs::create_dir_all(&main_repo)?;
    init_git_repo(
        &main_repo,
        "git@github.com:SebastienElet/agent-supervisor.git",
        "main",
    )?;
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&main_repo)
            .args(["commit", "--allow-empty", "-m", "init"])
            .status()?
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&main_repo)
            .args([
                "worktree",
                "add",
                "-b",
                "issue-476",
                wt_dir.to_string_lossy().as_ref(),
            ])
            .status()?
            .success()
    );
    std::fs::create_dir_all(&wt_sub)?;
    Ok((wt_dir, wt_sub))
}

fn core_workspace_payloads(wt_dir: &Path, wt_sub: &Path) -> (Value, Value, Value) {
    let owned_terminal = json!({
        "address": "t5",
        "argv": ["claude"],
        "cwd": wt_dir.to_string_lossy(),
        "labels": {
            "herdr.space": "sp5",
            "herdr.tab": "tb5",
            "agent-supervisor.managed": "1",
            "agent-supervisor.harness": "claude"
        },
        "state": "live",
        "status": { "state": "done", "app": "claude" },
        "status_ms": 1_700_000_009_000_u64,
        "reported": true,
        "turn": 1
    });
    let hc_with_shell = json!({
        "terminals": [
            owned_terminal,
            {
                "address": "t6",
                "argv": ["fish"],
                "cwd": wt_sub.to_string_lossy(),
                "labels": {},
                "state": "live",
                "status": null,
                "reported": false,
                "turn": 0
            }
        ],
        "hidden_finished": 0,
        "machines": []
    });
    let hc_owned_only = json!({
        "terminals": [owned_terminal],
        "hidden_finished": 0,
        "machines": []
    });
    let app_json = json!({
        "spaces": [{
            "id": "sp5",
            "name": "agent-supervisor#476",
            "folder": wt_dir.to_string_lossy(),
            "machine": null,
            "active": false,
            "tabs": [{ "id": "tb5", "active": true, "terminals": [{ "terminal": "t5", "pane": "p5" }] }]
        }],
        "recent": []
    });
    (hc_with_shell, hc_owned_only, app_json)
}

#[test]
fn core_workspace_adapter_blocks_unmanaged_shell_and_closes_owned_linked_worktree() -> TestResult {
    let temp = TempDir::new("core-ws")?;
    let (wt_dir, wt_sub) = setup_linked_worktree_fixture(&temp)?;
    let (hc_with_shell, hc_owned_only, app_json) = core_workspace_payloads(&wt_dir, &wt_sub);
    let closed_marker = temp.path().join("closed.txt");
    let hc_bin_shared = write_fake_hc_connect(temp.path(), "fake-hc-shared", &hc_with_shell)?;
    let app_bin = write_executable(
        temp.path(),
        "fake-app",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"do\" ]; then printf '%s' \"$2:$3\" > '{}'; printf '{{\"ok\":true}}'; exit 0; fi\nprintf '%s' '{}'\n",
            closed_marker.display(),
            app_json.to_string().replace('\'', "'\\''")
        ),
    )?;

    let shared_adapter = HerdrCoreWorkspaceAdapter {
        hc_program: hc_bin_shared,
        app_program: app_bin.clone(),
        git_program: PathBuf::from("git"),
        timeout: Duration::from_secs(5),
    };
    let workspaces = shared_adapter.list_workspaces()?;
    assert_eq!(workspaces.len(), 2);
    let shell_ws = workspaces
        .iter()
        .find(|ws| ws.id.as_str() == "hc:detached:t6")
        .ok_or("expected detached unmanaged shell workspace")?;
    assert!(shell_ws.terminal_id.is_none());
    assert_eq!(
        shell_ws
            .worktree
            .as_ref()
            .and_then(|wt| wt.checkout_path.canonicalize().ok()),
        wt_dir.canonicalize().ok()
    );
    assert!(shared_adapter.close_workspace(&shell_ws.id).is_err());

    let hc_bin_owned = write_fake_hc_connect(temp.path(), "fake-hc-owned", &hc_owned_only)?;
    let owned_adapter = HerdrCoreWorkspaceAdapter {
        hc_program: hc_bin_owned,
        app_program: app_bin,
        git_program: PathBuf::from("git"),
        timeout: Duration::from_secs(5),
    };
    let owned_workspaces = owned_adapter.list_workspaces()?;
    assert_eq!(owned_workspaces.len(), 1);
    let ws = owned_workspaces.first().ok_or("expected 1 workspace")?;
    assert_eq!(ws.id.as_str(), "hc:space:sp5");
    assert_eq!(ws.tab_count, 1);
    assert_eq!(ws.pane_count, 1);
    assert_eq!(ws.agent_status, AgentStatus::Done);
    assert_eq!(ws.completion_seq, Some(1));
    assert!(ws.worktree.as_ref().is_some_and(|wt| wt.is_linked_worktree));

    owned_adapter.close_workspace(&ws.id)?;
    let recorded = std::fs::read_to_string(&closed_marker)?;
    assert!(recorded.contains("space.close"));
    assert!(recorded.contains("\"confirmed\":true"));
    assert!(recorded.contains("\"id\":\"sp5\""));
    Ok(())
}

#[test]
fn core_argv_defaults_claude_settings_when_profile_omits_them() -> TestResult {
    let prompt_file = PathBuf::from("/tmp/context.md");
    let claude_review = build_core_agent_argv(&AgentStartRequest {
        name: "review",
        kind: "claude",
        pane_id: "hc:pending:pane:1",
        model: None,
        settings: None,
        session_id: Some("11111111-2222-4333-8444-555555555555"),
        append_system_prompt_file: Some(&prompt_file),
    })?;
    assert_eq!(
        claude_review,
        vec![
            "claude",
            "--settings",
            "{}",
            "--session-id",
            "11111111-2222-4333-8444-555555555555",
            "--append-system-prompt-file",
            "/tmp/context.md",
        ]
    );
    Ok(())
}

#[test]
fn core_control_closes_new_space_on_timeout_at_idle_prompt() -> TestResult {
    let prompt_file = PathBuf::from("/tmp/review-context.md");
    let idle_prompt_runner = ScriptedRunner::new(
        vec![
            Ok(json!({"version": "0.1.23", "live": 0})),
            Ok(json!({"space": "sp0"})),
            Ok(json!({"space": "sp84", "tab": "tb84", "terminal": "t84"})),
            Ok(json!({"address": "t84"})),
            Ok(
                json!({"spaces": [{"id": "sp84", "name": "repo#84", "folder": "/tmp/worktrees/repo/pr-84", "machine": null, "active": false, "tabs": [{"id": "tb84", "active": true, "terminals": [{"terminal": "t84", "pane": "p84"}]}]}]}),
            ),
            Ok(
                json!({"terminal": "t84", "ended": false, "reason": "timeout", "status": null, "turn": 0, "children": []}),
            ),
            Ok(
                json!({"hidden_finished": 0, "terminals": [{"address": "t84", "agent": "fish", "cwd": "/tmp/worktrees/repo/pr-84", "state": "live", "turn": 0}]}),
            ),
            Ok(
                json!({"address": "t84", "argv": ["fish"], "cwd": "/tmp/worktrees/repo/pr-84", "labels": {"herdr.space": "sp84", "agent-supervisor.managed": "1", "agent-supervisor.harness": "claude"}, "state": "live", "status": null, "reported": false, "turn": 0}),
            ),
            Ok(
                json!({"spaces": [{"id": "sp84", "name": "repo#84", "folder": "/tmp/worktrees/repo/pr-84", "machine": null, "active": false, "tabs": [{"id": "tb84", "active": true, "terminals": [{"terminal": "t84", "pane": "p84"}]}]}]}),
            ),
            Ok(json!({"ok": true})),
        ],
        vec![
            Ok(String::new()),
            Ok(
                "────────────────────────────────────────\n❯\u{a0}Try \"write a test\"\n────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts\n"
                    .to_owned(),
            ),
            Ok(
                "worktree /tmp/repo\0HEAD 1111111111111111111111111111111111111111\0branch refs/heads/main\0\0worktree /tmp/worktrees/repo/pr-84\0HEAD 1111111111111111111111111111111111111111\0branch refs/heads/pr-84\0\0"
                    .to_owned(),
            ),
            Ok(String::new()),
        ],
    );
    let adapter = HerdrCoreControlAdapter::new(&idle_prompt_runner)
        .with_worktrees_root(PathBuf::from("/tmp/worktrees"));
    let WorktreeCreateOutcome::Created(prepared) =
        adapter.create_worktree(Path::new("/tmp/repo"), "pr-84", "repo#84", None)?
    else {
        return Err("expected created worktree".into());
    };
    let pending_pane = prepared.root_pane_id.ok_or("expected pending pane")?;
    let err = adapter
        .start_agent_session(&AgentStartRequest {
            name: "sup-84",
            kind: "claude",
            pane_id: &pending_pane,
            model: None,
            settings: None,
            session_id: Some("11111111-2222-4333-8444-555555555584"),
            append_system_prompt_file: Some(&prompt_file),
        })
        .err()
        .ok_or("expected CommandFailed when start times out at idle prompt")?;
    assert!(
        matches!(err, HerdrControlError::CommandFailed { .. }),
        "expected CommandFailed, got {err:?}"
    );
    adapter.remove_worktree(&prepared.workspace_id)?;
    let calls = idle_prompt_runner.calls();
    assert!(
        calls.iter().any(|(prog, args)| {
            prog == "herdr-app" && args.get(1).map(String::as_str) == Some("space.close")
        }),
        "expected orphaned space to be closed: {calls:?}"
    );
    Ok(())
}

#[test]
fn core_control_closes_new_pane_in_existing_space_on_timeout_at_idle_prompt() -> TestResult {
    let existing_space_runner = ScriptedRunner::new(
        vec![
            Ok(json!({
                "address": "t90",
                "argv": ["fish"],
                "cwd": "/tmp/wt-90",
                "labels": { "herdr.space": "sp90" },
                "state": "live",
                "status": null,
                "reported": false,
                "turn": 0
            })),
            Ok(json!({
                "spaces": [{
                    "id": "sp90",
                    "name": "repo#90",
                    "folder": "/tmp/wt-90",
                    "machine": null,
                    "active": false,
                    "tabs": [{ "id": "tb90", "active": true, "terminals": [{ "terminal": "t90", "pane": "p90" }] }]
                }]
            })),
            Ok(json!({ "tab": "tb91", "terminal": "t91" })),
            Ok(json!({ "address": "t91" })),
            Ok(json!({
                "spaces": [{
                    "id": "sp90",
                    "name": "repo#90",
                    "folder": "/tmp/wt-90",
                    "machine": null,
                    "active": false,
                    "tabs": [
                        { "id": "tb90", "active": false, "terminals": [{ "terminal": "t90", "pane": "p90" }] },
                        { "id": "tb91", "active": true, "terminals": [{ "terminal": "t91", "pane": "p91" }] }
                    ]
                }]
            })),
            Ok(
                json!({"terminal": "t91", "ended": false, "reason": "timeout", "status": null, "turn": 0, "children": []}),
            ),
            Ok(json!({ "ok": true })),
        ],
        vec![Ok("❯\n".to_owned())],
    );
    let existing_adapter = HerdrCoreControlAdapter::new(&existing_space_runner);
    let err = existing_adapter
        .start_agent_session(&AgentStartRequest {
            name: "sup-90",
            kind: "claude",
            pane_id: "hc:pane:p90:t90",
            model: None,
            settings: None,
            session_id: None,
            append_system_prompt_file: None,
        })
        .err()
        .ok_or("expected CommandFailed on existing-space idle prompt timeout")?;
    assert!(matches!(err, HerdrControlError::CommandFailed { .. }));
    let existing_calls = existing_space_runner.calls();
    assert!(existing_calls.iter().any(|(prog, args)| {
        prog == "herdr-app"
            && args.get(1).map(String::as_str) == Some("pane.close")
            && args
                .get(2)
                .is_some_and(|payload| payload.contains("\"p91\""))
    }));
    assert!(existing_calls.iter().all(|(prog, args)| {
        !(prog == "herdr-app" && args.get(1).map(String::as_str) == Some("space.close"))
    }));
    Ok(())
}

#[test]
fn core_control_keeps_interactive_dialog_live_on_start_timeout() -> TestResult {
    let dialog_runner = ScriptedRunner::new(
        vec![
            Ok(json!({"version": "0.1.23", "live": 0})),
            Ok(json!({"space": "sp0"})),
            Ok(json!({"space": "sp85", "tab": "tb85", "terminal": "t85"})),
            Ok(json!({"address": "t85"})),
            Ok(
                json!({"spaces": [{"id": "sp85", "name": "repo#85", "folder": "/tmp/worktrees/repo/pr-85", "machine": null, "active": false, "tabs": [{"id": "tb85", "active": true, "terminals": [{"terminal": "t85", "pane": "p85"}]}]}]}),
            ),
            Ok(
                json!({"terminal": "t85", "ended": false, "reason": "timeout", "status": null, "turn": 0, "children": []}),
            ),
        ],
        vec![
            Ok(String::new()),
            Ok(
                "Do you trust the files in this folder?\n❯ 1. Yes, proceed\n  2. No, exit\nEnter to confirm · Esc to cancel\n"
                    .to_owned(),
            ),
        ],
    );
    let dialog_adapter = HerdrCoreControlAdapter::new(&dialog_runner)
        .with_worktrees_root(PathBuf::from("/tmp/worktrees"));
    let WorktreeCreateOutcome::Created(dialog_prepared) =
        dialog_adapter.create_worktree(Path::new("/tmp/repo"), "pr-85", "repo#85", None)?
    else {
        return Err("expected created worktree for dialog".into());
    };
    let dialog_pane = dialog_prepared.root_pane_id.ok_or("expected pane")?;
    let dialog_result = dialog_adapter.start_agent_session(&AgentStartRequest {
        name: "sup-85",
        kind: "claude",
        pane_id: &dialog_pane,
        model: None,
        settings: None,
        session_id: None,
        append_system_prompt_file: None,
    })?;
    assert!(
        matches!(dialog_result, AgentStartResult::NotReadyLive { ref code, .. } if code == "timeout"),
        "interactive dialog must stay NotReadyLive for human intervention: {dialog_result:?}"
    );
    assert!(dialog_runner.calls().iter().all(|(prog, args)| {
        !(prog == "herdr-app" && args.get(1).map(String::as_str) == Some("space.close"))
    }));
    Ok(())
}

#[test]
fn core_control_claude_review_launch_without_profile_settings_reaches_idle_and_sends_task()
-> TestResult {
    let prompt_file = PathBuf::from("/tmp/review-dispatch-context.md");
    let runner = ScriptedRunner::new(
        vec![
            Ok(json!({"version": "0.1.23", "live": 0})),
            Ok(json!({"space": "sp0"})),
            Ok(json!({"space": "sp86", "tab": "tb86", "terminal": "t86"})),
            Ok(json!({"address": "t86"})),
            Ok(
                json!({"spaces": [{"id": "sp86", "name": "repo#86", "folder": "/tmp/worktrees/repo/pr-86", "machine": null, "active": false, "tabs": [{"id": "tb86", "active": true, "terminals": [{"terminal": "t86", "pane": "p86"}]}]}]}),
            ),
            Ok(
                json!({"terminal": "t86", "ended": true, "reason": "status", "status": "idle", "turn": 0, "children": []}),
            ),
            Ok(json!({
                "address": "t86",
                "argv": ["fish"],
                "cwd": "/tmp/worktrees/repo/pr-86",
                "labels": {
                    "herdr.space": "sp86",
                    "agent-supervisor.managed": "1",
                    "agent-supervisor.harness": "claude"
                },
                "state": "live",
                "status": { "state": "idle", "app": "claude-code" },
                "status_ms": 1_700_000_000_000_u64,
                "reported": true,
                "turn": 0
            })),
            Ok(json!({ "started": true, "status": "idle", "turn": 0 })),
        ],
        vec![Ok(String::new())],
    );
    let adapter =
        HerdrCoreControlAdapter::new(&runner).with_worktrees_root(PathBuf::from("/tmp/worktrees"));
    let WorktreeCreateOutcome::Created(prepared) =
        adapter.create_worktree(Path::new("/tmp/repo"), "pr-86", "repo#86", None)?
    else {
        return Err("expected created worktree".into());
    };
    let pending_pane = prepared.root_pane_id.ok_or("expected pending pane")?;
    let AgentStartResult::Spawned(started) = adapter.start_agent_session(&AgentStartRequest {
        name: "sup-86",
        kind: "claude",
        pane_id: &pending_pane,
        model: None,
        settings: None,
        session_id: Some("11111111-2222-4333-8444-555555555586"),
        append_system_prompt_file: Some(&prompt_file),
    })?
    else {
        return Err("expected Spawned on claude-code idle readiness".into());
    };
    adapter.prompt_agent(started.pane_id.as_str(), "/pr-verdict 86")?;

    let calls = runner.calls();
    let space_new = calls
        .iter()
        .find(|(prog, args)| {
            prog == "herdr-app" && args.get(1).map(String::as_str) == Some("space.new")
        })
        .ok_or("expected space.new call")?;
    let payload: Value = serde_json::from_str(space_new.1.get(2).ok_or("missing payload")?)?;
    assert_eq!(
        payload.get("argv"),
        Some(&json!([
            "claude",
            "--settings",
            "{}",
            "--session-id",
            "11111111-2222-4333-8444-555555555586",
            "--append-system-prompt-file",
            "/tmp/review-dispatch-context.md"
        ]))
    );
    assert!(calls.iter().any(|(prog, args)| {
        prog == "hc"
            && args.first().map(String::as_str) == Some("send")
            && args.last().map(String::as_str) == Some("/pr-verdict 86")
    }));
    Ok(())
}
