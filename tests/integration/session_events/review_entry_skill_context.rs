#[cfg(unix)]
use std::{
    cell::{Cell, RefCell},
    error::Error,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

#[cfg(unix)]
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, NonEmptyText,
    Timestamp,
};
#[cfg(unix)]
use agent_supervisor_planning::budget::BudgetPolicy;
#[cfg(unix)]
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
#[cfg(unix)]
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies,
    dispatch::{DispatchCommand, WorkflowDispatcher},
    run_pass_with_planning,
    sources::{RunSources, SourceOverrides},
};
#[cfg(unix)]
use agent_supervisor_store::{
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, HumanDecisionContext,
        MachineState, PersistedWebhookRoute, RunLockAcquisition, RunMode, StateStore,
    },
};
#[cfg(unix)]
use serde_json::{Value, json};

#[cfg(unix)]
use crate::{
    fakes::{StubAdapter, ts},
    quota_support::{ConfigurableQuota, PoolQuota},
    temp::TempDir,
};

#[cfg(unix)]
const REPO: &str = "acme-corp/service";
#[cfg(unix)]
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[cfg(unix)]
#[derive(Clone, Copy)]
enum TranscriptBehavior {
    Confirmed,
    PastedSkipSlash,
}

#[cfg(unix)]
struct ReviewFixtureCommands {
    harness: String,
    prompts: RefCell<Vec<String>>,
    start_args: RefCell<Vec<Vec<String>>>,
    sent_keys: RefCell<Vec<Vec<String>>>,
    claude_config_dir: Option<PathBuf>,
    transcript_behavior: TranscriptBehavior,
    claude_session_id: RefCell<Option<String>>,
    exists: Cell<bool>,
    has_agent: Cell<bool>,
    status: RefCell<String>,
    seq: Cell<u64>,
}

#[cfg(unix)]
impl ReviewFixtureCommands {
    fn new(
        harness: &str,
        claude_config_dir: Option<PathBuf>,
        transcript_behavior: TranscriptBehavior,
    ) -> Self {
        Self {
            harness: harness.to_owned(),
            prompts: RefCell::new(Vec::new()),
            start_args: RefCell::new(Vec::new()),
            sent_keys: RefCell::new(Vec::new()),
            claude_config_dir,
            transcript_behavior,
            claude_session_id: RefCell::new(None),
            exists: Cell::new(false),
            has_agent: Cell::new(false),
            status: RefCell::new("idle".to_owned()),
            seq: Cell::new(1),
        }
    }

    fn last_prompt(&self) -> Option<String> {
        self.prompts.borrow().last().cloned()
    }

    fn last_start_args(&self) -> Option<Vec<String>> {
        self.start_args.borrow().last().cloned()
    }

    fn record_claude_transcript(&self, prompt: &str) {
        let Some(config_dir) = self.claude_config_dir.as_ref() else {
            return;
        };
        let Some(session_id) = self.claude_session_id.borrow().clone() else {
            return;
        };
        let project_dir = config_dir.join("projects").join("-tmp-acme-corp-service");
        let _ = fs::create_dir_all(&project_dir);
        let transcript = project_dir.join(format!("{session_id}.jsonl"));
        let line = match self.transcript_behavior {
            TranscriptBehavior::Confirmed => {
                let first = prompt.split_whitespace().next().unwrap_or_default();
                if !prompt.contains('\n') && first.starts_with('/') {
                    let skill = first.trim_start_matches('/');
                    let args = prompt.strip_prefix(first).unwrap_or_default().trim();
                    json!({
                        "type": "user",
                        "message": {
                            "content": format!("<command-message>{skill}</command-message>\n<command-name>/{skill}</command-name>\n<command-args>{args}</command-args>")
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "type": "user",
                        "queueSkipSlashCommands": true,
                        "message": { "content": format!("<pasted_content id=\"1\">{prompt}</pasted_content>") }
                    })
                    .to_string()
                }
            }
            TranscriptBehavior::PastedSkipSlash => json!({
                "type": "user",
                "queueSkipSlashCommands": true,
                "message": { "content": format!("<pasted_content id=\"1\">{prompt}</pasted_content>") }
            })
            .to_string(),
        };
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&transcript)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

#[cfg(unix)]
impl HerdrSource for ReviewFixtureCommands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let present = self.exists.get() && self.has_agent.get();
        let status = self.status.borrow();
        let count = |expected: &str| usize::from(present && *status == expected);
        let agents = if present {
            vec![json!({
                "terminal_id": "term-1",
                "workspace_id": "w1",
                "tab_id": "tab-1",
                "pane_id": "pane-1",
                "agent": self.harness,
                "status": *status,
                "focused": false,
                "revision": 1,
                "state_change_seq": self.seq.get(),
                "completion_seq": Value::Null,
                "issue_key": Value::Null,
                "repository": REPO
            })]
        } else {
            Vec::new()
        };
        serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {
                "workspaces": usize::from(present),
                "tabs": usize::from(present),
                "panes": usize::from(present),
                "agents": usize::from(present),
                "idle": count("idle"),
                "working": count("working"),
                "blocked": count("blocked"),
                "done": count("done"),
                "unknown": count("unknown")
            },
            "agents": agents,
            "active_issue_sessions": []
        }))
        .map_err(HerdrError::InvalidJson)
    }
}

#[cfg(unix)]
impl DispatchCommand for ReviewFixtureCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                let present = self.exists.get();
                let session = json!({
                    "terminal_id": "term-1",
                    "pane_id": "pane-1",
                    "agent": if self.has_agent.get() { json!(self.harness) } else { Value::Null },
                    "agent_status": *self.status.borrow(),
                    "state_change_seq": self.seq.get(),
                    "completion_seq": Value::Null,
                });
                let snapshot = if present {
                    json!({
                        "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/tmp/acme-corp/service"}}],
                        "panes": [{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}],
                        "agents": [session]
                    })
                } else {
                    json!({"workspaces": [], "panes": [], "agents": []})
                };
                Ok(json!({"result": {"snapshot": snapshot}}))
            }
            ("herdr", ["worktree", "create" | "open", ..]) => {
                self.exists.set(true);
                Ok(json!({
                    "result": {
                        "type": "worktree_created",
                        "workspace": {"workspace_id": "w1"},
                        "root_pane": {"pane_id": "pane-1"}
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => {
                self.has_agent.set(true);
                self.start_args.borrow_mut().push(args.to_vec());
                if let Some(session_id) = words.windows(2).find_map(|pair| match pair {
                    [flag, value] if *flag == "--session-id" => Some(*value),
                    _ => None,
                }) {
                    *self.claude_session_id.borrow_mut() = Some(session_id.to_owned());
                }
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", "pane-1", prompt, ..]) => {
                self.prompts.borrow_mut().push((*prompt).to_owned());
                self.seq.set(self.seq.get() + 1);
                "working".clone_into(&mut self.status.borrow_mut());
                self.record_claude_transcript(prompt);
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "send-keys", ..]) => {
                self.sent_keys.borrow_mut().push(args.to_vec());
                Ok(json!({"result": {"type": "ok"}}))
            }
            ("gh", ["pr", "view", ..]) => Ok(json!({
                "number": 7,
                "title": "Improve behavior",
                "body": "Bounded change",
                "url": format!("https://github.com/{REPO}/pull/7"),
                "headRefName": "feat/review-target",
                "headRefOid": SHA,
                "baseRefName": "develop",
                "author": {"login": "contributor"},
                "state": "OPEN",
                "isDraft": false,
                "mergeStateStatus": "CLEAN",
                "statusCheckRollup": []
            })),
            ("gh", ["api", ..]) => Ok(json!([[]])),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("git", ["-C", _, "branch", "--show-current"]) => Ok("feat/review-target".to_owned()),
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => {
                Ok(format!("git@github.com:{REPO}.git"))
            }
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => Ok(
                "worktree /tmp/acme-corp/service\0HEAD abc\0branch refs/heads/main\0\0".to_owned(),
            ),
            (
                "git",
                ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]
                | ["-C", _, "rev-parse", "HEAD"],
            ) => Ok(SHA.to_owned()),
            (
                "git",
                ["-C", _, "cat-file", "-e", _]
                | ["-C", _, "status", "--porcelain"]
                | ["-C", _, "fetch", ..],
            ) => Ok(String::new()),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected text command {program} {words:?}"),
            }),
        }
    }
}

#[cfg(unix)]
fn write_review_workflow_config(
    root: &Path,
    harness: &str,
    claude_settings: Option<&Path>,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(root.join("prompts"))?;
    let long_template = format!(
        "Review PR {{{{pr.id}}}} on head {{{{pr.head}}}} in {{{{repo}}}}.\n\n{}",
        (0..140)
            .map(|idx| format!(
                "- Check {idx:03}: inspect diff boundaries, tests, and review findings carefully."
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(long_template.len() > 10_000);
    fs::write(root.join("prompts/review.md"), long_template)?;
    let settings_line = claude_settings.map_or_else(String::new, |path| {
        format!("settings = {:?}\n", path.to_string_lossy())
    });
    let config_path = root.join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1
skills = ["pr-fix"]

[profiles.reviewer]
harness = "{harness}"
provider_pool = "codex"
{settings_line}
[defaults]
workflows = ["review"]

[workflows.review.steps.inspect]
on = ["review_requested"]
priority = 100
action = "agent"
profile = "reviewer"
prompt = "prompts/review.md"
skills = ["pr-fix"]
entry_skill = "pr-fix"
entry_skill_args = "{{{{pr.id}}}} — fix, approve natively, then merge (or enqueue) once qualified"
variables = ["repo", "pr.id", "pr.head"]
required_variables = ["repo", "pr.id", "pr.head"]

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."{REPO}"]
forge = "github"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
user = "work-bot"
workflows = ["review"]
"#
        ),
    )?;
    Ok(config_path)
}

#[cfg(unix)]
fn github_review_snapshot(at: Timestamp) -> Result<AdapterResult, Box<dyn Error>> {
    let pr = serde_json::from_value(json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "Improve behavior",
        "state": "open",
        "is_draft": false,
        "head_sha": SHA,
        "author": "contributor",
        "destination_branch": "develop",
        "updated_at": at.as_str(),
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": ["work-bot"]
    }))?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: 1,
        adapter: AdapterId::Github,
        collected_at: at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
        tickets: Vec::new(),
        pull_requests: vec![pr],
        partial_errors: Vec::new(),
    })?)
}

#[cfg(unix)]
fn seed_parked_review(
    store: &StateStore,
    snapshot: &AdapterResult,
    at: &Timestamp,
) -> Result<DecisionId, Box<dyn Error>> {
    let pr = snapshot.pull_requests().first().ok_or("pull request")?;
    let events = vec![pr.head_event_id()];
    let kind = DecisionKind::parse("review_requested")?;
    let id = derive_decision_id(&kind, &events)?;
    let mut state = MachineState::empty(RunMode::Live, at.clone());
    state.upsert_adapter(snapshot.clone());
    let mut decision = DecisionRecord::new_pending(
        id.clone(),
        kind,
        events,
        NonEmptyText::parse("Review requested")?,
        at.clone(),
    )?;
    decision.record_webhook_route(PersistedWebhookRoute::Named {
        context: NonEmptyText::parse("work")?,
        destination: NonEmptyText::parse("reviewer")?,
    })?;
    state.insert_pending_decision(decision)?;
    state.mark_decision_sent_via(&id, at.clone(), DeliveryChannel::Webhook)?;
    state.await_decision_human(
        &id,
        at.clone(),
        NonEmptyText::parse("Waiting for acknowledgement")?,
    )?;
    state.set_decision_human_context(
        &id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse(pr.key().to_string())?,
            question: None,
            explicit: false,
        },
    )?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;
    Ok(id)
}

#[cfg(unix)]
fn extract_question_command(prompt: &str) -> Result<String, Box<dyn Error>> {
    prompt
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("agent-supervisor events question "))
        .map(str::to_owned)
        .ok_or_else(|| format!("missing events question command in prompt:\n{prompt}").into())
}

#[cfg(unix)]
fn run_shell_command_with_stdin(
    command: &str,
    stdin_bytes: &[u8],
    cwd: &Path,
    isolated_home: &Path,
    isolated_xdg: &Path,
) -> Result<Output, Box<dyn Error>> {
    let bin_path = Path::new(env!("CARGO_BIN_EXE_agent-supervisor"));
    let bin_dir = bin_path
        .parent()
        .ok_or("missing agent-supervisor binary directory")?;
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", path_env)
        .env("HOME", isolated_home)
        .env("XDG_STATE_HOME", isolated_xdg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
    }
    Ok(child.wait_with_output()?)
}

#[cfg(unix)]
fn extract_context_path(
    harness: &str,
    expected_invocation: &str,
    commands: &ReviewFixtureCommands,
) -> Result<PathBuf, Box<dyn Error>> {
    let prompt = commands.last_prompt().ok_or("dispatched review prompt")?;
    assert!(
        !prompt.contains('\n'),
        "{harness} prompt must be a single line:\n{prompt}"
    );
    if harness == "claude" {
        assert_eq!(prompt, expected_invocation);
        let start_args = commands.last_start_args().ok_or("claude start args")?;
        assert!(
            !start_args.iter().any(|arg| arg == "--add-dir"),
            "fresh Claude start must not pass --add-dir: {start_args:?}"
        );
        let path = start_args
            .windows(2)
            .find_map(|pair| match pair {
                [flag, value] if flag == "--append-system-prompt-file" => Some(value.clone()),
                _ => None,
            })
            .ok_or("missing --append-system-prompt-file on claude start")?;
        Ok(PathBuf::from(path))
    } else {
        let prefix = format!("{expected_invocation} — Context file: ");
        let path = prompt
            .strip_prefix(&prefix)
            .ok_or_else(|| format!("expected {prefix:?} prefix in {prompt:?}"))?;
        Ok(PathBuf::from(path))
    }
}

#[cfg(unix)]
fn run_entry_skill_review_case(
    harness: &str,
    expected_invocation: &str,
) -> Result<(), Box<dyn Error>> {
    let root = TempDir::new(&format!("review-entry-skill-{harness}"))?;
    let claude_config_dir = root.path().join("claude-config");
    let claude_settings = if harness == "claude" {
        fs::create_dir_all(&claude_config_dir)?;
        let settings_path = root.path().join("claude-settings.json");
        fs::write(
            &settings_path,
            json!({ "env": { "CLAUDE_CONFIG_DIR": claude_config_dir.to_string_lossy() } })
                .to_string(),
        )?;
        Some(settings_path)
    } else {
        None
    };
    let config_path =
        write_review_workflow_config(root.path(), harness, claude_settings.as_deref())?;
    let marker = root.path().join("shell-injection-marker");
    let isolated_state_dir = root.path().join(format!(
        "isolated state's `dir` $HOME $(touch {})",
        marker.display()
    ));
    let isolated_home = root.path().join("empty-home");
    let isolated_xdg = root.path().join("empty-xdg");
    let agent_cwd = root.path().join("agent-worktree");
    fs::create_dir_all(&isolated_home)?;
    fs::create_dir_all(&isolated_xdg)?;
    fs::create_dir_all(&agent_cwd)?;

    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: ReviewFixtureCommands::new(
            harness,
            (harness == "claude").then_some(claude_config_dir),
            TranscriptBehavior::Confirmed,
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let store = StateStore::new(&isolated_state_dir, RunMode::Live);
    let at = ts("2026-12-16T11:00:00Z")?;
    let snapshot = github_review_snapshot(at.clone())?;
    let review_id = seed_parked_review(&store, &snapshot, &at)?;
    let adapter = StubAdapter::ok(snapshot);
    let quota = ConfigurableQuota {
        codex: PoolQuota::Ok,
        antigravity: PoolQuota::Ok,
        cursor: PoolQuota::Ok,
    };

    let report = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &dispatcher.commands,
        &[&adapter],
        &quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.sent_decisions, std::slice::from_ref(&review_id));

    let context_path = extract_context_path(harness, expected_invocation, &dispatcher.commands)?;
    let context = fs::read_to_string(&context_path)?;
    assert!(context.starts_with("Review PR ") && context.len() > 10_000);

    let question_cmd = extract_question_command(&context)?;
    let question = "Should the repair keep the legacy error code?";
    let output = run_shell_command_with_stdin(
        &question_cmd,
        question.as_bytes(),
        &agent_cwd,
        &isolated_home,
        &isolated_xdg,
    )?;
    assert!(
        output.status.success(),
        "command `{question_cmd}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("Question recorded"));
    assert!(!marker.exists(), "shell command substitution executed");

    let persisted = store.load_state()?.ok_or("persisted state")?;
    let recorded = persisted
        .active_decision(&review_id)
        .and_then(|decision| decision.human_context())
        .and_then(|context| context.question.as_ref())
        .map(NonEmptyText::as_str);
    assert_eq!(recorded, Some(question));
    Ok(())
}

#[cfg(unix)]
#[test]
fn dispatched_review_prompt_invokes_entry_skill_and_records_question_from_shell_hostile_state_dir()
-> Result<(), Box<dyn Error>> {
    for (harness, expected_invocation) in [
        (
            "claude",
            "/pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified",
        ),
        (
            "codex",
            "$pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified",
        ),
    ] {
        run_entry_skill_review_case(harness, expected_invocation)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn unconfirmed_entry_skill_invocation_surfaces_dispatch_failure_and_interrupts_claude()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("review-entry-skill-unconfirmed")?;
    let claude_config_dir = root.path().join("claude-config");
    fs::create_dir_all(&claude_config_dir)?;
    let settings_path = root.path().join("claude-settings.json");
    fs::write(
        &settings_path,
        json!({ "env": { "CLAUDE_CONFIG_DIR": claude_config_dir.to_string_lossy() } }).to_string(),
    )?;
    let config_path = write_review_workflow_config(root.path(), "claude", Some(&settings_path))?;
    let state_dir = root.path().join("state");

    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: ReviewFixtureCommands::new(
            "claude",
            Some(claude_config_dir),
            TranscriptBehavior::PastedSkipSlash,
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    let store = StateStore::new(&state_dir, RunMode::Live);
    let at = ts("2026-12-16T11:00:00Z")?;
    let snapshot = github_review_snapshot(at.clone())?;
    let _review_id = seed_parked_review(&store, &snapshot, &at)?;
    let adapter = StubAdapter::ok(snapshot);
    let quota = ConfigurableQuota {
        codex: PoolQuota::Ok,
        antigravity: PoolQuota::Ok,
        cursor: PoolQuota::Ok,
    };

    let report = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &dispatcher.commands,
        &[&adapter],
        &quota,
        &dispatcher,
        &policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    assert!(
        report.partial_errors.iter().any(|err| {
            err.message()
                .as_str()
                .contains("entry skill '/pr-fix' invocation was not confirmed")
        }),
        "unexpected diagnostics: {:?}",
        report.partial_errors
    );
    assert!(
        dispatcher
            .commands
            .sent_keys
            .borrow()
            .iter()
            .any(|args| args == &["agent", "send-keys", "pane-1", "esc"]),
        "expected supervisor to interrupt unconfirmed Claude turn"
    );
    Ok(())
}
