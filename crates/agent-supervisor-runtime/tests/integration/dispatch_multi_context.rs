use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_config::Permission;
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, CommitSha, ConsumptionUnit, EventId, ExternalId, Forge, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestKey, PullRequestNumber, PullRequestState, RepositoryId,
    SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};
use agent_supervisor_planning::{Reason, budget::BudgetPolicy};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{HerdrError, HerdrSnapshot},
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    run::{
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies,
        WakeupDispatcher,
        dispatch::{DispatchCommand, WorkflowDispatcher},
        run_pass_with_planning,
        sources::RunSources,
    },
    webhook::WebhookRouteTarget,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition,
    RunMode, StateStore,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

const WORK_REPO: &str = "acme-corp/service";
const PERSONAL_REPO: &str = "me/app";
const WORK_CHECKOUT: &str = "/tmp/work/service";
const PERSONAL_CHECKOUT: &str = "/tmp/personal/app";

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dispatch-multi-ctx-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("prompts"))?;
        Ok(Self(dir))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn now() -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse("2026-12-15T14:00:00Z")?)
}

struct OkCodexbar;

impl CodexbarRunner for OkCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("unused".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../tests/fixtures/codexbar/codex_usage_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(
        &self,
        _provider: Provider,
        _window: GuardWindow,
    ) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}

struct StaticAdapter(AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct SessionEntry {
    workspace_id: String,
    terminal_id: String,
    pane_id: String,
    repo: String,
    branch: String,
    checkout_path: String,
    agent: Option<String>,
    status: String,
    seq: u64,
}

#[derive(Default)]
struct MultiRepoState {
    next_id: usize,
    sessions: Vec<SessionEntry>,
    prompts: Vec<(String, String)>,
}

struct MultiRepoCommands {
    repo_by_checkout: BTreeMap<String, String>,
    state: RefCell<MultiRepoState>,
}

impl MultiRepoCommands {
    fn new(mappings: &[(&str, &str)]) -> Self {
        Self {
            repo_by_checkout: mappings
                .iter()
                .map(|(checkout, repo)| ((*checkout).to_owned(), (*repo).to_owned()))
                .collect(),
            state: RefCell::new(MultiRepoState::default()),
        }
    }

    fn prompts(&self) -> Vec<(String, String)> {
        self.state.borrow().prompts.clone()
    }

    fn herdr_snapshot_json(&self) -> Value {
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

    fn create_worktree(&self, words: &[&str]) -> Value {
        let branch = words
            .windows(2)
            .find(|pair| pair.first() == Some(&"--branch"))
            .and_then(|pair| pair.get(1))
            .copied()
            .unwrap_or("issue-1-workflow");
        let cwd = words
            .windows(2)
            .find(|pair| pair.first() == Some(&"--cwd"))
            .and_then(|pair| pair.get(1))
            .copied()
            .unwrap_or(WORK_CHECKOUT);
        let repo = self
            .repo_by_checkout
            .get(cwd)
            .cloned()
            .unwrap_or_else(|| WORK_REPO.to_owned());
        let mut state = self.state.borrow_mut();
        state.next_id += 1;
        let id = state.next_id;
        let workspace_id = format!("w{id}");
        let terminal_id = format!("term-{id}");
        let pane_id = format!("pane-{id}");
        let checkout_path = format!("{cwd}/.worktrees/{branch}");
        state.sessions.push(SessionEntry {
            workspace_id: workspace_id.clone(),
            terminal_id,
            pane_id: pane_id.clone(),
            repo,
            branch: branch.to_owned(),
            checkout_path,
            agent: None,
            status: "idle".to_owned(),
            seq: 1,
        });
        json!({
            "result": {
                "type": "worktree_created",
                "workspace": {"workspace_id": workspace_id},
                "root_pane": {"pane_id": pane_id},
            }
        })
    }
}

impl HerdrSource for MultiRepoCommands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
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
                    "issue_key": format!("{}#{number}", session.repo),
                    "repository": session.repo,
                }))
            })
            .collect();
        let working = agents
            .iter()
            .filter(|agent| agent.get("status") == Some(&json!("working")))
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
                "idle": 0,
                "working": working,
                "blocked": 0,
                "done": 0,
                "unknown": 0,
            },
            "agents": agents,
            "active_issue_sessions": active_issue_sessions,
        }))
        .map_err(HerdrError::InvalidJson)
    }
}

impl DispatchCommand for MultiRepoCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => Ok(self.herdr_snapshot_json()),
            ("herdr", ["worktree", "create", ..]) => Ok(self.create_worktree(&words)),
            ("herdr", ["agent", "start", pane_id, ..]) => {
                let kind = words
                    .windows(2)
                    .find(|pair| pair.first() == Some(&"--kind"))
                    .and_then(|pair| pair.get(1))
                    .copied()
                    .unwrap_or("codex");
                let mut state = self.state.borrow_mut();
                if let Some(session) = state.sessions.iter_mut().find(|s| s.pane_id == *pane_id) {
                    session.agent = Some(kind.to_owned());
                }
                Ok(json!({"result": {}}))
            }
            ("herdr", ["agent", "prompt", pane_id, prompt, ..]) => {
                let mut state = self.state.borrow_mut();
                let repo = state
                    .sessions
                    .iter_mut()
                    .find(|s| s.pane_id == *pane_id)
                    .map(|session| {
                        session.seq += 1;
                        "working".clone_into(&mut session.status);
                        session.repo.clone()
                    })
                    .unwrap_or_default();
                state.prompts.push((repo, (*prompt).to_owned()));
                Ok(json!({"result": {}}))
            }
            ("gh", ["issue", "view", number, "--repo", repo, ..]) => Ok(json!({
                "number": number.parse::<u64>().unwrap_or(1),
                "title": format!("Task {number}"),
                "body": format!("Body for {repo}#{number}"),
                "url": format!("https://github.com/{repo}/issues/{number}"),
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        match (program, words.as_slice()) {
            (
                "git",
                [
                    "-C",
                    checkout,
                    "config",
                    "--local",
                    "--get",
                    "remote.origin.url",
                ],
            ) => {
                let repo = self
                    .repo_by_checkout
                    .get(*checkout)
                    .cloned()
                    .or_else(|| {
                        self.state
                            .borrow()
                            .sessions
                            .iter()
                            .find(|session| session.checkout_path == *checkout)
                            .map(|session| session.repo.clone())
                    })
                    .ok_or_else(|| RunError::WakeupDispatch {
                        message: format!("unknown checkout {checkout}"),
                    })?;
                Ok(format!("git@github.com:{repo}.git"))
            }
            ("git", ["-C", checkout, "worktree", "list", "--porcelain", "-z"]) => Ok(format!(
                "worktree {checkout}\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0branch refs/heads/main\0\0"
            )),
            ("git", ["-C", checkout, "branch", "--show-current"]) => {
                let branch = self
                    .state
                    .borrow()
                    .sessions
                    .iter()
                    .find(|session| session.checkout_path == *checkout)
                    .map_or_else(|| "main".to_owned(), |session| session.branch.clone());
                Ok(branch)
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture text command {program} {words:?}"),
            }),
        }
    }
}

fn github_ticket(
    repo: &str,
    number: u64,
    assignee: Option<&str>,
    updated_at: &Timestamp,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(format!("{repo}-{number}"))?,
        key: TicketKey::parse(format!("{repo}#{number}"))?,
        title: NonEmptyText::parse(format!("Issue {number}"))?,
        state: TicketState::parse("open")?,
        updated_at: updated_at.clone(),
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
        scheduling: SchedulingMetadata {
            author: assignee.map(ToOwned::to_owned),
            assignees: assignee.into_iter().map(ToOwned::to_owned).collect(),
            labels: Vec::new(),
            created_at: Some(updated_at.clone()),
            complete: true,
            ..SchedulingMetadata::default()
        },
    })?)
}

fn github_adapter(at: &Timestamp, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            1,
            Some(4999),
            Some(5000),
            None,
        )?,
        partial_errors: Vec::new(),
        pull_requests: Vec::new(),
        tickets,
    })?)
}

fn write_prompt_fixtures(root: &Path) -> TestResult {
    fs::write(
        root.join("prompts/work-generic.md"),
        "WORK_GENERIC {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(
        root.join("prompts/work-bot.md"),
        "WORK_BOT_PROMPT {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(
        root.join("prompts/personal-generic.md"),
        "PERSONAL_GENERIC {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(
        root.join("prompts/personal-bot.md"),
        "PERSONAL_BOT_PROMPT {{ticket.id}} in {{repo}}.",
    )?;
    Ok(())
}

fn workflow_definitions(personal_assigned: bool) -> String {
    let personal_when = if personal_assigned {
        "when = [\"assigned\"]\n"
    } else {
        ""
    };
    format!(
        r#"version = 1
skills = ["implement", "tdd"]

[caps]
active_agents = 4
open_tasks = 8
active_per_repo = 2
new_starts_per_pass = 3

[workflows.work_flow.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 80
action = "agent"
prompt = "prompts/work-generic.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]

[workflows.work_flow.steps.wait_ci]
on = ["ci_passed"]
priority = 0
action = "wait"

[workflows.personal_flow.steps.start]
on = ["ticket_ready"]
{personal_when}priority = 70
action = "agent"
prompt = "prompts/personal-generic.md"
skills = ["tdd"]
variables = ["repo", "ticket.id"]

[workflows.personal_flow.steps.ci_agent]
on = ["ci_passed"]
priority = 10
action = "agent"
prompt = "prompts/personal-generic.md"
skills = ["tdd"]
variables = ["repo", "ticket.id"]
"#
    )
}

fn two_context_config(personal_assigned: bool) -> String {
    format!(
        r#"{}
[contexts.work]
bot = "work-bot"
workflows = ["work_flow"]
[contexts.work.caps]
active_per_repo = 2

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"
[contexts.work.repositories."{WORK_REPO}".bots."work-bot"]
permissions = ["publish"]
[contexts.work.repositories."{WORK_REPO}".bots."work-bot".steps.work_flow.start]
prompt = "prompts/work-bot.md"

[contexts.personal]
bot = "personal-bot"
workflows = ["personal_flow"]
[contexts.personal.caps]
active_per_repo = 1

[contexts.personal.repositories."{PERSONAL_REPO}"]
forge = "github"
checkout = "{PERSONAL_CHECKOUT}"
policy = "trusted"
user = "personal-bot"
[contexts.personal.repositories."{PERSONAL_REPO}".bots."personal-bot".steps.personal_flow.start]
prompt = "prompts/personal-bot.md"
"#,
        workflow_definitions(personal_assigned)
    )
}

fn assert_two_context_policy(sources: &RunSources) -> TestResult {
    let work_id = RepositoryId::parse(WORK_REPO)?;
    let personal_id = RepositoryId::parse(PERSONAL_REPO)?;
    assert_eq!(sources.webhook_routing.active_context, None);
    assert_eq!(
        sources
            .planning
            .repositories
            .get(&work_id)
            .and_then(|rule| rule.active_cap),
        Some(2)
    );
    assert_eq!(
        sources
            .planning
            .repositories
            .get(&personal_id)
            .and_then(|rule| rule.active_cap),
        Some(1)
    );
    assert_eq!(
        sources
            .planning
            .workflow_resolutions
            .get(&work_id)
            .map(|res| res.resolved.permissions.clone()),
        Some(vec![Permission::Publish])
    );
    assert_eq!(
        sources
            .planning
            .workflow_resolutions
            .get(&personal_id)
            .map(|res| res.resolved.permissions.clone()),
        Some(Vec::new())
    );
    Ok(())
}

fn assert_two_context_pass_result(
    report: &agent_supervisor_runtime::run::RunReport,
    prompts: &[(String, String)],
    state: &MachineState,
) -> TestResult {
    assert_eq!(report.sent_decisions.len(), 3);
    let plan = report.plan.as_ref().ok_or("plan")?;
    let personal_second = plan
        .items
        .iter()
        .find(|item| item.candidate.work_id == format!("{PERSONAL_REPO}#11"))
        .ok_or("second personal issue")?;
    assert_eq!(personal_second.reason, Reason::RepositoryCapacity);

    assert_eq!(prompts.len(), 3);
    let work_prompts: Vec<_> = prompts
        .iter()
        .filter(|(repo, _)| repo == WORK_REPO)
        .map(|(_, prompt)| prompt.as_str())
        .collect();
    let personal_prompts: Vec<_> = prompts
        .iter()
        .filter(|(repo, _)| repo == PERSONAL_REPO)
        .map(|(_, prompt)| prompt.as_str())
        .collect();
    assert_eq!(work_prompts.len(), 2);
    assert!(
        work_prompts
            .iter()
            .all(|p| p.starts_with("WORK_BOT_PROMPT ") && p.contains(WORK_REPO))
    );
    assert_eq!(personal_prompts.len(), 1);
    let expected_personal_prompt = format!(
        "PERSONAL_BOT_PROMPT \n```text\n{PERSONAL_REPO}#10\n```\n in \n```text\n{PERSONAL_REPO}\n```\n."
    );
    assert_eq!(
        personal_prompts.first().copied(),
        Some(expected_personal_prompt.as_str())
    );

    assert_eq!(
        state
            .planning()
            .executions
            .get(&format!("{WORK_REPO}#1"))
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("work_flow", "start"))
    );
    assert_eq!(
        state
            .planning()
            .executions
            .get(&format!("{PERSONAL_REPO}#10"))
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("personal_flow", "start"))
    );
    Ok(())
}

#[test]
fn dispatches_two_repositories_in_two_contexts_with_own_workflows_caps_and_bots_in_one_pass()
-> TestResult {
    let tmp = TempRoot::new("two-contexts-one-pass")?;
    write_prompt_fixtures(&tmp.0)?;
    fs::write(tmp.0.join("config.toml"), two_context_config(true))?;

    let mut sources = RunSources::load_file(&tmp.0.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    assert_two_context_policy(&sources)?;

    let store = StateStore::new(tmp.0.join("state"), RunMode::Live);
    let baseline_at = Timestamp::parse("2026-12-15T13:55:00Z")?;
    let t0 = now()?;
    let t1 = Timestamp::parse("2026-12-15T14:01:00Z")?;
    let t2 = Timestamp::parse("2026-12-15T14:02:00Z")?;
    let t3 = Timestamp::parse("2026-12-15T14:03:00Z")?;
    let empty_adapter = github_adapter(&baseline_at, Vec::new())?;
    let adapter = github_adapter(
        &t3,
        vec![
            github_ticket(WORK_REPO, 1, Some("work-bot"), &t0)?,
            github_ticket(WORK_REPO, 2, Some("work-bot"), &t1)?,
            github_ticket(PERSONAL_REPO, 10, Some("personal-bot"), &t2)?,
            github_ticket(PERSONAL_REPO, 11, Some("personal-bot"), &t3)?,
        ],
    )?;
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: MultiRepoCommands::new(&[
            (WORK_CHECKOUT, WORK_REPO),
            (PERSONAL_CHECKOUT, PERSONAL_REPO),
        ]),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };

    let _ = run_pass_with_planning(
        &store,
        baseline_at,
        &dispatcher.commands,
        &[&StaticAdapter(empty_adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &store,
        t3,
        &dispatcher.commands,
        &[&StaticAdapter(adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    let state = store.load_state()?.ok_or("state")?;
    assert_two_context_pass_result(&report, &dispatcher.commands.prompts(), &state)
}

#[test]
fn per_context_bot_enforces_assigned_condition_without_cross_context_leak() -> TestResult {
    let tmp = TempRoot::new("bot-isolation")?;
    write_prompt_fixtures(&tmp.0)?;
    let config = two_context_config(true).replace("user = \"personal-bot\"", "user = \"work-bot\"");
    fs::write(tmp.0.join("config.toml"), config)?;

    let mut sources = RunSources::load_file(&tmp.0.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;

    let store = StateStore::new(tmp.0.join("state"), RunMode::Live);
    let baseline_at = Timestamp::parse("2026-12-15T13:55:00Z")?;
    let t0 = now()?;
    let empty_adapter = github_adapter(&baseline_at, Vec::new())?;
    let adapter = github_adapter(
        &t0,
        vec![github_ticket(PERSONAL_REPO, 10, Some("work-bot"), &t0)?],
    )?;
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: MultiRepoCommands::new(&[(PERSONAL_CHECKOUT, PERSONAL_REPO)]),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };

    let _ = run_pass_with_planning(
        &store,
        baseline_at,
        &dispatcher.commands,
        &[&StaticAdapter(empty_adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    let err = run_pass_with_planning(
        &store,
        t0,
        &dispatcher.commands,
        &[&StaticAdapter(adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )
    .err()
    .ok_or("expected wrong context bot to fail assigned condition")?;
    assert!(
        err.to_string()
            .contains("unmet workflow condition \"assigned\""),
        "{err}"
    );
    assert!(dispatcher.commands.prompts().is_empty());
    Ok(())
}

#[test]
fn single_context_configuration_behaves_unchanged() -> TestResult {
    let tmp = TempRoot::new("single-context-compat")?;
    write_prompt_fixtures(&tmp.0)?;
    fs::write(
        tmp.0.join("config.toml"),
        format!(
            r#"{}
[contexts.work]
bot = "work-bot"
workflows = ["work_flow"]

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"
[contexts.work.repositories."{WORK_REPO}".bots."work-bot"]
permissions = ["publish"]
[contexts.work.repositories."{WORK_REPO}".bots."work-bot".steps.work_flow.start]
prompt = "prompts/work-bot.md"
"#,
            workflow_definitions(true)
        ),
    )?;

    let mut sources = RunSources::load_file(&tmp.0.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;

    assert_eq!(
        sources.webhook_routing.active_context.as_deref(),
        Some("work")
    );
    let work_id = RepositoryId::parse(WORK_REPO)?;
    assert_eq!(
        sources
            .planning
            .workflow_resolutions
            .get(&work_id)
            .map(|res| res.resolved.permissions.clone()),
        Some(vec![Permission::Publish])
    );

    let store = StateStore::new(tmp.0.join("state"), RunMode::Live);
    let baseline_at = Timestamp::parse("2026-12-15T13:55:00Z")?;
    let t0 = now()?;
    let empty_adapter = github_adapter(&baseline_at, Vec::new())?;
    let adapter = github_adapter(
        &t0,
        vec![github_ticket(WORK_REPO, 1, Some("work-bot"), &t0)?],
    )?;
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: MultiRepoCommands::new(&[(WORK_CHECKOUT, WORK_REPO)]),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };

    let _ = run_pass_with_planning(
        &store,
        baseline_at,
        &dispatcher.commands,
        &[&StaticAdapter(empty_adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &store,
        t0,
        &dispatcher.commands,
        &[&StaticAdapter(adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    let prompts = dispatcher.commands.prompts();
    assert_eq!(prompts.len(), 1);
    let (_, prompt) = prompts.first().ok_or("prompt")?;
    assert!(prompt.contains("WORK_BOT_PROMPT"), "{prompt}");
    Ok(())
}

#[test]
fn context_without_bot_uses_generic_prompt_and_does_not_inherit_other_context_bot() -> TestResult {
    let tmp = TempRoot::new("context-without-bot")?;
    write_prompt_fixtures(&tmp.0)?;
    fs::write(
        tmp.0.join("config.toml"),
        format!(
            r#"{}
[contexts.work]
bot = "work-bot"
workflows = ["work_flow"]

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"

[contexts.personal]
workflows = ["personal_flow"]

[contexts.personal.repositories."{PERSONAL_REPO}"]
forge = "github"
checkout = "{PERSONAL_CHECKOUT}"
policy = "trusted"
user = "owner"
[contexts.personal.repositories."{PERSONAL_REPO}".bots."personal-bot".steps.personal_flow.start]
prompt = "prompts/personal-bot.md"
"#,
            workflow_definitions(false)
        ),
    )?;

    let mut sources = RunSources::load_file(&tmp.0.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;

    let store = StateStore::new(tmp.0.join("state"), RunMode::Live);
    let baseline_at = Timestamp::parse("2026-12-15T13:55:00Z")?;
    let t0 = now()?;
    let empty_adapter = github_adapter(&baseline_at, Vec::new())?;
    let adapter = github_adapter(
        &t0,
        vec![github_ticket(PERSONAL_REPO, 10, Some("owner"), &t0)?],
    )?;
    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.clone().ok_or("dispatch config")?,
        commands: MultiRepoCommands::new(&[(PERSONAL_CHECKOUT, PERSONAL_REPO)]),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };

    let _ = run_pass_with_planning(
        &store,
        baseline_at,
        &dispatcher.commands,
        &[&StaticAdapter(empty_adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    let report = run_pass_with_planning(
        &store,
        t0,
        &dispatcher.commands,
        &[&StaticAdapter(adapter)],
        &OkCodexbar,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);
    let prompts = dispatcher.commands.prompts();
    assert_eq!(prompts.len(), 1);
    let (_, prompt) = prompts.first().ok_or("prompt")?;
    assert!(prompt.contains("PERSONAL_GENERIC"), "{prompt}");
    assert!(!prompt.contains("PERSONAL_BOT_PROMPT"), "{prompt}");
    Ok(())
}

fn make_ci_passed_decision(
    id: &str,
    repo: &str,
    number: u64,
    at: &Timestamp,
) -> Result<DecisionRecord, Box<dyn Error>> {
    let pr = PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse(repo)?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse("PR")?,
        author: ActorId::parse("author")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?,
        updated_at: at.clone(),
        ci_runs: vec![CiRun::new(
            ExternalId::parse(format!("ci-{number}"))?,
            NonEmptyText::parse("test")?,
            1,
            CiStatus::Completed,
            Some(CiConclusion::Success),
            Some(at.clone()),
        )?],
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    let event = EventId::CiRun {
        pr: PullRequestKey::new(Forge::Github, pr.repository().clone(), pr.number()),
        ci_id: ExternalId::parse(format!("ci-{number}"))?,
        attempt: NonZeroU32::MIN,
        conclusion: CiConclusion::Success,
    };
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ci_passed")?,
        vec![event],
        NonEmptyText::parse("Green CI")?,
        at.clone(),
    )?)
}

#[test]
fn multi_context_recovery_silences_green_ci_per_repository_context() -> TestResult {
    let tmp = TempRoot::new("multi-context-recovery")?;
    write_prompt_fixtures(&tmp.0)?;
    fs::write(tmp.0.join("config.toml"), two_context_config(true))?;

    let sources = RunSources::load_file(&tmp.0.join("config.toml"))?;
    let store = StateStore::new(tmp.0.join("state"), RunMode::Live);
    let t0 = now()?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());

    let work_decision = make_ci_passed_decision("green-work", WORK_REPO, 1, &t0)?;
    let personal_decision = make_ci_passed_decision("green-personal", PERSONAL_REPO, 2, &t0)?;
    let unobserved_decision = make_ci_passed_decision("green-other", "other/unmanaged", 3, &t0)?;
    let work_id = work_decision.id().clone();
    let personal_id = personal_decision.id().clone();
    let other_id = unobserved_decision.id().clone();
    state.insert_pending_decision(work_decision)?;
    state.insert_pending_decision(personal_decision)?;
    state.insert_pending_decision(unobserved_decision)?;

    let dispatcher = WorkflowDispatcher {
        config: sources.dispatch.ok_or("dispatch config")?,
        commands: MultiRepoCommands::new(&[
            (WORK_CHECKOUT, WORK_REPO),
            (PERSONAL_CHECKOUT, PERSONAL_REPO),
        ]),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("busy lock".into());
    };
    dispatcher.recover(&lock, &mut state, &t0)?;

    assert_eq!(
        state.find_decision(&work_id).ok_or("work")?.status(),
        DecisionStatus::Obsolete
    );
    assert_eq!(
        state
            .find_decision(&personal_id)
            .ok_or("personal")?
            .status(),
        DecisionStatus::Pending
    );
    assert_eq!(
        state.find_decision(&other_id).ok_or("other")?.status(),
        DecisionStatus::Pending
    );
    Ok(())
}

#[test]
fn mixed_dispatched_and_webhook_only_contexts_route_each_context_to_its_own_webhook() -> TestResult
{
    let tmp = TempRoot::new("mixed-webhook-routing")?;
    write_prompt_fixtures(&tmp.0)?;
    fs::write(
        tmp.0.join("config.toml"),
        format!(
            r#"{}
[webhooks.work_bot]
url_env = "WORK_WEBHOOK_URL"
secret_env = "WORK_WEBHOOK_SECRET"

[webhooks.personal_bot]
url_env = "PERSONAL_WEBHOOK_URL"
secret_env = "PERSONAL_WEBHOOK_SECRET"

[contexts.work]
webhook = "work_bot"
bot = "work-bot"
workflows = ["work_flow"]

[contexts.work.repositories."{WORK_REPO}"]
forge = "github"
checkout = "{WORK_CHECKOUT}"
policy = "trusted"
user = "work-bot"

[contexts.personal]
webhook = "personal_bot"

[contexts.personal.repositories."{PERSONAL_REPO}"]
forge = "github"
"#,
            workflow_definitions(true)
        ),
    )?;

    let mut sources = RunSources::load_file(&tmp.0.join("config.toml"))?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;

    assert_eq!(sources.webhook_routing.active_context, None);
    let t0 = now()?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = MultiRepoCommands::new(&[]).read_snapshot()?;
    let work_decision = make_ci_passed_decision("d-work", WORK_REPO, 1, &t0)?;
    let personal_decision = make_ci_passed_decision("d-personal", PERSONAL_REPO, 2, &t0)?;

    assert_eq!(
        sources
            .webhook_routing
            .resolve_decision_target(&work_decision, &state, &herdr)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );
    assert_eq!(
        sources
            .webhook_routing
            .resolve_decision_target(&personal_decision, &state, &herdr)?,
        WebhookRouteTarget::Named {
            context: "personal".to_owned(),
            destination: "personal_bot".to_owned(),
        }
    );
    Ok(())
}
