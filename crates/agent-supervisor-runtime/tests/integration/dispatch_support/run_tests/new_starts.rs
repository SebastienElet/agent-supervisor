use std::cell::RefCell;

use agent_supervisor_domain::NonEmptyText;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::run::dispatch::DispatchCommand;
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DeliveryChannel, MachineState, RunMode,
};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::dispatch_support::REPO;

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
    completion_seq: Option<u64>,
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
                    "completion_seq": session.completion_seq,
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
    let config = fs::read_to_string(h.root.join("config.toml"))?;
    fs::write(
        h.root.join("config.toml"),
        format!(
            "{config}\n[caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 3\n"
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
    for session in &dispatcher.commands.state.borrow().sessions {
        let launch = state
            .planning()
            .session_cleanups
            .get(&session.terminal_id)
            .and_then(|record| record.launch.as_ref())
            .ok_or("missing workspace provenance")?;
        assert_eq!(launch.workspace.as_str(), session.workspace_id);
        assert_eq!(launch.root_pane.as_str(), session.pane_id);
        assert_eq!(launch.branch, session.branch);
    }
    Ok(())
}

#[test]
fn recent_wakeup_allows_multiple_ticket_starts_without_restarting_active_or_limited_tickets()
-> TestResult {
    start_other_tickets("2026-12-15T14:02:00Z")
}

#[test]
fn a_ticket_at_its_start_limit_does_not_reserve_another_tickets_slot() -> TestResult {
    start_other_tickets("2026-12-15T14:12:00Z")
}

fn start_other_tickets(at: &str) -> TestResult {
    let mut h = Harness::new(false)?;
    h.policy.caps.active_agents = 3;
    h.policy.caps.active_per_repo = 3;
    h.policy.caps.open_tasks = 6;
    h.policy.caps.new_starts_per_pass = 2;
    let mut adapter = serde_json::to_value(four_issue_adapter(&h)?)?;
    *adapter
        .pointer_mut("/tickets/1/scheduling/priority")
        .ok_or("priority")? = json!("P0");
    let source = Source(serde_json::from_value(adapter)?);
    let queued_at = now()?;
    let mut state = MachineState::empty(RunMode::Live, queued_at.clone());
    state.upsert_adapter(source.0.clone());
    for (index, ticket) in source.0.tickets().iter().enumerate().skip(1) {
        let attempts = if index == 1 { 3 } else { 1 };
        for attempt in 0..attempts {
            let id = DecisionId::parse(format!("start-{index}-{attempt}"))?;
            state.insert_pending_decision(DecisionRecord::new_pending(
                id.clone(),
                DecisionKind::parse("issue_start")?,
                vec![ticket.event_id()],
                NonEmptyText::parse("Start ticket")?,
                queued_at.clone(),
            )?)?;
            if index == 1 {
                state.mark_decision_sent_via(&id, queued_at.clone(), DeliveryChannel::Direct)?;
                state.mark_direct_decision_completed(
                    &id,
                    queued_at.clone(),
                    NonEmptyText::parse("Session ended")?,
                )?;
            }
        }
    }
    let lock = h.lock()?;
    lock.save_state(&state)?;
    lock.release()?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: MultiAgentCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher
        .commands
        .state
        .borrow_mut()
        .sessions
        .push(MultiSession {
            workspace_id: "existing-workspace".to_owned(),
            terminal_id: "existing-terminal".to_owned(),
            pane_id: "existing-pane".to_owned(),
            branch: "issue-1-workflow".to_owned(),
            checkout_path: h.root.join("existing-checkout").display().to_string(),
            agent: Some("codex".to_owned()),
            status: "working".to_owned(),
            seq: 1,
            completion_seq: None,
        });
    let policies = RunPolicies {
        wakeup: h.policy.wakeup.with_max_wakeups_per_hour(12)?,
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let report = run_pass_with_planning(
        &h.store,
        Timestamp::parse(at)?,
        &dispatcher.commands,
        &[&source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(
        report.wakeup_deferral.is_none(),
        "{:?}",
        report.wakeup_deferral
    );
    assert!(report.created_decisions.is_empty());
    assert_eq!(
        report.sent_decisions,
        [
            DecisionId::parse("start-2-0")?,
            DecisionId::parse("start-3-0")?
        ]
    );
    assert_eq!(dispatcher.commands.start_count(), 2);
    assert_eq!(dispatcher.commands.prompt_count(), 2);
    assert_eq!(report.counters.wakeups, 1);
    Ok(())
}

#[test]
fn a_stopped_agent_with_unreadable_output_leaves_the_start_slot_for_another_ticket() -> TestResult {
    let mut h = Harness::new(false)?;
    let path = h.root.join("config.toml");
    let config = fs::read_to_string(&path)?;
    fs::write(
        &path,
        format!(
            r#"
{config}
[profiles.claude]
harness = "claude"
provider_pool = "claude"

[profiles.codex]
harness = "codex"
provider_pool = "codex"

[provider_pools.claude]
quota = "none"

[defaults.steps.ticket.start]
profiles = ["claude", "codex"]
"#
        ),
    )?;
    h.config()?.configure_policy(&mut h.policy)?;
    h.policy.caps.new_starts_per_pass = 1;
    let mut adapter = serde_json::to_value(four_issue_adapter(&h)?)?;
    let tickets = adapter
        .get_mut("tickets")
        .and_then(Value::as_array_mut)
        .ok_or("tickets")?;
    tickets.truncate(2);
    *adapter
        .pointer_mut("/tickets/0/scheduling/priority")
        .ok_or("priority")? = json!("P0");
    let source = Source(serde_json::from_value(adapter)?);
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: MultiAgentCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher
        .commands
        .state
        .borrow_mut()
        .sessions
        .push(MultiSession {
            workspace_id: "existing-workspace".to_owned(),
            terminal_id: "existing-terminal".to_owned(),
            pane_id: "existing-pane".to_owned(),
            branch: "issue-1-workflow".to_owned(),
            checkout_path: h.root.join("existing-checkout").display().to_string(),
            agent: Some("codex".to_owned()),
            status: "idle".to_owned(),
            seq: 2,
            completion_seq: Some(1),
        });
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    for at in ["2026-12-15T14:00:00Z", "2026-12-15T14:02:00Z"] {
        let report = run_pass_with_planning(
            &h.store,
            Timestamp::parse(at)?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        if at.ends_with("02:00Z") {
            let plan = report.plan.ok_or("plan")?;
            let stopped = plan
                .items
                .iter()
                .find(|item| item.candidate.work_id == format!("{REPO}#1"))
                .ok_or("stopped ticket")?;
            assert_eq!(stopped.reason, Reason::Blocked);
            assert!(stopped.skipped_profiles.is_empty());
            let selected = plan
                .items
                .iter()
                .find(|item| item.reason == Reason::Selected)
                .ok_or("selected ticket")?;
            assert_eq!(selected.candidate.work_id, format!("{REPO}#2"));
            assert_eq!(selected.provider_pool.as_deref(), Some("claude"));
            assert_eq!(report.sent_decisions.len(), 1);
        }
    }
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    Ok(())
}

fn source_with_pending_comments(
    h: &Harness,
) -> Result<(Source, Vec<DecisionId>), Box<dyn std::error::Error>> {
    let mut adapter = serde_json::to_value(four_issue_adapter(h)?)?;
    let tickets = adapter
        .get_mut("tickets")
        .and_then(Value::as_array_mut)
        .ok_or("tickets")?;
    for (index, ticket) in tickets.iter_mut().enumerate().skip(1) {
        *ticket.get_mut("comments").ok_or("comments")? = json!([{
            "id": format!("comment-{index}"),
            "author": "reviewer",
            "created_at": now()?,
            "updated_at": now()?,
        }]);
    }
    *adapter
        .pointer_mut("/tickets/3/scheduling/priority")
        .ok_or("deferred ticket priority")? = json!("P3");
    let source = Source(serde_json::from_value(adapter)?);
    let mut state = MachineState::empty(RunMode::Live, now()?);
    state.upsert_adapter(source.0.clone());
    let mut comment_ids = Vec::new();
    for ticket in source.0.tickets().iter().skip(1) {
        let event = ticket.event_ids().pop().ok_or("comment event")?;
        let kind = DecisionKind::parse("ticket_comment")?;
        let id = agent_supervisor_store::derive_decision_id(&kind, std::slice::from_ref(&event))?;
        state.insert_pending_decision(DecisionRecord::new_pending(
            id.clone(),
            kind,
            vec![event],
            NonEmptyText::parse("New ticket comment")?,
            now()?,
        )?)?;
        comment_ids.push(id);
    }
    let lock = h.lock()?;
    lock.save_state(&state)?;
    lock.release()?;
    Ok((source, comment_ids))
}

fn source_with_resumed_ticket_comment(
    adapter: &agent_supervisor_domain::AdapterResult,
) -> Result<Source, Box<dyn std::error::Error>> {
    let mut with_new_comment = serde_json::to_value(adapter)?;
    *with_new_comment
        .pointer_mut("/tickets/3/comments")
        .ok_or("ticket 4 comments")? = json!([
        {
            "id": "comment-3",
            "author": "reviewer",
            "created_at": now()?,
            "updated_at": now()?,
        },
        {
            "id": "comment-3-resume",
            "author": "reviewer",
            "created_at": "2026-12-15T14:13:00Z",
            "updated_at": "2026-12-15T14:13:00Z",
        }
    ]);
    Ok(Source(serde_json::from_value(with_new_comment)?))
}

#[test]
fn unresolved_ticket_comments_allow_multiple_starts_in_one_pass() -> TestResult {
    let mut h = Harness::new(false)?;
    let config_path = h.root.join("config.toml");
    let config = fs::read_to_string(&config_path)?.replace(", \"resume\"", "");
    fs::write(
        &config_path,
        format!(
            "{config}\n[caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 3\n"
        ),
    )?;
    h.policy.caps.active_agents = 4;
    h.policy.caps.open_tasks = 6;
    h.policy.caps.active_per_repo = 4;
    h.config()?.configure_policy(&mut h.policy)?;
    let (source, comment_ids) = source_with_pending_comments(&h)?;
    let dispatcher = WorkflowDispatcher {
        config: h.config()?,
        commands: MultiAgentCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let mut policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    let pass = |at, policies: &RunPolicies| -> Result<_, Box<dyn std::error::Error>> {
        Ok(run_pass_with_planning(
            &h.store,
            Timestamp::parse(at)?,
            &dispatcher.commands,
            &[&source],
            &Quota,
            &dispatcher,
            policies,
        )?)
    };
    let report = pass("2026-12-15T14:02:00Z", &policies)?;
    let plan = report.plan.ok_or("plan")?;
    for id in &comment_ids {
        assert!(report.obsoleted_decisions.contains(id));
        assert!(!report.pending_decisions.contains(id));
    }
    assert_eq!(report.sent_decisions.len(), 3);
    assert_eq!(report.created_decisions.len(), 4);
    assert!(
        report
            .sent_decisions
            .iter()
            .all(|id| report.created_decisions.contains(id))
    );
    assert_eq!(report.counters.wakeups, 1);
    assert_eq!(dispatcher.commands.start_count(), 3);
    let deferred = plan
        .items
        .iter()
        .find(|item| item.reason == Reason::PassCapacity)
        .ok_or("deferred start")?;
    assert_eq!(deferred.candidate.work_id, format!("{REPO}#4"));
    let state = h.store.load_state()?.ok_or("state")?;
    for id in &report.created_decisions {
        assert_eq!(
            state
                .active_decision(id)
                .ok_or("start decision")?
                .kind()
                .as_str(),
            "issue_start"
        );
    }

    let config = fs::read_to_string(&config_path)?;
    fs::write(
        config_path,
        format!(
            "{config}\n[workflows.ticket.steps.resume]\non = [\"resume\"]\npriority = 10\naction = \"agent\"\nprompt = \"prompts/start.md\"\nvariables = [\"repo\", \"ticket.id\", \"ticket.description\", \"pr.head\"]\n"
        ),
    )?;
    dispatcher.config.configure_policy(&mut policies.planning)?;
    let resumed_source = source_with_resumed_ticket_comment(&source.0)?;
    let next = run_pass_with_planning(
        &h.store,
        Timestamp::parse("2026-12-15T14:14:00Z")?,
        &dispatcher.commands,
        &[&resumed_source],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(next.created_decisions.len(), 1);
    let resume_id = next.created_decisions.first().ok_or("resume comment")?;
    assert_eq!(next.sent_decisions, std::slice::from_ref(resume_id));
    assert!(next.plan.ok_or("plan")?.items.iter().any(|item| {
        item.candidate.id == deferred.candidate.id && item.reason == Reason::Blocked
    }));
    let sessions = &dispatcher.commands.state.borrow().sessions;
    let branches: std::collections::BTreeSet<_> =
        sessions.iter().map(|session| &session.branch).collect();
    assert_eq!(branches.len(), 4);
    assert_eq!(dispatcher.commands.start_count(), 4);
    Ok(())
}

struct NewStartsCase<'a> {
    global_caps: &'a str,
    context_caps: &'a str,
    service_caps: &'a str,
    web_caps: Option<&'a str>,
    expected_value: usize,
    expected_origin: &'a str,
}

fn assert_new_starts_resolution(case: &NewStartsCase<'_>) -> TestResult {
    use agent_supervisor_planning::budget::BudgetPolicy;
    use agent_supervisor_runtime::run::sources::RunSources;

    let h = Harness::new(false)?;
    let web_section = case.web_caps.map_or_else(String::new, |caps| {
        format!(
            r#"
[contexts.work.repositories."acme-corp/web"]
forge = "github"
checkout = "/tmp/acme-corp/web"
{caps}
"#
        )
    });
    let config_toml = format!(
        r#"version = 1
skills = ["implement", "tdd"]
{}
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
[contexts.work]
bot = "work-bot"
{}
[contexts.work.repositories."acme-corp/service"]
forge = "github"
checkout = "/tmp/acme-corp/service"
{}
{web_section}
"#,
        case.global_caps, case.context_caps, case.service_caps,
    );
    fs::write(h.root.join("config.toml"), config_toml)?;

    let mut sources = RunSources::load_file(&h.root.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    assert_eq!(
        sources.planning.caps.new_starts_per_pass, case.expected_value,
        "global={:?} context={:?} service={:?} web={:?}",
        case.global_caps, case.context_caps, case.service_caps, case.web_caps,
    );
    assert_eq!(
        sources.planning.effective_new_starts_per_pass_origin(),
        case.expected_origin,
        "global={:?} context={:?} service={:?} web={:?}",
        case.global_caps,
        case.context_caps,
        case.service_caps,
        case.web_caps,
    );
    Ok(())
}

#[test]
fn dispatch_honors_planning_caps_context_and_repo_overrides_and_default() -> TestResult {
    let cases = [
        NewStartsCase {
            global_caps: "",
            context_caps: "",
            service_caps: "",
            web_caps: None,
            expected_value: 1,
            expected_origin: "default",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 3\n",
            context_caps: "",
            service_caps: "",
            web_caps: None,
            expected_value: 3,
            expected_origin: "global.caps",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 4\n",
            context_caps: "[contexts.work.caps]\nnew_starts_per_pass = 2\n",
            service_caps: "",
            web_caps: None,
            expected_value: 2,
            expected_origin: "contexts.work",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 4\n",
            context_caps: "[contexts.work.caps]\nnew_starts_per_pass = 2\n",
            service_caps: "[contexts.work.repositories.\"acme-corp/service\".caps]\nnew_starts_per_pass = 3\n",
            web_caps: None,
            expected_value: 3,
            expected_origin: "contexts.work.repositories.acme-corp/service",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 1\n",
            context_caps: "",
            service_caps: "",
            web_caps: None,
            expected_value: 1,
            expected_origin: "global.caps",
        },
        NewStartsCase {
            global_caps: "[caps]\nnew_starts_per_pass = 4\n",
            context_caps: "",
            service_caps: "",
            web_caps: Some(
                "[contexts.work.repositories.\"acme-corp/web\".caps]\nnew_starts_per_pass = 2\n",
            ),
            expected_value: 2,
            expected_origin: "contexts.work.repositories.acme-corp/web",
        },
    ];

    for case in &cases {
        assert_new_starts_resolution(case)?;
    }
    Ok(())
}

#[test]
fn direct_multi_start_preserves_verified_launch_when_later_candidate_fails_start() -> TestResult {
    let mut h = Harness::new(false)?;
    let config = fs::read_to_string(h.root.join("config.toml"))?;
    fs::write(
        h.root.join("config.toml"),
        format!(
            "{config}\n[caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = 3\n"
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
