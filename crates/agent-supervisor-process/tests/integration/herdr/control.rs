use std::{
    cell::RefCell,
    collections::VecDeque,
    path::{Path, PathBuf},
};

use agent_supervisor_process::{
    command::JsonCommandRunner,
    herdr::{
        AgentStartRequest, HerdrCliAdapter, HerdrControlPort, WorktreeCreateOutcome, WorktreeTarget,
    },
};
use serde_json::{Value, json};

#[derive(Default)]
struct RecordingRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl JsonCommandRunner for RecordingRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        Ok(json!({ "ok": true }))
    }
}

struct StartCase<'a> {
    name: &'a str,
    kind: &'a str,
    model: Option<&'a str>,
    settings: Option<&'a Path>,
    session_id: Option<&'a str>,
    append_system_prompt_file: Option<&'a Path>,
    add_dir: Option<&'a Path>,
    passthrough: &'a [&'a str],
}

#[test]
fn start_agent_omits_model_flag_when_model_is_absent_and_preserves_settings()
-> Result<(), Box<dyn std::error::Error>> {
    let settings = Path::new("/opt/work-bot/claude.json");
    let prompt_file = Path::new("/var/lib/supervisor/dispatch-context/review-1.md");
    let context_dir = Path::new("/var/lib/supervisor/dispatch-context");
    let cases = [
        StartCase {
            name: "work-bot-1",
            kind: "codex",
            model: None,
            settings: None,
            session_id: None,
            append_system_prompt_file: None,
            add_dir: None,
            passthrough: &[],
        },
        StartCase {
            name: "work-bot-2",
            kind: "agy",
            model: Some("gemini-4-neon-high"),
            settings: None,
            session_id: None,
            append_system_prompt_file: None,
            add_dir: None,
            passthrough: &["--", "--model", "gemini-4-neon-high"],
        },
        StartCase {
            name: "work-bot-3",
            kind: "claude",
            model: None,
            settings: Some(settings),
            session_id: None,
            append_system_prompt_file: None,
            add_dir: None,
            passthrough: &["--", "--settings", "/opt/work-bot/claude.json"],
        },
        StartCase {
            name: "work-bot-4",
            kind: "claude",
            model: Some("qwen3-coder"),
            settings: Some(settings),
            session_id: Some("11111111-2222-4333-8444-555555555555"),
            append_system_prompt_file: Some(prompt_file),
            add_dir: Some(context_dir),
            passthrough: &[
                "--",
                "--model",
                "qwen3-coder",
                "--settings",
                "/opt/work-bot/claude.json",
                "--session-id",
                "11111111-2222-4333-8444-555555555555",
                "--append-system-prompt-file",
                "/var/lib/supervisor/dispatch-context/review-1.md",
                "--add-dir",
                "/var/lib/supervisor/dispatch-context",
            ],
        },
    ];

    for case in cases {
        let runner = RecordingRunner::default();
        let adapter = HerdrCliAdapter { commands: &runner };
        adapter.start_agent(&AgentStartRequest {
            name: case.name,
            kind: case.kind,
            pane_id: "w1:p1",
            model: case.model,
            settings: case.settings,
            session_id: case.session_id,
            append_system_prompt_file: case.append_system_prompt_file,
            add_dir: case.add_dir,
        })?;
        let mut expected = vec![
            "agent",
            "start",
            case.name,
            "--kind",
            case.kind,
            "--pane",
            "w1:p1",
            "--timeout",
            "10000",
        ];
        expected.extend_from_slice(case.passthrough);
        let calls = runner.calls.borrow();
        let (program, args) = calls.first().ok_or("expected herdr start call")?;
        assert_eq!(program, "herdr");
        assert_eq!(args, &expected);
    }

    let runner = RecordingRunner::default();
    let adapter = HerdrCliAdapter { commands: &runner };
    adapter.send_keys("w1:p1", &["esc"])?;
    let calls = runner.calls.borrow();
    let (program, args) = calls.first().ok_or("expected send-keys call")?;
    assert_eq!(program, "herdr");
    assert_eq!(args, &["agent", "send-keys", "w1:p1", "esc"]);

    Ok(())
}

struct SequenceRunner {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    responses: RefCell<VecDeque<Result<Value, String>>>,
}

impl SequenceRunner {
    fn new(responses: Vec<Result<Value, String>>) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            responses: RefCell::new(responses.into()),
        }
    }
}

impl JsonCommandRunner for SequenceRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, String> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        self.responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected extra call".to_owned()))
    }
}

#[test]
fn create_worktree_reports_collisions_without_blindly_opening_them()
-> Result<(), Box<dyn std::error::Error>> {
    let cwd = Path::new("/tmp/acme-corp/service");
    let cases = [
        (
            "worktree_create_failed: fatal: '/tmp/wt/FIXTURE-42-workflow' already exists",
            Some(PathBuf::from("/tmp/wt/FIXTURE-42-workflow")),
        ),
        (
            "worktree_create_failed: fatal: 'FIXTURE-42-workflow' is already checked out at '/tmp/wt/FIXTURE-42-workflow'",
            Some(PathBuf::from("/tmp/wt/FIXTURE-42-workflow")),
        ),
        (
            "worktree_create_failed: fatal: 'FIXTURE-42-workflow' is already used by worktree at '/tmp/wt/FIXTURE-42-workflow'\nhint: inspect 'git worktree list'",
            Some(PathBuf::from("/tmp/wt/FIXTURE-42-workflow")),
        ),
        (
            "worktree_create_failed: fatal: a branch named 'FIXTURE-42-workflow' already exists",
            None,
        ),
    ];

    for (failure, expected_path) in cases {
        let runner = SequenceRunner::new(vec![Err(failure.to_owned())]);
        let adapter = HerdrCliAdapter { commands: &runner };
        let outcome = adapter.create_worktree(cwd, "FIXTURE-42-workflow", "FIXTURE-42", None)?;
        assert_eq!(
            outcome,
            WorktreeCreateOutcome::AlreadyExists {
                checkout_path: expected_path,
                failure: failure.to_owned(),
            }
        );
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls
                .first()
                .and_then(|(_, args)| args.get(1))
                .map(String::as_str),
            Some("create")
        );
    }

    let open_runner = SequenceRunner::new(vec![Ok(json!({
        "result": {
            "type": "worktree_opened",
            "workspace": {"workspace_id": "w1"},
            "root_pane": {"pane_id": "pane-1"},
            "already_open": false
        }
    }))]);
    let adapter = HerdrCliAdapter {
        commands: &open_runner,
    };
    let prepared = adapter.open_worktree(
        cwd,
        WorktreeTarget::Path(Path::new("/tmp/wt/FIXTURE-42-workflow")),
        "FIXTURE-42",
    )?;
    assert!(!prepared.created_checkout);
    assert!(!prepared.already_open);
    assert_eq!(prepared.workspace_id.as_str(), "w1");
    assert_eq!(prepared.root_pane_id.as_deref(), Some("pane-1"));
    let open_calls = open_runner.calls.borrow();
    let (_, open_args) = open_calls.first().ok_or("expected open call")?;
    assert_eq!(
        open_args,
        &[
            "worktree",
            "open",
            "--cwd",
            "/tmp/acme-corp/service",
            "--path",
            "/tmp/wt/FIXTURE-42-workflow",
            "--label",
            "FIXTURE-42",
            "--no-focus",
        ]
    );
    Ok(())
}
