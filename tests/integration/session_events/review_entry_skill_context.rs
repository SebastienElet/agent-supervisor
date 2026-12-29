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
struct ReviewFixtureCommands {
    harness: String,
    prompts: RefCell<Vec<String>>,
    exists: Cell<bool>,
    has_agent: Cell<bool>,
    status: RefCell<String>,
    seq: Cell<u64>,
}

#[cfg(unix)]
impl ReviewFixtureCommands {
    fn new(harness: &str) -> Self {
        Self {
            harness: harness.to_owned(),
            prompts: RefCell::new(Vec::new()),
            exists: Cell::new(false),
            has_agent: Cell::new(false),
            status: RefCell::new("idle".to_owned()),
            seq: Cell::new(1),
        }
    }

    fn last_prompt(&self) -> Option<String> {
        self.prompts.borrow().last().cloned()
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
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", "pane-1", prompt, ..]) => {
                self.prompts.borrow_mut().push((*prompt).to_owned());
                self.seq.set(self.seq.get() + 1);
                "working".clone_into(&mut self.status.borrow_mut());
                Ok(json!({"result": {}}))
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
fn write_review_workflow_config(root: &Path, harness: &str) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(root.join("prompts"))?;
    fs::write(
        root.join("prompts/review.md"),
        "Review PR {{pr.id}} on head {{pr.head}} in {{repo}}.",
    )?;
    let config_path = root.join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1
skills = ["pr-fix"]

[profiles.reviewer]
harness = "{harness}"
provider_pool = "codex"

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
#[test]
fn dispatched_review_prompt_invokes_entry_skill_and_records_question_from_shell_hostile_state_dir()
-> Result<(), Box<dyn Error>> {
    for (harness, expected_prefix) in [
        (
            "claude",
            "/pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified\n\nReview PR ",
        ),
        (
            "codex",
            "$pr-fix 7 — fix, approve natively, then merge (or enqueue) once qualified\n\nReview PR ",
        ),
    ] {
        let root = TempDir::new(&format!("review-entry-skill-{harness}"))?;
        let config_path = write_review_workflow_config(root.path(), harness)?;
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
            commands: ReviewFixtureCommands::new(harness),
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

        let prompt = dispatcher
            .commands
            .last_prompt()
            .ok_or("dispatched review prompt")?;
        assert!(
            prompt.starts_with(expected_prefix),
            "{harness} prompt did not start with {expected_prefix:?}:\n{prompt}"
        );

        let question_cmd = extract_question_command(&prompt)?;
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
        assert!(
            String::from_utf8(output.stdout)?.contains("Question recorded"),
            "missing confirmation"
        );
        assert!(!marker.exists(), "shell command substitution executed");

        let persisted = store.load_state()?.ok_or("persisted state")?;
        let recorded = persisted
            .active_decision(&review_id)
            .and_then(|decision| decision.human_context())
            .and_then(|context| context.question.as_ref())
            .map(NonEmptyText::as_str);
        assert_eq!(recorded, Some(question));
    }
    Ok(())
}
