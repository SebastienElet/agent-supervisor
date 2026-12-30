use std::{
    cell::{Cell, RefCell},
    error::Error,
    fs,
    path::PathBuf,
};

use agent_supervisor_collect::linear::parse_response as parse_linear_response;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    Forge, PartialErrorScope, ProviderPoolPolicy, PullRequest, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::{Reason, budget::BudgetPolicy};
use agent_supervisor_process::herdr::{HerdrError, HerdrSnapshot};
use agent_supervisor_runtime::{
    inspection::read_snapshot_at,
    observations::Observations,
    run::{
        DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies, RunStatus,
        dispatch::{DispatchCommand, WorkflowDispatcher},
        run_pass_with_planning,
        sources::{RunSources, SourceOverrides},
    },
};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};
use serde_json::{Value, json};

use super::{
    dispatch_support::{
        TestResult,
        harness::{Quota, TempRoot},
        minute_ts,
    },
    *,
};

const DEMO_REPO: &str = "demo/repo";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[derive(Clone)]
enum PrViewBehavior {
    Head(String),
    MissingHead,
    ForgeError(String),
}

struct DemoCommands {
    pr_view: RefCell<PrViewBehavior>,
    fail_herdr_worktree: Cell<bool>,
    calls: RefCell<Vec<(String, Vec<String>)>>,
    sessions: RefCell<Vec<(String, String, String, String)>>,
    next_id: Cell<u64>,
    prompted_branches: RefCell<Vec<String>>,
}

impl DemoCommands {
    const fn new(pr_view: PrViewBehavior) -> Self {
        Self {
            pr_view: RefCell::new(pr_view),
            fail_herdr_worktree: Cell::new(false),
            calls: RefCell::new(Vec::new()),
            sessions: RefCell::new(Vec::new()),
            next_id: Cell::new(1),
            prompted_branches: RefCell::new(Vec::new()),
        }
    }

    fn herdr_snapshot_response(&self) -> Value {
        let sessions = self.sessions.borrow();
        let workspaces: Vec<Value> = sessions
            .iter()
            .map(|(ws, _, _, branch)| {
                json!({"workspace_id": ws, "worktree": {"checkout_path": format!("/tmp/worktrees/demo/{branch}")}})
            })
            .collect();
        let panes: Vec<Value> = sessions
            .iter()
            .map(|(ws, term, pane, _)| {
                json!({"workspace_id": ws, "terminal_id": term, "pane_id": pane})
            })
            .collect();
        let agents: Vec<Value> = sessions
            .iter()
            .map(|(_, term, pane, branch)| {
                let prompted = self.prompted_branches.borrow().contains(branch);
                json!({
                    "terminal_id": term,
                    "pane_id": pane,
                    "agent": "codex",
                    "agent_status": if prompted { "working" } else { "idle" },
                    "state_change_seq": if prompted { 2 } else { 1 },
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

    fn pr_view_response(&self) -> Result<Value, RunError> {
        match self.pr_view.borrow().clone() {
            PrViewBehavior::Head(sha) => Ok(json!({
                "number": 1,
                "title": "Agent pushing updates",
                "body": "PR body",
                "url": "https://github.com/demo/repo/pull/1",
                "headRefOid": sha,
                "headRefName": "feat/pr-1",
                "baseRefName": "main",
                "author": {"login": "work-bot"},
            })),
            PrViewBehavior::MissingHead => Ok(json!({
                "number": 1,
                "title": "Agent pushing updates",
                "body": "PR body",
                "url": "https://github.com/demo/repo/pull/1",
                "headRefName": "feat/pr-1",
                "baseRefName": "main",
                "author": {"login": "work-bot"},
            })),
            PrViewBehavior::ForgeError(message) => Err(RunError::WakeupDispatch { message }),
        }
    }

    fn set_pr_head(&self, sha: &str) {
        *self.pr_view.borrow_mut() = PrViewBehavior::Head(sha.to_owned());
    }

    fn prompt_count(&self) -> usize {
        self.prompted_branches.borrow().len()
    }
}

impl HerdrSource for DemoCommands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let sessions = self.sessions.borrow();
        let agents: Vec<Value> = sessions
            .iter()
            .map(|(ws, term, pane, branch)| {
                let issue_key = branch.strip_suffix("-workflow").map(str::to_owned);
                json!({
                    "terminal_id": term,
                    "workspace_id": ws,
                    "tab_id": format!("tab-{ws}"),
                    "pane_id": pane,
                    "agent": "codex",
                    "status": "working",
                    "focused": false,
                    "revision": 1,
                    "state_change_seq": 2,
                    "completion_seq": Value::Null,
                    "issue_key": issue_key,
                    "repository": DEMO_REPO,
                })
            })
            .collect();
        let active_issues: Vec<String> = sessions
            .iter()
            .filter_map(|(_, _, _, branch)| branch.strip_suffix("-workflow").map(str::to_owned))
            .collect();
        serde_json::from_value(json!({
            "schema_version": 1,
            "herdr_version": "0.9.5",
            "protocol": 22,
            "counters": {
                "workspaces": sessions.len(),
                "tabs": sessions.len(),
                "panes": sessions.len(),
                "agents": sessions.len(),
                "idle": 0,
                "working": sessions.len(),
                "blocked": 0,
                "done": 0,
                "unknown": 0,
            },
            "agents": agents,
            "active_issue_sessions": active_issues,
        }))
        .map_err(HerdrError::InvalidJson)
    }
}

impl DispatchCommand for DemoCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => Ok(self.herdr_snapshot_response()),
            ("herdr", ["worktree", "create", ..]) => {
                if self.fail_herdr_worktree.get() {
                    return Err(RunError::WakeupDispatch {
                        message: "herdr daemon unavailable".to_owned(),
                    });
                }
                let branch = words
                    .windows(2)
                    .find_map(|pair| match pair {
                        ["--branch", value] => Some(*value),
                        _ => None,
                    })
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: "missing --branch".to_owned(),
                    })?;
                let id = self.next_id.get();
                self.next_id.set(id + 1);
                let ws = format!("w{id}");
                let term = format!("term-{id}");
                let pane = format!("pane-{id}");
                self.sessions.borrow_mut().push((
                    ws.clone(),
                    term,
                    pane.clone(),
                    branch.to_owned(),
                ));
                Ok(json!({
                    "result": {
                        "type": "worktree_created",
                        "workspace": {"workspace_id": ws},
                        "root_pane": {"pane_id": pane},
                    }
                }))
            }
            ("herdr", ["agent", "start", ..]) => Ok(json!({"result": {}})),
            ("herdr", ["agent", "prompt", pane_id, ..]) => {
                let branch = self
                    .sessions
                    .borrow()
                    .iter()
                    .find(|(_, _, pane, _)| pane == pane_id)
                    .map(|(_, _, _, branch)| branch.clone())
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown pane {pane_id}"),
                    })?;
                self.prompted_branches.borrow_mut().push(branch);
                Ok(json!({"result": {}}))
            }
            ("gh", ["pr", "view", ..]) => self.pr_view_response(),
            ("gh", ["pr", "list", ..]) => Ok(json!([])),
            ("linear", ["api", ..]) => Ok(json!({
                "data": {
                    "issue": {
                        "identifier": "DEMO-1",
                        "title": "Independent ticket",
                        "description": "Start DEMO-1 even while PR #1 head moves",
                        "url": "https://linear.app/demo/issue/DEMO-1",
                    }
                }
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("git", ["-C", path, "branch", "--show-current"]) => {
                Ok(path.rsplit('/').next().unwrap_or("main").to_owned())
            }
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => {
                Ok("git@github.com:demo/repo.git".to_owned())
            }
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => {
                Ok("worktree /tmp/demo/repo\0HEAD abc\0branch refs/heads/main\0\0".to_owned())
            }
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture text command {program} {words:?}"),
            }),
        }
    }
}

type DemoEnv = (
    TempRoot,
    StateStore,
    WorkflowDispatcher<DemoCommands>,
    RunPolicies,
);

fn setup_demo_env(
    label: &str,
    active_cap: usize,
    commands: DemoCommands,
) -> Result<DemoEnv, Box<dyn Error>> {
    let root = TempRoot::new(label)?;
    fs::write(
        root.path().join("prompts/start.md"),
        "Start {{ticket.id}} in {{repo}}: {{ticket.title}}",
    )?;
    fs::write(
        root.path().join("prompts/pr.md"),
        "Resume PR {{pr.id}} in {{repo}} at {{pr.head}}",
    )?;
    let config_path = root.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1
skills = ["implement"]

[linear]
team = "DEMO"
workspace = "demo-linear"
assignee_id = "linear-user-1"

[linear.targets]
"DEMO-1" = ["{DEMO_REPO}"]

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned", "open"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.title"]
required_variables = ["ticket.id", "ticket.title"]

[workflows.ticket.steps.resume_pr]
on = ["resume"]
priority = 90
action = "agent"
prompt = "prompts/pr.md"
skills = ["implement"]
variables = ["repo", "pr.id", "pr.head"]
required_variables = ["pr.id", "pr.head"]

[contexts.work]
bot = "work-bot"

[contexts.work.repositories."{DEMO_REPO}"]
forge = "github"
checkout = "/tmp/demo/repo"
policy = "assigned"
user = "linear-user-1"
workflows = ["ticket"]
"#
        ),
    )?;
    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let mut policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };
    policies.planning.caps.active_agents = active_cap;
    policies.planning.caps.active_per_repo = active_cap;
    for rule in policies.planning.repositories.values_mut() {
        rule.active_cap = Some(active_cap);
    }
    let dispatch_config = sources.dispatch.clone().ok_or("expected dispatch config")?;
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let store = StateStore::new(PathBuf::from(root.path()).join("state"), RunMode::Live);
    Ok((root, store, dispatcher, policies))
}

fn github_pr_adapter(
    head_sha: &str,
    comment_count: usize,
    at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut comments = Vec::new();
    for idx in 1..=comment_count {
        comments.push(json!({
            "id": format!("c-{idx}"),
            "author": "reviewer",
            "created_at": "2026-12-15T14:01:00Z",
            "updated_at": "2026-12-15T14:01:00Z"
        }));
    }
    let pr: PullRequest = serde_json::from_value(json!({
        "forge": "github",
        "repository": DEMO_REPO,
        "number": 1,
        "title": "Agent pushing updates",
        "state": "open",
        "is_draft": false,
        "head_sha": head_sha,
        "author": "work-bot",
        "updated_at": at.as_str(),
        "ci_runs": [],
        "reviews": [],
        "comments": comments,
        "threads": [],
        "tasks": []
    }))?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: vec![pr],
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

fn linear_demo_adapter(
    include_demo_1: bool,
    at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let conn = |nodes| json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}});
    let issues = if include_demo_1 {
        json!([{
            "id": "linear-demo-1",
            "identifier": "DEMO-1",
            "title": "Independent ticket",
            "state": {"type": "unstarted"},
            "createdAt": "2026-12-15T14:00:00Z",
            "updatedAt": "2026-12-15T14:01:00Z",
            "priority": 2,
            "description": "Start DEMO-1 even while PR #1 head moves",
            "creator": {"id": "linear-user-1"},
            "assignee": {"id": "linear-user-1"},
            "labels": conn(json!([])),
            "comments": conn(json!([]))
        }])
    } else {
        json!([])
    };
    let body = json!({"data": {"issues": conn(issues)}}).to_string();
    Ok(parse_linear_response(&body, at)?)
}

fn assert_demo_inspection_healthy(store: &StateStore, at: &str) -> TestResult {
    let inspection =
        read_snapshot_at(store, Some(at)).map_err(|err| format!("inspection failed: {err}"))?;
    let demo_item = inspection
        .planned
        .items
        .iter()
        .find(|item| item.candidate.work_id == "DEMO-1")
        .ok_or("DEMO-1 item in inspection")?;
    assert!(
        demo_item.candidate.available,
        "DEMO-1 must remain available"
    );
    assert_ne!(demo_item.reason, Reason::Degraded);
    assert!(
        inspection
            .planned
            .items
            .iter()
            .all(|item| item.reason != Reason::Degraded),
        "no candidate may be degraded: {:?}",
        inspection.planned.items
    );
    Ok(())
}

fn assert_moved_head_pass_observations(store: &StateStore) -> TestResult {
    let state = store.load_state()?.ok_or("state")?;
    let pr_decision = state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "pr_comment")
        .ok_or("pr_comment decision")?;
    assert_eq!(pr_decision.status(), DecisionStatus::Pending);
    assert!(
        state
            .planning()
            .executions
            .get("DEMO-1")
            .is_some_and(|exec| exec.verified)
    );
    let observations = Observations::load(store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_ne!(last_pass.outcome, "failed");
    assert_eq!(last_pass.outcome, "evaluated");
    assert!(!last_pass.failed_wakeup);
    assert!(!last_pass.is_failed());
    assert!(
        last_pass
            .errors
            .iter()
            .any(|code| code == "pr_head_changed")
    );
    assert!(
        !last_pass
            .errors
            .iter()
            .any(|code| code == "wakeup_delivery_failed")
    );
    Ok(())
}

fn assert_single_pass_head_moved_case(
    active_cap: usize,
    provider_pool_cap: Option<usize>,
) -> TestResult {
    let (_root, store, dispatcher, mut policies) = setup_demo_env(
        &format!(
            "pr-head-moved-cap-{active_cap}-pool-{}",
            provider_pool_cap.unwrap_or(0)
        ),
        active_cap,
        DemoCommands::new(PrViewBehavior::Head(SHA_B.to_owned())),
    )?;
    if let Some(pool_cap) = provider_pool_cap {
        policies.planning.provider_pools.insert(
            "codex".to_owned(),
            ProviderPoolPolicy {
                active_agents: Some(pool_cap),
                ..ProviderPoolPolicy::default()
            },
        );
    }

    let baseline_gh = Source(github_pr_adapter(SHA_A, 0, minute_ts(14, 0)?)?);
    let baseline_lin = Source(linear_demo_adapter(false, minute_ts(14, 0)?)?);
    let baseline = run_pass_with_planning(
        &store,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline_gh, &baseline_lin],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);

    let active_gh = Source(github_pr_adapter(SHA_A, 1, minute_ts(14, 2)?)?);
    let active_lin = Source(linear_demo_adapter(true, minute_ts(14, 2)?)?);
    let report = run_pass_with_planning(
        &store,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&active_gh, &active_lin],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    assert_eq!(report.status, RunStatus::Evaluated);
    if provider_pool_cap == Some(1) {
        let initial_demo = report
            .plan
            .as_ref()
            .and_then(|plan| {
                plan.items
                    .iter()
                    .find(|item| item.candidate.work_id == "DEMO-1")
            })
            .ok_or("expected DEMO-1 in initial plan")?;
        assert_eq!(initial_demo.reason, Reason::ProviderCapacity);
    }
    assert_eq!(report.sent_decisions.len(), 1, "active_cap={active_cap}");
    assert_eq!(
        *dispatcher.commands.prompted_branches.borrow(),
        vec!["DEMO-1-workflow".to_owned()],
        "active_cap={active_cap}"
    );
    assert!(
        report.partial_errors.iter().any(|err| {
            err.code().map(ErrorCode::as_str) == Some("pr_head_changed")
                && matches!(
                    err.scope(),
                    PartialErrorScope::PullRequest {
                        forge: Forge::Github,
                        repository,
                        number,
                    } if repository.as_str() == DEMO_REPO && number.get() == 1
                )
        }),
        "expected pr_head_changed partial error, got {:?}",
        report.partial_errors
    );

    assert_moved_head_pass_observations(&store)?;
    assert_demo_inspection_healthy(&store, "2026-12-15T14:02:30Z")
}

#[test]
fn moved_pr_head_defers_pr_starts_independent_ticket_and_avoids_degraded_inspection() -> TestResult
{
    assert_single_pass_head_moved_case(1, None)?;
    assert_single_pass_head_moved_case(2, None)?;
    assert_single_pass_head_moved_case(3, Some(1))
}

#[test]
fn two_consecutive_passes_with_moving_pr_head_never_fail_and_trace_distinct_code() -> TestResult {
    let (_root, store, dispatcher, policies) = setup_demo_env(
        "pr-head-moved-two-passes",
        2,
        DemoCommands::new(PrViewBehavior::Head(SHA_B.to_owned())),
    )?;

    let baseline_gh = Source(github_pr_adapter(SHA_A, 0, minute_ts(14, 0)?)?);
    let baseline_lin = Source(linear_demo_adapter(false, minute_ts(14, 0)?)?);
    run_pass_with_planning(
        &store,
        minute_ts(14, 0)?,
        &dispatcher.commands,
        &[&baseline_gh, &baseline_lin],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let pass1_gh = Source(github_pr_adapter(SHA_A, 1, minute_ts(14, 2)?)?);
    let pass1_lin = Source(linear_demo_adapter(true, minute_ts(14, 2)?)?);
    let pass1 = run_pass_with_planning(
        &store,
        minute_ts(14, 2)?,
        &dispatcher.commands,
        &[&pass1_gh, &pass1_lin],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass1.status, RunStatus::Evaluated);
    assert_eq!(pass1.sent_decisions.len(), 1);

    dispatcher.commands.set_pr_head(SHA_C);
    let pass2_gh = Source(github_pr_adapter(SHA_B, 1, minute_ts(14, 15)?)?);
    let pass2_lin = Source(linear_demo_adapter(true, minute_ts(14, 15)?)?);
    let pass2 = run_pass_with_planning(
        &store,
        minute_ts(14, 15)?,
        &dispatcher.commands,
        &[&pass2_gh, &pass2_lin],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(pass2.status, RunStatus::Evaluated);
    assert!(pass2.sent_decisions.is_empty());
    assert_eq!(dispatcher.commands.prompt_count(), 1);
    assert!(
        pass2
            .partial_errors
            .iter()
            .any(|err| err.code().map(ErrorCode::as_str) == Some("pr_head_changed")),
        "pass2 partial_errors: {:?}",
        pass2.partial_errors
    );

    let state = store.load_state()?.ok_or("state")?;
    let pr_decision = state
        .decisions()
        .iter()
        .find(|d| d.kind().as_str() == "pr_comment")
        .ok_or("pr_comment decision")?;
    assert_eq!(pr_decision.status(), DecisionStatus::Pending);

    let observations = Observations::load(store.paths())?;
    assert_eq!(observations.passes.len(), 3);
    for pass in &observations.passes {
        assert_ne!(pass.outcome, "failed", "pass={pass:?}");
        assert!(!pass.failed_wakeup, "pass={pass:?}");
        assert!(!pass.is_failed(), "pass={pass:?}");
        assert!(
            !pass
                .errors
                .iter()
                .any(|code| code == "wakeup_delivery_failed"),
            "pass={pass:?}"
        );
    }
    for deferred_pass in observations.passes.iter().skip(1) {
        assert!(
            deferred_pass
                .errors
                .iter()
                .any(|code| code == "pr_head_changed"),
            "expected pr_head_changed on pass: {deferred_pass:?}"
        );
    }

    assert_demo_inspection_healthy(&store, "2026-12-15T14:15:30Z")
}

#[test]
fn real_forge_missing_head_and_herdr_delivery_failures_keep_fail_closed_behavior() -> TestResult {
    for (label, pr_view, fail_herdr) in [
        (
            "forge_error",
            PrViewBehavior::ForgeError("gh: HTTP 500 internal server error".to_owned()),
            false,
        ),
        ("missing_head", PrViewBehavior::MissingHead, false),
        ("herdr_error", PrViewBehavior::Head(SHA_A.to_owned()), true),
    ] {
        let commands = DemoCommands::new(pr_view);
        commands.fail_herdr_worktree.set(fail_herdr);
        let (_root, store, dispatcher, policies) =
            setup_demo_env(&format!("pr-head-real-fail-{label}"), 2, commands)?;

        let baseline_gh = Source(github_pr_adapter(SHA_A, 0, minute_ts(14, 0)?)?);
        let baseline_lin = Source(linear_demo_adapter(true, minute_ts(14, 0)?)?);
        run_pass_with_planning(
            &store,
            minute_ts(14, 0)?,
            &dispatcher.commands,
            &[&baseline_gh, &baseline_lin],
            &Quota,
            &dispatcher,
            &policies,
        )?;

        let active_gh = Source(github_pr_adapter(SHA_A, 1, minute_ts(14, 2)?)?);
        let active_lin = Source(linear_demo_adapter(true, minute_ts(14, 2)?)?);
        let report = run_pass_with_planning(
            &store,
            minute_ts(14, 2)?,
            &dispatcher.commands,
            &[&active_gh, &active_lin],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        assert_eq!(report.status, RunStatus::Evaluated, "{label}");
        assert!(
            report.partial_errors.iter().any(|err| {
                err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                    == Some("dispatch_failed")
            }),
            "{label}: expected dispatch_failed diagnostic, got {:?}",
            report.partial_errors
        );
        assert!(
            !report.partial_errors.iter().any(|err| {
                err.code().map(agent_supervisor_domain::ErrorCode::as_str)
                    == Some("pr_head_changed")
            }),
            "{label}: must not misclassify as pr_head_changed"
        );
        let persisted = store.load_state()?.ok_or("state")?;
        assert!(
            !persisted
                .planning()
                .executions
                .contains_key("pr:github:demo/repo#1"),
            "{label}: failed PR candidate must not launch"
        );
        assert!(!persisted.planning().retry_after.is_empty(), "{label}");
        if fail_herdr {
            assert_eq!(dispatcher.commands.prompt_count(), 0, "{label}");
        } else {
            assert!(
                persisted
                    .planning()
                    .executions
                    .get("DEMO-1")
                    .is_some_and(|exec| exec.verified),
                "{label}: independent DEMO-1 candidate must start in the same pass"
            );
            assert_eq!(dispatcher.commands.prompt_count(), 1, "{label}");
        }

        let observations = Observations::load(store.paths())?;
        let last_pass = observations.passes.last().ok_or("last pass")?;
        assert_eq!(last_pass.outcome, "evaluated", "{label}");
        assert!(!last_pass.failed_wakeup, "{label}");
        assert!(
            last_pass
                .errors
                .iter()
                .any(|code| code == "dispatch_failed"),
            "{label}: {:?}",
            last_pass.errors
        );

        let inspection = read_snapshot_at(&store, Some("2026-12-15T14:02:30Z"))
            .map_err(|err| format!("inspection failed: {err}"))?;
        assert!(
            !inspection
                .planned
                .items
                .iter()
                .any(|item| item.reason == Reason::Degraded),
            "{label}: per-candidate dispatch error must not degrade supervisor: {:?}",
            inspection.planned.items
        );
    }
    Ok(())
}
