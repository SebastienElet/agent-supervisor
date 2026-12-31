use std::{
    cell::{Cell, RefCell},
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use agent_supervisor_collect::linear::parse_response as parse_linear_response;
use agent_supervisor_domain::{EventId, ExternalId, NonEmptyText, TicketState, Timestamp, Tracker};
use agent_supervisor_planning::budget::BudgetPolicy;
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::run::{
    DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies,
    dispatch::{DispatchCommand, WorkflowDispatcher},
    run_pass_with_planning,
    sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::{
    planning::Execution,
    store::{DecisionId, DecisionKind, DecisionRecord, RunLockAcquisition, RunMode, StateStore},
};
use serde_json::{Value, json};

use crate::{
    fakes::{StaticHerdr, StubAdapter, ts},
    quota_support::{ConfigurableQuota, PoolQuota},
    temp::TempDir,
};

const REPO: &str = "acme-corp/service";
const FULL_SHA: &str = "a1b2c3d4e5f60123456789abcdef0123456789ab";

struct LinearFixtureCommands {
    prompts: RefCell<Vec<String>>,
    exists: Cell<bool>,
    has_agent: Cell<bool>,
    status: RefCell<String>,
    seq: Cell<u64>,
    completion: Cell<Option<u64>>,
}

impl Default for LinearFixtureCommands {
    fn default() -> Self {
        Self {
            prompts: RefCell::new(Vec::new()),
            exists: Cell::new(false),
            has_agent: Cell::new(false),
            status: RefCell::new("idle".to_owned()),
            seq: Cell::new(1),
            completion: Cell::new(None),
        }
    }
}

impl LinearFixtureCommands {
    fn last_prompt(&self) -> Option<String> {
        self.prompts.borrow().last().cloned()
    }
}

impl HerdrSource for LinearFixtureCommands {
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
                "agent": "codex",
                "status": *status,
                "focused": false,
                "revision": 1,
                "state_change_seq": self.seq.get(),
                "completion_seq": self.completion.get(),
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

impl DispatchCommand for LinearFixtureCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                let present = self.exists.get();
                let session = json!({
                    "terminal_id": "term-1",
                    "pane_id": "pane-1",
                    "agent": if self.has_agent.get() { json!("codex") } else { Value::Null },
                    "agent_status": *self.status.borrow(),
                    "state_change_seq": self.seq.get(),
                    "completion_seq": self.completion.get(),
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
            ("linear", ["api", ..]) => Ok(json!({
                "data": {
                    "issue": {
                        "identifier": "ACME-42",
                        "title": "Ship Linear update context",
                        "description": "Require reserve-linear-update before moving to Done",
                        "url": "https://linear.app/acme/issue/ACME-42"
                    }
                }
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("git", ["-C", _, "branch", "--show-current"]) => Ok("ACME-42-workflow".to_owned()),
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => {
                Ok("git@bitbucket.org:acme-corp/service.git".to_owned())
            }
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => Ok(
                "worktree /tmp/acme-corp/service\0HEAD abc\0branch refs/heads/main\0\0".to_owned(),
            ),
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => Ok(FULL_SHA.to_owned()),
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected text command {program} {words:?}"),
            }),
        }
    }
}

fn write_linear_workflow_config(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(root.join("prompts"))?;
    fs::write(
        root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}: {{ticket.title}}.\nBefore updating the Linear ticket status, run `agent-supervisor events reserve-linear-update` against the supervisor state.",
    )?;
    let config_path = root.join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1
skills = ["implement"]

[linear]
team = "ACME"
workspace = "work-linear"
assignee_id = "linear-user-1"

[linear.targets]
"ACME-42" = ["{REPO}"]

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned", "open"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]
required_variables = ["ticket.id", "ticket.title"]
next = {{ resume = "resume_ticket" }}

[workflows.ticket.steps.resume_ticket]
on = ["resume"]
when = ["open"]
priority = 80
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]

[contexts.work]
bot = "{{work-bot}}"

[contexts.work.repositories."{REPO}"]
forge = "bitbucket"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
user = "linear-user-1"
workflows = ["ticket"]
"#
        ),
    )?;
    Ok(config_path)
}

fn linear_snapshot(
    comment_count: usize,
    now: Timestamp,
) -> Result<agent_supervisor_domain::AdapterResult, Box<dyn Error>> {
    let conn = |nodes| json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}});
    let comments: Vec<Value> = (1..=comment_count)
        .map(|index| {
            json!({
                "id": format!("comment-{index}"),
                "user": { "id": "operator-1" },
                "createdAt": "2026-12-16T11:10:00Z",
                "updatedAt": "2026-12-16T11:10:00Z"
            })
        })
        .collect();
    let payload = json!({
        "data": {
            "issues": conn(json!([{
                "id": "lin-id-42",
                "identifier": "ACME-42",
                "title": "Ship Linear update context",
                "state": { "type": "unstarted" },
                "createdAt": "2026-12-15T14:00:00Z",
                "updatedAt": "2026-12-16T10:59:00Z",
                "priority": 2,
                "description": "Require reserve-linear-update before moving to Done",
                "creator": { "id": "linear-user-1" },
                "assignee": { "id": "linear-user-1" },
                "labels": conn(json!([])),
                "comments": conn(json!(comments))
            }]))
        }
    });
    Ok(parse_linear_response(&payload.to_string(), now)?)
}

fn assert_prompt_binds_question_command(prompt: &str, decision_id: &DecisionId) {
    let expected = format!(
        "agent-supervisor events question --decision '{}'",
        decision_id.as_str()
    );
    assert!(prompt.contains(&expected), "{prompt}");
}

fn extract_reserve_command(prompt: &str) -> Result<String, Box<dyn Error>> {
    prompt
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("agent-supervisor events reserve-linear-update "))
        .map(str::to_owned)
        .ok_or_else(|| format!("missing reserve-linear-update command in prompt:\n{prompt}").into())
}

fn run_shell_command(
    command: &str,
    cwd: &Path,
    isolated_home: &Path,
    isolated_xdg: &Path,
) -> Result<Output, Box<dyn Error>> {
    let bin_path = Path::new(env!("CARGO_BIN_EXE_agent-supervisor"));
    let bin_dir = bin_path
        .parent()
        .ok_or("missing agent-supervisor binary directory")?;
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    Ok(Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", path_env)
        .env("HOME", isolated_home)
        .env("XDG_STATE_HOME", isolated_xdg)
        .output()?)
}

fn load_dispatch_and_policies(
    config_path: PathBuf,
) -> Result<(WorkflowDispatcher<LinearFixtureCommands>, RunPolicies), Box<dyn Error>> {
    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: LinearFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };
    Ok((dispatcher, policies))
}

const fn ok_quota() -> ConfigurableQuota {
    ConfigurableQuota {
        codex: PoolQuota::Ok,
        antigravity: PoolQuota::Ok,
        cursor: PoolQuota::Ok,
    }
}

fn seed_ineligible_executions(
    store: &StateStore,
) -> Result<(DecisionId, DecisionId), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("persisted state")?;
    let seed_at = ts("2026-12-16T11:11:00Z")?;
    let unsubmitted_id = DecisionId::parse("linear-unsubmitted-1")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        unsubmitted_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![EventId::Ticket {
            tracker: Tracker::Linear,
            ticket_id: ExternalId::parse("ACME-99")?,
            state: TicketState::parse("todo")?,
            updated_at: seed_at.clone(),
        }],
        NonEmptyText::parse("Unsubmitted Linear launch")?,
        seed_at.clone(),
    )?)?;
    state.planning_mut().executions.insert(
        "ACME-99".to_owned(),
        Execution {
            decision_id: unsubmitted_id.to_string(),
            terminal_id: "term-unsubmitted".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            submitted: false,
            verified: false,
            expects_pr: true,
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            completion: None,
            profile: None,
        },
    );
    let github_id = DecisionId::parse("github-issue-1")?;
    state.insert_pending_decision(DecisionRecord::new_pending(
        github_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![EventId::Ticket {
            tracker: Tracker::GithubIssues,
            ticket_id: ExternalId::parse("7")?,
            state: TicketState::parse("open")?,
            updated_at: seed_at.clone(),
        }],
        NonEmptyText::parse("Unrelated GitHub issue launch")?,
        seed_at,
    )?)?;
    state.planning_mut().executions.insert(
        "acme-corp/service#7".to_owned(),
        Execution {
            decision_id: github_id.to_string(),
            terminal_id: "term-gh".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            submitted: true,
            verified: true,
            expects_pr: true,
            runtime: agent_supervisor_domain::HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            completion: None,
            profile: None,
        },
    );
    lock.save_state(&state)?;
    lock.release()?;
    Ok((unsubmitted_id, github_id))
}

fn run_linear_pass(
    store: &StateStore,
    at: &str,
    comments: usize,
    herdr: &dyn HerdrSource,
    dispatcher: &WorkflowDispatcher<LinearFixtureCommands>,
    policies: &RunPolicies,
) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
    let adapter = StubAdapter::ok(linear_snapshot(comments, ts(at)?)?);
    let quota = ok_quota();
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        herdr,
        &[&adapter],
        &quota,
        dispatcher,
        policies,
    )?)
}

#[cfg(unix)]
#[test]
fn linear_agent_can_reserve_update_from_dispatched_prompt_with_isolated_shell_hostile_state_dir()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new("linear-update-context")?;
    let config_path = write_linear_workflow_config(root.path())?;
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

    let (dispatcher, policies) = load_dispatch_and_policies(config_path)?;
    let store = StateStore::new(&isolated_state_dir, RunMode::Live);

    let baseline = run_linear_pass(
        &store,
        "2026-12-16T11:00:00Z",
        0,
        &dispatcher.commands,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    let launched = run_linear_pass(
        &store,
        "2026-12-16T11:02:00Z",
        0,
        &dispatcher.commands,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(launched.sent_decisions.len(), 1);
    let start_decision_id = launched
        .sent_decisions
        .first()
        .ok_or("start decision id")?
        .clone();
    let start_prompt = dispatcher.commands.last_prompt().ok_or("start prompt")?;
    assert_prompt_binds_question_command(&start_prompt, &start_decision_id);

    dispatcher.commands.completion.set(Some(1));
    dispatcher.commands.seq.set(3);
    "done".clone_into(&mut dispatcher.commands.status.borrow_mut());
    for at in ["2026-12-16T11:03:00Z", "2026-12-16T11:10:00Z"] {
        run_linear_pass(&store, at, 0, &dispatcher.commands, &dispatcher, &policies)?;
    }

    let reserve_cmd = extract_reserve_command(&start_prompt)?;
    let output = run_shell_command(&reserve_cmd, &agent_cwd, &isolated_home, &isolated_xdg)?;
    assert!(
        output.status.success(),
        "command `{reserve_cmd}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8(output.stdout)?.contains("Linear update slot reserved"),
        "missing reservation confirmation"
    );
    assert!(!marker.exists(), "shell command substitution executed");

    let default_state_attempt = run_shell_command(
        &format!(
            "agent-supervisor events reserve-linear-update --decision '{}'",
            start_decision_id.as_str()
        ),
        &agent_cwd,
        &isolated_home,
        &isolated_xdg,
    )?;
    assert!(!default_state_attempt.status.success());

    let (unsubmitted_id, github_id) = seed_ineligible_executions(&store)?;
    for rejected_id in [
        "ACME-42",
        "missing-decision-1",
        unsubmitted_id.as_str(),
        github_id.as_str(),
    ] {
        let attempt = run_shell_command(
            &reserve_cmd.replace(start_decision_id.as_str(), rejected_id),
            &agent_cwd,
            &isolated_home,
            &isolated_xdg,
        )?;
        assert!(
            !attempt.status.success(),
            "{rejected_id} should be rejected"
        );
        let stderr = String::from_utf8(attempt.stderr)?;
        assert!(
            stderr.contains("status update requires a submitted Linear ticket execution"),
            "{rejected_id}: {stderr}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn linear_resume_rebinds_execution_context_and_retains_shared_budget() -> Result<(), Box<dyn Error>>
{
    let root = TempDir::new("linear-update-resume-budget")?;
    let config_path = write_linear_workflow_config(root.path())?;
    let isolated_state_dir = root.path().join("non default state's dir");
    let isolated_home = root.path().join("empty-home");
    let isolated_xdg = root.path().join("empty-xdg");
    let agent_cwd = root.path().join("agent-worktree");
    fs::create_dir_all(&isolated_home)?;
    fs::create_dir_all(&isolated_xdg)?;
    fs::create_dir_all(&agent_cwd)?;

    let (dispatcher, policies) = load_dispatch_and_policies(config_path)?;
    let store = StateStore::new(&isolated_state_dir, RunMode::Live);
    let quota = ok_quota();
    let empty_herdr = StaticHerdr::ok()?;

    for at in ["2026-12-16T11:00:00Z", "2026-12-16T11:02:00Z"] {
        let adapter = StubAdapter::ok(linear_snapshot(0, ts(at)?)?);
        run_pass_with_planning(
            &store,
            ts(at)?,
            &empty_herdr,
            &[&adapter],
            &quota,
            &dispatcher,
            &policies,
        )?;
    }
    let start_prompt = dispatcher.commands.last_prompt().ok_or("start prompt")?;
    let start_cmd = extract_reserve_command(&start_prompt)?;
    let first_slot = run_shell_command(&start_cmd, &agent_cwd, &isolated_home, &isolated_xdg)?;
    assert!(
        first_slot.status.success(),
        "first slot failed: {}",
        String::from_utf8_lossy(&first_slot.stderr)
    );

    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    let resume_adapter = StubAdapter::ok(linear_snapshot(1, ts("2026-12-16T11:15:00Z")?)?);
    let resumed = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:15:00Z")?,
        &empty_herdr,
        &[&resume_adapter],
        &quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(resumed.sent_decisions.len(), 1);

    let superseded = run_shell_command(&start_cmd, &agent_cwd, &isolated_home, &isolated_xdg)?;
    assert!(!superseded.status.success());
    assert!(
        String::from_utf8(superseded.stderr)?
            .contains("status update requires a submitted Linear ticket execution")
    );

    let resume_prompt = dispatcher.commands.last_prompt().ok_or("resume prompt")?;
    let resume_cmd = extract_reserve_command(&resume_prompt)?;
    assert_ne!(resume_cmd, start_cmd);
    for slot in 0..4 {
        let slot_out = run_shell_command(&resume_cmd, &agent_cwd, &isolated_home, &isolated_xdg)?;
        assert!(
            slot_out.status.success(),
            "shared budget slot {} failed: {}",
            slot + 2,
            String::from_utf8_lossy(&slot_out.stderr)
        );
    }
    let sixth = run_shell_command(&resume_cmd, &agent_cwd, &isolated_home, &isolated_xdg)?;
    assert!(!sixth.status.success());
    let sixth_stderr = String::from_utf8(sixth.stderr)?;
    assert!(
        sixth_stderr.contains("shared Linear status update window is full"),
        "{sixth_stderr}"
    );
    let persisted = store.load_state()?.ok_or("final state")?;
    assert_eq!(persisted.planning().linear_status_reservations.len(), 5);
    Ok(())
}
