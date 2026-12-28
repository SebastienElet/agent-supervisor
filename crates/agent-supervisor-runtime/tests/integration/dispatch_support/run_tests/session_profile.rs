use std::cell::RefCell;

use agent_supervisor_domain::{AdapterId, AdapterResult, NonEmptyText, RepositoryId, Timestamp};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use agent_supervisor_store::{
    derive_decision_id,
    planning::Execution,
    store::{DecisionKind, DecisionRecord, DecisionStatus, RunLockAcquisition},
};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::dispatch_support::{REPO, SHA, WORK};

#[derive(Default)]
struct ProfileSessionState {
    next_id: usize,
    sessions: Vec<ProfileSession>,
    local_head: String,
    pr_head: String,
    pr_head_responses: std::collections::VecDeque<String>,
    check_keys: std::collections::VecDeque<Option<String>>,
}

struct ProfileSession {
    workspace_id: String,
    terminal_id: String,
    pane_id: String,
    branch: String,
    checkout_path: String,
    agent: Option<String>,
    status: String,
    seq: u64,
    completion_seq: Option<u64>,
}

struct ProfileCommands {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    state: RefCell<ProfileSessionState>,
}

impl Default for ProfileCommands {
    fn default() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            state: RefCell::new(ProfileSessionState {
                local_head: SHA.to_owned(),
                pr_head: SHA.to_owned(),
                ..ProfileSessionState::default()
            }),
        }
    }
}

impl ProfileCommands {
    fn with_idle_issue_one() -> Self {
        let commands = Self::default();
        commands.state.borrow_mut().sessions.push(ProfileSession {
            workspace_id: "w1".to_owned(),
            terminal_id: "term-1".to_owned(),
            pane_id: "pane-1".to_owned(),
            branch: "issue-1-workflow".to_owned(),
            checkout_path: "/tmp/acme-corp/service/issue-1-workflow".to_owned(),
            agent: Some("codex".to_owned()),
            status: "idle".to_owned(),
            seq: 1,
            completion_seq: None,
        });
        commands.state.borrow_mut().next_id = 1;
        commands
    }

    fn prompts_for_pane(&self, pane_id: &str) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|arg| arg == "prompt")
                    && args.get(2).is_some_and(|arg| arg == pane_id)
            })
            .count()
    }

    fn total_prompts(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr" && args.get(1).is_some_and(|arg| arg == "prompt")
            })
            .count()
    }

    fn total_starts(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(program, args)| {
                program == "herdr" && args.get(1).is_some_and(|arg| arg == "start")
            })
            .count()
    }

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
            .filter_map(|session| {
                let agent = session.agent.as_deref()?;
                Some(json!({
                    "terminal_id": session.terminal_id,
                    "pane_id": session.pane_id,
                    "agent": agent,
                    "agent_status": session.status,
                    "state_change_seq": session.seq,
                    "completion_seq": session.completion_seq,
                }))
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
        state.sessions.push(ProfileSession {
            workspace_id: workspace_id.clone(),
            terminal_id: format!("term-{id}"),
            pane_id: pane_id.clone(),
            branch: branch.to_owned(),
            checkout_path: format!("/tmp/acme-corp/service/{branch}"),
            agent: None,
            status: "idle".to_owned(),
            seq: 1,
            completion_seq: None,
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
        let session = state
            .sessions
            .iter_mut()
            .find(|session| session.pane_id == pane)
            .ok_or_else(|| RunError::WakeupDispatch {
                message: format!("unknown pane {pane}"),
            })?;
        session.agent = Some(kind.to_owned());
        Ok(json!({"result": {}}))
    }

    fn prompt_agent(&self, pane_id: &str) -> Result<Value, RunError> {
        let mut state = self.state.borrow_mut();
        let session = state
            .sessions
            .iter_mut()
            .find(|session| session.pane_id == pane_id)
            .ok_or_else(|| RunError::WakeupDispatch {
                message: format!("unknown pane {pane_id}"),
            })?;
        session.seq += 1;
        "working".clone_into(&mut session.status);
        Ok(json!({"result": {}}))
    }

    fn gh_command(&self, words: &[&str]) -> Result<Value, RunError> {
        match words {
            ["pr", "view", ..] => {
                let mut state = self.state.borrow_mut();
                let head = state
                    .pr_head_responses
                    .pop_front()
                    .unwrap_or_else(|| state.pr_head.clone());
                Ok(json!({
                    "headRefOid": head,
                    "headRefName": "issue-1-workflow",
                    "number": 7,
                    "title": "Fix work",
                    "body": "PR body",
                    "url": format!("https://github.com/{REPO}/pull/7"),
                    "baseRefName": "main",
                    "author": {"login": "work-bot"},
                }))
            }
            ["api", ..] => {
                let mut state = self.state.borrow_mut();
                let key = state
                    .check_keys
                    .pop_front()
                    .unwrap_or_else(|| Some("test".to_owned()));
                Ok(json!({
                    "name": key,
                    "head_sha": SHA,
                    "status": "completed",
                    "conclusion": "failure",
                    "output": {"summary": "test failed: assertion mismatch"},
                }))
            }
            ["pr", "list", ..] => Ok(json!([])),
            ["issue", "view", number, ..] => Ok(json!({
                "number": number.parse::<u64>().unwrap_or(1),
                "title": format!("Implement issue {number}"),
                "body": format!("Neutral task body for issue {number}"),
                "url": format!("https://github.com/{REPO}/issues/{number}"),
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected gh fixture command {words:?}"),
            }),
        }
    }
}

impl agent_supervisor_runtime::run::HerdrSource for ProfileCommands {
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
                    "completion_seq": session.completion_seq,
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

impl DispatchCommand for ProfileCommands {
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
            ("herdr", ["workspace", "close", workspace_id]) => {
                self.state
                    .borrow_mut()
                    .sessions
                    .retain(|session| session.workspace_id != *workspace_id);
                Ok(json!({"result": {"type": "ok"}}))
            }
            ("herdr", ["agent", "start", ..]) => self.start_agent(&words),
            ("herdr", ["agent", "prompt", pane_id, ..]) => self.prompt_agent(pane_id),
            ("gh", _) => self.gh_command(&words),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected profile fixture command {program} {words:?}"),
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
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => {
                Ok(self.state.borrow().local_head.clone())
            }
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected profile text command {program} {words:?}"),
            }),
        }
    }
}

fn write_profiled_ci_and_ticket_config(
    h: &mut Harness,
    model: &str,
    exclude_ci_check_keys: bool,
) -> TestResult {
    fs::write(
        h.root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(h.root.join("prompts/fix_ci.md"), "Fix CI for {{repo}}.")?;
    let exclude_line = if exclude_ci_check_keys {
        "exclude_ci_check_keys = [\"advisory\"]\n"
    } else {
        ""
    };
    let config = format!(
        r#"version = 1
skills = ["implement", "tdd"]

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 3
new_starts_per_pass = 1

[profiles.worker]
harness = "codex"
model = {model:?}
provider_pool = "codex"

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
profile = "worker"
prompt = "prompts/start.md"
variables = ["repo", "ticket.id", "ticket.title", "ticket.description"]

[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
profile = "worker"
prompt = "prompts/fix_ci.md"
variables = ["repo", "pr.title", "pr.description", "pr.head"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"
bot = "work-bot"
user = "work-bot"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
{exclude_line}workflows = ["ticket"]
"#
    );
    fs::write(h.root.join("config.toml"), config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    h.policy.caps.active_agents = 3;
    h.policy.caps.active_per_repo = 3;
    h.policy.caps.new_starts_per_pass = 1;
    for rule in h.policy.repositories.values_mut() {
        rule.active_cap = Some(3);
    }
    Ok(())
}

fn adapter_with_pr_and_second_ticket(
    base: &AdapterResult,
    ci_status: &str,
    ci_conclusion: Option<&str>,
    include_second_ticket: bool,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(base)?;
    if include_second_ticket {
        let mut second = value.pointer("/tickets/0").ok_or("ticket 0")?.clone();
        *second.get_mut("id").ok_or("id")? = json!("work-item-2");
        *second.get_mut("key").ok_or("key")? = json!(format!("{REPO}#2"));
        *second.get_mut("title").ok_or("title")? = json!("Lower priority ticket");
        *second.get_mut("has_open_pull_request").ok_or("pr flag")? = json!(false);
        if let Some(scheduling) = second.get_mut("scheduling").and_then(Value::as_object_mut) {
            scheduling.insert("linked_pull_requests".to_owned(), json!([]));
        }
        value
            .pointer_mut("/tickets")
            .and_then(Value::as_array_mut)
            .ok_or("tickets")?
            .push(second);
    }
    let first = value.pointer_mut("/tickets/0").ok_or("ticket 0")?;
    *first.get_mut("has_open_pull_request").ok_or("pr flag")? = json!(true);
    if let Some(scheduling) = first.get_mut("scheduling").and_then(Value::as_object_mut) {
        scheduling.insert(
            "linked_pull_requests".to_owned(),
            json!([format!("github:{REPO}#7")]),
        );
    }
    let run = value
        .pointer_mut("/pull_requests/0/ci_runs/0")
        .ok_or("ci run")?;
    *run.get_mut("status").ok_or("status")? = json!(ci_status);
    *run.get_mut("conclusion").ok_or("conclusion")? =
        ci_conclusion.map_or(Value::Null, |c| json!(c));
    Ok(serde_json::from_value(value)?)
}

fn seed_incompatible_session_state(h: &Harness, mode: &str) -> TestResult {
    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy lock".into());
    };
    let mut state = lock.load_state()?.ok_or("baseline state")?;
    state.planning_mut().profiled_work.insert(WORK.to_owned());
    if mode == "mismatched_profile" {
        let mut other_profile = h
            .policy
            .workflow_resolutions
            .get(&RepositoryId::parse(REPO)?)
            .and_then(|res| res.profile("ticket", "fix_ci"))
            .ok_or("profile")?;
        other_profile.definition.model = Some("qwen3-coder".to_owned());
        state.planning_mut().executions.insert(
            WORK.to_owned(),
            Execution {
                profile: Some(other_profile),
                decision_id: "prior-start-1".to_owned(),
                workflow: "ticket".to_owned(),
                step: "start".to_owned(),
                terminal_id: "term-1".to_owned(),
                before_seq: 1,
                before_completion: None,
                submitted: true,
                verified: true,
                expects_pr: true,
                completion: None,
            },
        );
    }
    lock.save_state(&state)?;
    lock.release()?;
    Ok(())
}

fn assert_incompatible_session_case(mode: &str) -> TestResult {
    let mut h = Harness::new(true)?;
    write_profiled_ci_and_ticket_config(&mut h, "gpt-5", false)?;
    let initial_adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let baseline = Source(adapter_with_pr_and_second_ticket(
        &initial_adapter,
        "in_progress",
        None,
        false,
    )?);
    let failing_with_second = Source(adapter_with_pr_and_second_ticket(
        &initial_adapter,
        "completed",
        Some("failure"),
        true,
    )?);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: ProfileCommands::with_idle_issue_one(),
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
        &[&baseline],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    seed_incompatible_session_state(&h, mode)?;

    let pass1 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&failing_with_second],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let plan1 = pass1.plan.as_ref().ok_or("pass1 plan")?;
    assert!(
        plan1
            .items
            .iter()
            .any(|item| item.candidate.work_id == WORK && item.reason == Reason::Selected),
        "{mode}: expected {WORK} selected on pass 1"
    );
    assert!(
        plan1.items.iter().any(|item| {
            item.candidate.work_id == format!("{REPO}#2") && item.reason == Reason::PassCapacity
        }),
        "{mode}: expected lower-priority ticket in PASS_CAPACITY on pass 1"
    );
    assert!(pass1.sent_decisions.is_empty(), "{mode}");
    assert_eq!(dispatcher.commands.prompts_for_pane("pane-1"), 0, "{mode}");
    let state_after_pass1 = h.store.load_state()?.ok_or("state after pass 1")?;
    let ci_decision = state_after_pass1
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "ci_failure")
        .ok_or("ci_failure decision")?;
    assert_eq!(
        ci_decision.status(),
        DecisionStatus::AwaitingHuman,
        "{mode}"
    );
    assert!(
        ci_decision
            .transitions()
            .last()
            .and_then(|transition| transition.reason())
            .is_some_and(|reason| {
                reason
                    .as_str()
                    .contains("existing session profile is incompatible or unverified")
            }),
        "{mode}"
    );

    let pass2 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:04:00Z")?,
        &dispatcher.commands,
        &[&failing_with_second],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(dispatcher.commands.prompts_for_pane("pane-1"), 0, "{mode}");
    assert_eq!(pass2.sent_decisions.len(), 1, "{mode}");
    assert_eq!(dispatcher.commands.total_prompts(), 1, "{mode}");
    Ok(())
}

#[test]
fn incompatible_or_unverified_session_parks_in_awaiting_human_and_unblocks_next_candidate()
-> TestResult {
    for mode in ["missing_execution", "mismatched_profile"] {
        assert_incompatible_session_case(mode)?;
    }
    Ok(())
}

#[test]
fn prepare_worktree_opening_unverified_session_parks_decision_without_prompt() -> TestResult {
    let mut h = Harness::new(false)?;
    write_profiled_ci_and_ticket_config(&mut h, "gpt-5", false)?;
    h.state.planning_mut().profiled_work.insert(WORK.to_owned());
    let commands = Commands {
        worktrees: "worktree /tmp/worktrees/service/issue-1-workflow\0HEAD abc\0branch refs/heads/issue-1-workflow\0\0"
            .to_owned(),
        creation: json!({"result":{"type":"worktree_opened","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
        ..Commands::default()
    };
    commands.exists.set(false);
    commands.has_agent.set(true);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let lock = h.lock()?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut h.state,
        &h.batch,
        &[h.candidate.clone()],
        &h.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .all(|(_, args)| args.get(1).is_none_or(|arg| arg != "prompt"))
    );
    let persisted = lock.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id().as_str() == h.candidate.id)
        .ok_or("decision")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    Ok(())
}

fn assert_early_pre_submit_exit_case(mode: &str) -> TestResult {
    let mut h = Harness::new(true)?;
    write_profiled_ci_and_ticket_config(&mut h, "gpt-5", mode == "scope_skip")?;
    let initial_adapter = h.state.adapter(AdapterId::Github).ok_or("adapter")?.clone();
    let baseline = Source(adapter_with_pr_and_second_ticket(
        &initial_adapter,
        "in_progress",
        None,
        false,
    )?);
    let failing = Source(adapter_with_pr_and_second_ticket(
        &initial_adapter,
        "completed",
        Some("failure"),
        false,
    )?);
    let commands = ProfileCommands::default();
    match mode {
        "stale_local_head" => commands.state.borrow_mut().local_head = "b".repeat(40),
        "scope_skip" => commands
            .state
            .borrow_mut()
            .check_keys
            .extend([Some("test".to_owned()), Some("advisory".to_owned())]),
        "remote_head_changed" => commands.state.borrow_mut().pr_head_responses.extend([
            SHA.to_owned(),
            SHA.to_owned(),
            "b".repeat(40),
        ]),
        _ => {}
    }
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
        &[&baseline],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let pass1 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&failing],
        &Quota,
        &dispatcher,
        &policies,
    );
    if mode == "remote_head_changed" {
        assert!(pass1.is_err(), "{mode}");
    } else {
        assert!(pass1?.sent_decisions.is_empty(), "{mode}");
    }
    assert_eq!(dispatcher.commands.total_starts(), 0, "{mode}");
    assert_eq!(dispatcher.commands.total_prompts(), 0, "{mode}");
    let state_after_pass1 = h.store.load_state()?.ok_or("state after pass 1")?;
    assert!(
        !state_after_pass1.planning().profiled_work.contains(WORK),
        "{mode}"
    );
    if mode == "stale_local_head" {
        assert!(
            dispatcher.commands.state.borrow().sessions.is_empty(),
            "stale_local_head must not leave an empty workspace open"
        );
        assert!(
            state_after_pass1
                .decisions()
                .iter()
                .any(|decision| decision.status() == DecisionStatus::AwaitingHuman),
            "stale_local_head must park the unaligned CI decision in awaiting_human"
        );
        return Ok(());
    }

    SHA.clone_into(&mut dispatcher.commands.state.borrow_mut().local_head);
    SHA.clone_into(&mut dispatcher.commands.state.borrow_mut().pr_head);
    let pass2 = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:04:00Z")?,
        &dispatcher.commands,
        &[&failing],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass2.sent_decisions.len(), 1, "{mode}");
    assert_eq!(dispatcher.commands.total_starts(), 1, "{mode}");
    assert_eq!(dispatcher.commands.total_prompts(), 1, "{mode}");
    Ok(())
}

#[test]
fn early_skip_or_error_before_submit_does_not_leave_untracked_profiled_agent() -> TestResult {
    for mode in ["stale_local_head", "scope_skip", "remote_head_changed"] {
        assert_early_pre_submit_exit_case(mode)?;
    }
    Ok(())
}

fn configure_review_only_workflow(h: &mut Harness) -> TestResult {
    fs::write(h.root.join("prompts/review.md"), "Review {{repo}}.")?;
    let config = r#"version = 1
skills = ["code-review"]

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 3
new_starts_per_pass = 1

[profiles.worker]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"

[workflows.review.steps.review]
on = ["review_requested"]
priority = 100
action = "agent"
profile = "worker"
prompt = "prompts/review.md"
variables = ["repo"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"
bot = "work-bot"
user = "work-bot"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
workflows = ["review"]
"#;
    fs::write(h.root.join("config.toml"), config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}

#[test]
fn parked_review_with_incompatible_session_profile_is_not_auto_resumed() -> TestResult {
    let mut h = Harness::new(true)?;
    configure_review_only_workflow(&mut h)?;

    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    let pr_obj = adapter_value
        .pointer_mut("/pull_requests/0")
        .and_then(Value::as_object_mut)
        .ok_or("pull request")?;
    pr_obj.insert("author".to_owned(), json!("contributor"));
    pr_obj.insert("requested_reviewers".to_owned(), json!(["work-bot"]));
    *adapter_value
        .pointer_mut("/pull_requests/0/ci_runs")
        .ok_or("ci_runs")? = json!([]);
    *adapter_value
        .pointer_mut("/tickets/0/has_open_pull_request")
        .ok_or("has_open_pull_request")? = json!(true);
    let source = Source(serde_json::from_value(adapter_value)?);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: ProfileCommands::with_idle_issue_one(),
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

    let RunLockAcquisition::Acquired(lock) = h.store.try_acquire_run_lock()? else {
        return Err("busy lock".into());
    };
    let mut state = lock.load_state()?.ok_or("state")?;
    let pr = source.0.pull_requests().first().ok_or("pr")?.clone();
    let review_id = derive_decision_id(
        &DecisionKind::parse("review_requested")?,
        std::slice::from_ref(&pr.head_event_id()),
    )?;
    if state.active_decision(&review_id).is_none() {
        state.insert_pending_decision(DecisionRecord::new_pending(
            review_id.clone(),
            DecisionKind::parse("review_requested")?,
            vec![pr.head_event_id()],
            NonEmptyText::parse("Review requested")?,
            Timestamp::parse("2026-12-15T14:00:00Z")?,
        )?)?;
    }
    state.await_decision_human(
        &review_id,
        Timestamp::parse("2026-12-15T14:01:00Z")?,
        NonEmptyText::parse(
            "existing session profile is incompatible or unverified; human review required",
        )?,
    )?;
    lock.save_state(&state)?;
    lock.release()?;

    let pass = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:02:00Z")?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(pass.sent_decisions.is_empty());
    let persisted = h.store.load_state()?.ok_or("persisted state")?;
    let review = persisted
        .decisions()
        .iter()
        .find(|decision| decision.id() == &review_id)
        .ok_or("review decision")?;
    assert_eq!(review.status(), DecisionStatus::AwaitingHuman);
    assert_eq!(dispatcher.commands.total_prompts(), 0);
    Ok(())
}
