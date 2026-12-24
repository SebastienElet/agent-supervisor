use std::cell::RefCell;

use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use serde_json::{Value, json};

use super::*;
use crate::dispatch_support::REPO;

#[derive(Default)]
struct MultiAgentState {
    next_id: usize,
    sessions: Vec<MultiSession>,
    fail_start_for_branch: Option<String>,
}

struct MultiSession {
    workspace_id: String,
    terminal_id: String,
    pane_id: String,
    branch: String,
    checkout_path: String,
    agent: Option<String>,
    status: String,
    seq: u64,
}

#[derive(Default)]
struct MultiAgentCommands {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    state: RefCell<MultiAgentState>,
}

impl MultiAgentCommands {
    fn prompt_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr" && args.get(1).is_some_and(|arg| arg == "prompt")
            })
            .count()
    }

    fn start_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr" && args.get(1).is_some_and(|arg| arg == "start")
            })
            .count()
    }
}

impl agent_supervisor_runtime::run::HerdrSource for MultiAgentCommands {
    fn read_snapshot(
        &self,
    ) -> Result<
        agent_supervisor_process::herdr::HerdrSnapshot,
        agent_supervisor_process::herdr::HerdrError,
    > {
        let state = self.state.borrow();
        let agents: Vec<_> = state
            .sessions
            .iter()
            .filter_map(|session| {
                let agent = session.agent.as_deref()?;
                let number = session
                    .branch
                    .strip_prefix("issue-")
                    .and_then(|rest| rest.strip_suffix("-workflow"))?;
                Some(json!({
                    "terminal_id": session.terminal_id,
                    "workspace_id": session.workspace_id,
                    "tab_id": format!("tab-{}", session.workspace_id),
                    "pane_id": session.pane_id,
                    "agent": agent,
                    "status": session.status,
                    "focused": false,
                    "revision": 1,
                    "state_change_seq": session.seq,
                    "completion_seq": Value::Null,
                    "issue_key": format!("{REPO}#{number}"),
                    "repository": REPO,
                }))
            })
            .collect();
        let working = agents
            .iter()
            .filter(|agent| agent.get("status") == Some(&json!("working")))
            .count();
        let idle = agents
            .iter()
            .filter(|agent| agent.get("status") == Some(&json!("idle")))
            .count();
        let active_issue_sessions: Vec<_> = agents
            .iter()
            .filter(|agent| agent.get("status") == Some(&json!("working")))
            .filter_map(|agent| agent.get("issue_key").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect();
        serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {
                "workspaces": state.sessions.len(),
                "tabs": state.sessions.len(),
                "panes": state.sessions.len(),
                "agents": agents.len(),
                "idle": idle,
                "working": working,
                "blocked": 0,
                "done": 0,
                "unknown": 0,
            },
            "agents": agents,
            "active_issue_sessions": active_issue_sessions,
        }))
        .map_err(agent_supervisor_process::herdr::HerdrError::InvalidJson)
    }
}

impl MultiAgentCommands {
    fn snapshot_json(&self) -> Value {
        let state = self.state.borrow();
        let workspaces: Vec<_> = state
            .sessions
            .iter()
            .map(|session| {
                json!({
                    "workspace_id": session.workspace_id,
                    "worktree": {"checkout_path": session.checkout_path},
                })
            })
            .collect();
        let panes: Vec<_> = state
            .sessions
            .iter()
            .map(|session| {
                json!({
                    "workspace_id": session.workspace_id,
                    "terminal_id": session.terminal_id,
                    "pane_id": session.pane_id,
                })
            })
            .collect();
        let agents: Vec<_> = state
            .sessions
            .iter()
            .map(|session| {
                json!({
                    "terminal_id": session.terminal_id,
                    "pane_id": session.pane_id,
                    "agent": session.agent,
                    "agent_status": session.status,
                    "state_change_seq": session.seq,
                    "completion_seq": Value::Null,
                })
            })
            .collect();
        json!({
            "result": {
                "snapshot": {
                    "workspaces": workspaces,
                    "panes": panes,
                    "agents": agents,
                }
            }
        })
    }

    fn create_worktree(&self, words: &[&str]) -> Result<Value, RunError> {
        let branch = words
            .windows(2)
            .find(|pair| pair.first() == Some(&"--branch"))
            .and_then(|pair| pair.get(1))
            .copied()
            .ok_or_else(|| RunError::WakeupDispatch {
                message: "missing --branch".to_owned(),
            })?;
        let mut state = self.state.borrow_mut();
        state.next_id += 1;
        let id = state.next_id;
        let workspace_id = format!("w{id}");
        let pane_id = format!("pane-{id}");
        state.sessions.push(MultiSession {
            workspace_id: workspace_id.clone(),
            terminal_id: format!("term-{id}"),
            pane_id: pane_id.clone(),
            branch: branch.to_owned(),
            checkout_path: format!("/tmp/acme-corp/service/{branch}"),
            agent: None,
            status: "idle".to_owned(),
            seq: 1,
        });
        Ok(json!({
            "result": {
                "type": "worktree_created",
                "workspace": {"workspace_id": workspace_id},
                "root_pane": {"pane_id": pane_id},
            }
        }))
    }

    fn start_agent(&self, words: &[&str]) -> Result<Value, RunError> {
        let pane = words
            .windows(2)
            .find(|pair| pair.first() == Some(&"--pane"))
            .and_then(|pair| pair.get(1))
            .copied()
            .ok_or_else(|| RunError::WakeupDispatch {
                message: "missing --pane".to_owned(),
            })?;
        let kind = words
            .windows(2)
            .find(|pair| pair.first() == Some(&"--kind"))
            .and_then(|pair| pair.get(1))
            .copied()
            .unwrap_or("codex");
        let mut state = self.state.borrow_mut();
        let fail_branch = state.fail_start_for_branch.clone();
        let session = state
            .sessions
            .iter_mut()
            .find(|session| session.pane_id == pane)
            .ok_or_else(|| RunError::WakeupDispatch {
                message: format!("unknown pane {pane}"),
            })?;
        if fail_branch.as_deref() == Some(session.branch.as_str()) {
            return Err(RunError::WakeupDispatch {
                message: format!("simulated start failure for {}", session.branch),
            });
        }
        session.agent = Some(kind.to_owned());
        Ok(json!({"result": {}}))
    }
}

impl DispatchCommand for MultiAgentCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<_> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => Ok(self.snapshot_json()),
            ("herdr", ["worktree", "create" | "open", ..]) => self.create_worktree(&words),
            ("herdr", ["worktree", "remove", "--workspace", workspace_id]) => {
                self.state
                    .borrow_mut()
                    .sessions
                    .retain(|session| session.workspace_id != *workspace_id);
                Ok(json!({
                    "result": {
                        "type": "worktree_removed",
                        "workspace_id": workspace_id,
                        "forced": false,
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => self.start_agent(&words),
            ("herdr", ["agent", "prompt", pane_id, ..]) => {
                let mut state = self.state.borrow_mut();
                let session = state
                    .sessions
                    .iter_mut()
                    .find(|session| session.pane_id == *pane_id)
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown pane {pane_id}"),
                    })?;
                session.seq += 1;
                "working".clone_into(&mut session.status);
                Ok(json!({"result": {}}))
            }
            ("gh", ["issue", "view", number, ..]) => Ok(json!({
                "number": number.parse::<u64>().unwrap_or(1),
                "title": format!("Implement issue {number}"),
                "body": format!("Neutral task body for issue {number}"),
                "url": format!("https://github.com/{REPO}/issues/{number}"),
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected multi-agent fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<_> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("git", ["-C", path, "branch", "--show-current"]) => {
                let state = self.state.borrow();
                let branch = state
                    .sessions
                    .iter()
                    .find(|session| session.checkout_path == *path)
                    .map_or_else(|| "main".to_owned(), |session| session.branch.clone());
                Ok(branch)
            }
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => {
                Ok(format!("git@github.com:{REPO}.git"))
            }
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => {
                Ok("worktree /tmp/checkout\0HEAD abc\0branch refs/heads/main\0\0".to_owned())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected multi-agent text command {program} {words:?}"),
            }),
        }
    }
}

fn four_issue_adapter(h: &Harness) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    let template = adapter_value.pointer("/tickets/0").ok_or("ticket")?.clone();
    let tickets = adapter_value
        .pointer_mut("/tickets")
        .and_then(Value::as_array_mut)
        .ok_or("tickets")?;
    for number in 2..=4 {
        let mut ticket = template.clone();
        *ticket.get_mut("id").ok_or("id")? = json!(format!("work-item-{number}"));
        *ticket.get_mut("key").ok_or("key")? = json!(format!("{REPO}#{number}"));
        *ticket.get_mut("title").ok_or("title")? = json!(format!("Implement issue {number}"));
        tickets.push(ticket);
    }
    Ok(serde_json::from_value(adapter_value)?)
}

#[test]
fn dispatch_honors_configured_new_starts_per_pass_and_starts_up_to_three_agents() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?;
    fs::write(
        h.root.join("workflows.toml"),
        format!(
            "{workflow}\n[global.caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 3\n"
        ),
    )?;
    h.policy.caps.active_agents = 4;
    h.policy.caps.open_tasks = 6;
    h.policy.caps.active_per_repo = 4;
    h.config()?.configure_policy(&mut h.policy)?;
    assert_eq!(h.policy.caps.new_starts_per_pass, 3);

    let source = Source(four_issue_adapter(&h)?);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: MultiAgentCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.sent_decisions.len(), 3);
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(dispatcher.commands.start_count(), 3);
    assert_eq!(dispatcher.commands.prompt_count(), 3);
    let plan = report.plan.ok_or("plan")?;
    assert_eq!(plan.new_starts_per_pass.value, 3);
    assert_eq!(plan.new_starts_per_pass.origin, "global.caps");
    assert_eq!(plan.selected().count(), 3);
    assert_eq!(
        plan.items
            .iter()
            .filter(|item| item.reason == Reason::PassCapacity)
            .count(),
        1
    );
    let state = h.store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .planning()
            .executions
            .values()
            .filter(|execution| execution.verified)
            .count(),
        3
    );
    Ok(())
}

fn assert_new_starts_resolution(
    planning_toml: &str,
    workflow_extra: &str,
    two_repos: bool,
    expected_value: usize,
    expected_origin: &str,
) -> TestResult {
    use agent_supervisor_planning::budget::BudgetPolicy;
    use agent_supervisor_runtime::run::sources::RunSources;

    let base_workflow = r#"version = 1
skills = ["implement", "tdd"]
[global.defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
"#;
    let h = Harness::new(false)?;
    let repos_list = if two_repos {
        "[\"acme-corp/service\", \"acme-corp/web\"]"
    } else {
        "[\"acme-corp/service\"]"
    };
    let extra_dispatch_repo = if two_repos {
        "\"acme-corp/web\" = \"/tmp/acme-corp/web\"\n"
    } else {
        ""
    };
    let sources_toml = format!(
        r#"github_repos = {repos_list}
{planning_toml}
[dispatch]
config_dir = "{}"
context = "work"
bot = "work-bot"

[dispatch.repositories]
"acme-corp/service" = "/tmp/acme-corp/service"
{extra_dispatch_repo}
[contexts.work.github]
repos = {repos_list}
bots = ["work-bot"]
"#,
        h.root.display()
    );
    fs::write(h.root.join("sources.toml"), sources_toml)?;
    fs::write(
        h.root.join("workflows.toml"),
        format!("{base_workflow}\n{workflow_extra}"),
    )?;

    let mut sources = RunSources::load_file(&h.root.join("sources.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    assert_eq!(
        sources.planning.caps.new_starts_per_pass, expected_value,
        "planning={planning_toml:?} workflow={workflow_extra:?}"
    );
    assert_eq!(
        sources.planning.effective_new_starts_per_pass_origin(),
        expected_origin,
        "planning={planning_toml:?} workflow={workflow_extra:?}"
    );
    Ok(())
}

#[test]
fn dispatch_honors_planning_caps_context_and_repo_overrides_and_default() -> TestResult {
    let cases: &[(&str, &str, bool, usize, &str)] = &[
        ("", "", false, 1, "default"),
        (
            "[planning.caps]\nnew_starts_per_pass = 3\n",
            "",
            false,
            3,
            "planning.caps",
        ),
        (
            "",
            "[global.caps]\nnew_starts_per_pass = 3\n",
            false,
            3,
            "global.caps",
        ),
        (
            "",
            "[global.caps]\nnew_starts_per_pass = 4\n[[rules]]\ncontext = \"work\"\nforge = \"github\"\nrepo = \"*\"\n[rules.config.caps]\nnew_starts_per_pass = 2\n",
            false,
            2,
            "work / Github / *",
        ),
        (
            "",
            "[global.caps]\nnew_starts_per_pass = 4\n[[rules]]\ncontext = \"work\"\nforge = \"github\"\nrepo = \"*\"\n[rules.config.caps]\nnew_starts_per_pass = 2\n[[rules]]\ncontext = \"work\"\nforge = \"github\"\nrepo = \"acme-corp/service\"\n[rules.config.caps]\nnew_starts_per_pass = 3\n",
            false,
            3,
            "work / Github / acme-corp/service",
        ),
        (
            "[planning.caps]\nnew_starts_per_pass = 3\n",
            "[global.caps]\nnew_starts_per_pass = 4\n[[rules]]\ncontext = \"work\"\nforge = \"github\"\nrepo = \"*\"\n[rules.config.caps]\nnew_starts_per_pass = 2\n",
            false,
            2,
            "work / Github / *",
        ),
        (
            "[planning.caps]\nnew_starts_per_pass = 2\n",
            "[global.caps]\nnew_starts_per_pass = 4\n",
            false,
            2,
            "planning.caps",
        ),
        (
            "[planning.caps]\nnew_starts_per_pass = 1\n",
            "[global.caps]\nnew_starts_per_pass = 3\n",
            false,
            1,
            "planning.caps",
        ),
        (
            "[planning.caps]\nnew_starts_per_pass = 3\n",
            "[global.caps]\nnew_starts_per_pass = 1\n",
            false,
            1,
            "global.caps",
        ),
        (
            "",
            "[global.caps]\nnew_starts_per_pass = 4\n[[rules]]\ncontext = \"work\"\nforge = \"github\"\nrepo = \"acme-corp/web\"\n[rules.config.caps]\nnew_starts_per_pass = 2\n",
            true,
            2,
            "work / Github / acme-corp/web",
        ),
    ];

    for (planning_toml, workflow_extra, two_repos, expected_value, expected_origin) in cases {
        assert_new_starts_resolution(
            planning_toml,
            workflow_extra,
            *two_repos,
            *expected_value,
            expected_origin,
        )?;
    }
    Ok(())
}

#[test]
fn direct_multi_start_preserves_verified_launch_when_later_candidate_fails_start() -> TestResult {
    let mut h = Harness::new(false)?;
    let workflow = fs::read_to_string(h.root.join("workflows.toml"))?;
    fs::write(
        h.root.join("workflows.toml"),
        format!(
            "{workflow}\n[global.caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 3\n"
        ),
    )?;
    h.policy.caps.active_agents = 4;
    h.policy.caps.open_tasks = 6;
    h.policy.caps.active_per_repo = 4;
    h.config()?.configure_policy(&mut h.policy)?;

    let source = Source(four_issue_adapter(&h)?);
    let commands = MultiAgentCommands::default();
    commands.state.borrow_mut().fail_start_for_branch = Some("issue-2-workflow".to_owned());
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let result = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    );
    assert!(result.is_err(), "expected second candidate start failure");
    let state = h.store.load_state()?.ok_or("state")?;
    assert!(
        state
            .planning()
            .executions
            .get("acme-corp/service#1")
            .is_some_and(|execution| execution.verified),
        "first candidate verified execution must survive second candidate failure"
    );
    assert!(
        !state
            .planning()
            .executions
            .contains_key("acme-corp/service#2"),
        "failed unsubmitted second candidate must not persist an execution"
    );
    assert_eq!(
        state
            .decisions()
            .iter()
            .filter(
                |decision| decision.status() == agent_supervisor_store::store::DecisionStatus::Sent
            )
            .count(),
        1
    );
    Ok(())
}
