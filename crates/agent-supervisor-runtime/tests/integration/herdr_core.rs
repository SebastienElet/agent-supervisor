use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    ffi::OsString,
    fmt::Write as _,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_supervisor_config::{HerdrRuntime, WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, CommitSha,
    ConsumptionUnit, EventId, ExternalId, HerdrId, NonEmptyText, PullRequest, PullRequestNumber,
    RepositoryId, SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState,
    Timestamp, Tracker,
};
use agent_supervisor_forge::cleanup::{CleanupForgePort, CleanupIssue, CleanupPullRequestSummary};
use agent_supervisor_planning::{
    Candidate, CandidateKind, Dependency, DependencyResolution, Priority, Readiness, Reason,
    StepTrigger,
};
use agent_supervisor_process::{
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrCoreControlAdapter, HerdrSnapshot,
        HerdrSnapshotInput, HerdrWorkspacePort, SnapshotCounters, WorkspaceSummary,
        WorkspaceWorktree,
    },
    route::{
        Agent, CandidateEvaluation, CandidateStatus, GuardCheck, GuardReport, GuardStatus,
        GuardWindow, Provider, RouteDecision, WindowUsage,
    },
};
use agent_supervisor_runtime::{
    cleanup::{CleanupInputs, CleanupPorts, run_with_ports},
    doctor::{
        CheckStatus, DoctorOptions, DoctorProbe,
        probes::{CodexbarHealth, GitCheckoutInfo, HerdrHealth, ProbeCommandOutput},
        run_doctor_with_probe,
    },
    inspection::join_session,
    observations::Observations,
    plan::{PlanPolicy, PlanSnapshot, plan},
    run::{
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies, WakeupBatch,
        WakeupDispatcher, WakeupOutcome,
        dispatch::{CommandRunnerBridge, DispatchCommand, DispatchConfig, WorkflowDispatcher},
        run_pass_with_planning,
        sources::RunSources,
    },
};
use agent_supervisor_store::{
    planning::{Execution, PlanState},
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition,
        RunMode, SqlitePragmas, StateStore,
    },
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

const PR_HEAD_SHA: &str = "1111111111111111111111111111111111111111";
const MOVED_HEAD_SHA: &str = "2222222222222222222222222222222222222222";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "agent-supervisor-herdr-core-{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DispatchFixture {
    config_path: PathBuf,
    repo_root: PathBuf,
    store: StateStore,
    policy: PlanPolicy,
    dispatch: DispatchConfig,
    candidate: Candidate,
    decision: DecisionRecord,
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

fn codex_route() -> RouteDecision {
    RouteDecision {
        agent: Agent::Codex,
        provider: Some(Provider::Codex),
        command: Some(vec!["codex".to_owned()]),
        evaluations: vec![CandidateEvaluation {
            agent: Agent::Codex,
            provider: Provider::Codex,
            status: CandidateStatus::Eligible,
            reason: None,
            windows: vec![WindowUsage {
                name: "weekly".to_owned(),
                used_percent: 25.0,
            }],
            guard: Some(GuardReport {
                status: GuardStatus::Ok,
                checks: vec![GuardCheck {
                    window: GuardWindow::Weekly,
                    exit_code: Some(0),
                    remaining_percent: Some(75.0),
                    reason: None,
                }],
            }),
        }],
    }
}

fn write_core_config(
    config_dir: &Path,
    checkout: &Path,
    runtime: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(
        config_dir.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}. {{ticket.title}} {{pr.head}}",
    )?;
    let config_path = config_dir.join("config.toml");
    let body = format!(
        r#"version = 1

[profiles.codex_default]
harness = "codex"
provider_pool = "codex"
model = "gpt-5.4"

[workflows.ticket.steps.start]
profile = "codex_default"
on = ["ticket_ready", "ci_failed", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
variables = ["repo", "ticket.id", "ticket.title", "pr.head"]
next = {{ pr_opened = "wait" }}

[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"

[contexts.personal]
workflows = ["ticket"]

[contexts.personal.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "assigned"
user = "alice"
herdr_runtime = "{runtime}"
"#,
        checkout.display()
    );
    fs::write(&config_path, body)?;
    Ok(config_path)
}

fn init_git_repo(dir: &Path) -> TestResult {
    fs::create_dir_all(dir)?;
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.name", "Test"],
        vec!["config", "user.email", "test@example.com"],
        vec!["remote", "add", "origin", "git@github.com:acme/service.git"],
        vec!["commit", "--allow-empty", "-m", "init"],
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

fn make_github_issue(number: &str, assignee: Option<&str>) -> Result<Ticket, Box<dyn Error>> {
    let scheduling = SchedulingMetadata {
        assignees: assignee.map(str::to_owned).into_iter().collect(),
        complete: true,
        ..SchedulingMetadata::default()
    };
    Ok(Ticket::new(TicketInput {
        scheduling,
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(number)?,
        key: TicketKey::parse(format!("acme/service#{number}"))?,
        title: NonEmptyText::parse(format!("Issue {number}"))?,
        state: TicketState::parse("open")?,
        updated_at: ts("2026-12-31T10:00:00Z")?,
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?)
}

fn make_candidate(
    id: &str,
    work_id: &str,
    kind: CandidateKind,
    assignees: Vec<&str>,
    active_session: bool,
    blocked: bool,
) -> Result<Candidate, Box<dyn Error>> {
    let dependencies = if blocked {
        vec![Dependency {
            key: "acme/service#1".to_owned(),
            resolution: DependencyResolution::Open,
            forge_lookup: false,
        }]
    } else {
        Vec::new()
    };
    Ok(Candidate {
        id: id.to_owned(),
        work_id: work_id.to_owned(),
        repository: Some(RepositoryId::parse("acme/service")?),
        human_request: None,
        trigger: StepTrigger::default(),
        readiness: Readiness::default(),
        step_score: None,
        kind,
        issue: matches!(kind, CandidateKind::Issue | CandidateKind::LinearIssue),
        resume_authorized: false,
        priority: Priority::default(),
        queued_at: ts("2026-12-31T10:00:00Z")?,
        author: Some("alice".to_owned()),
        assignees: assignees.into_iter().map(str::to_owned).collect(),
        labels: Vec::new(),
        open: true,
        linked_pr: false,
        active_session,
        metadata_complete: true,
        dependencies,
        available: true,
    })
}

#[derive(Clone, Copy)]
enum CoreScenarioMode {
    Normal,
    MissingRuntime,
    DelayedStart,
    UncertainSend,
    MissingStatusAfterSend,
}

struct FakeCoreCommandRunner {
    mode: CoreScenarioMode,
    repo_root: PathBuf,
    worktree_path: PathBuf,
    branch_name: RefCell<String>,
    pr_head_sha: RefCell<String>,
    space_created: RefCell<bool>,
    send_count: RefCell<usize>,
    status_state: RefCell<Option<String>>,
    status_ms: RefCell<u64>,
    turn: RefCell<u64>,
    reported: RefCell<bool>,
    calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl FakeCoreCommandRunner {
    fn new(mode: CoreScenarioMode, repo_root: PathBuf, worktree_path: PathBuf) -> Self {
        Self {
            mode,
            repo_root,
            worktree_path,
            branch_name: RefCell::new("issue-476-workflow".to_owned()),
            pr_head_sha: RefCell::new(PR_HEAD_SHA.to_owned()),
            space_created: RefCell::new(false),
            send_count: RefCell::new(0),
            status_state: RefCell::new(Some("idle".to_owned())),
            status_ms: RefCell::new(1_700_000_000_000),
            turn: RefCell::new(0),
            reported: RefCell::new(true),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn hc_ls_payload(&self) -> Value {
        if !*self.space_created.borrow() {
            return json!({ "terminals": [], "hidden_finished": 0 });
        }
        let status = self.status_state.borrow().clone();
        json!({
            "terminals": [{
                "address": "t7",
                "agent": "codex",
                "cwd": self.worktree_path.to_string_lossy(),
                "state": "live",
                "status": status,
                "turn": *self.turn.borrow()
            }],
            "hidden_finished": 0
        })
    }

    fn hc_get_payload(&self, address: &str) -> Result<Value, RunError> {
        if !*self.space_created.borrow() || address != "t7" {
            return Err(RunError::WakeupDispatch {
                message: format!(
                    r#"hc rejected operation: {{"error":{{"kind":"not_found","message":"no terminal {address}"}}}}"#
                ),
            });
        }
        let status = self
            .status_state
            .borrow()
            .as_ref()
            .map(|state| json!({ "state": state, "app": "codex" }));
        let status_ms = status.as_ref().map(|_| *self.status_ms.borrow());
        Ok(json!({
            "address": "t7",
            "name": null,
            "argv": ["codex", "--no-daemon", "--model", "gpt-5.4"],
            "cwd": self.worktree_path.to_string_lossy(),
            "labels": {
                "herdr.space": "sp7",
                "herdr.tab": "tb7",
                "agent-supervisor.managed": "1",
                "agent-supervisor.harness": "codex",
                "agent-supervisor.name": "acme-service-476",
                "agent-supervisor.checkout": self.worktree_path.to_string_lossy(),
                "agent-supervisor.repo-root": self.repo_root.to_string_lossy()
            },
            "state": "live",
            "status": status,
            "status_ms": status_ms,
            "reported": *self.reported.borrow(),
            "turn": *self.turn.borrow()
        }))
    }

    fn app_ls_payload(&self) -> Value {
        if !*self.space_created.borrow() {
            return json!({ "spaces": [], "recent": [] });
        }
        json!({
            "spaces": [{
                "id": "sp7",
                "name": "acme/service#476",
                "folder": self.worktree_path.to_string_lossy(),
                "machine": null,
                "active": false,
                "tabs": [{
                    "id": "tb7",
                    "active": true,
                    "terminals": [{ "terminal": "t7", "pane": "p7" }]
                }]
            }],
            "recent": []
        })
    }

    fn run_hc(&self, args: &[String]) -> Result<Value, RunError> {
        if matches!(self.mode, CoreScenarioMode::MissingRuntime) {
            return Err(RunError::WakeupDispatch {
                message: "hc execution failed: SpawnFailed(\"not found\")".to_owned(),
            });
        }
        match args.first().map(String::as_str) {
            Some("server") => Ok(json!({"version": "0.1.23", "live": 0})),
            Some("ls") => Ok(self.hc_ls_payload()),
            Some("get") => {
                let addr = args.last().map(String::as_str).unwrap_or_default();
                self.hc_get_payload(addr)
            }
            Some("label") => Ok(json!({"address": "t7"})),
            Some("wait") => Ok(self.run_hc_wait()),
            Some("send") => self.run_hc_send(),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected hc args: {args:?}"),
            }),
        }
    }

    fn run_hc_wait(&self) -> Value {
        match self.mode {
            CoreScenarioMode::DelayedStart => {
                *self.status_state.borrow_mut() = None;
                *self.reported.borrow_mut() = false;
                json!({
                    "terminal": "t7",
                    "ended": false,
                    "reason": "timeout",
                    "status": null,
                    "turn": 0,
                    "children": []
                })
            }
            CoreScenarioMode::Normal
            | CoreScenarioMode::MissingRuntime
            | CoreScenarioMode::UncertainSend
            | CoreScenarioMode::MissingStatusAfterSend => json!({
                "terminal": "t7",
                "ended": true,
                "reason": "status",
                "status": "idle",
                "turn": 0,
                "children": []
            }),
        }
    }

    fn run_hc_send(&self) -> Result<Value, RunError> {
        *self.send_count.borrow_mut() += 1;
        match self.mode {
            CoreScenarioMode::UncertainSend => Err(RunError::WakeupDispatch {
                message: "hc execution failed: TimedOut { timeout_ms: 20000 }".to_owned(),
            }),
            CoreScenarioMode::MissingStatusAfterSend => {
                *self.status_state.borrow_mut() = None;
                *self.reported.borrow_mut() = false;
                Ok(json!({ "started": null, "status": null, "turn": 0 }))
            }
            CoreScenarioMode::Normal
            | CoreScenarioMode::MissingRuntime
            | CoreScenarioMode::DelayedStart => {
                *self.status_state.borrow_mut() = Some("working".to_owned());
                *self.status_ms.borrow_mut() += 1000;
                Ok(json!({ "started": true, "status": "idle", "turn": 0 }))
            }
        }
    }

    fn run_herdr_app(&self, args: &[String]) -> Result<Value, RunError> {
        match args.first().map(String::as_str) {
            Some("status") => Ok(json!({"space": "sp0", "errors": []})),
            Some("ls") => Ok(self.app_ls_payload()),
            Some("do") if args.get(1).map(String::as_str) == Some("space.new") => {
                *self.space_created.borrow_mut() = true;
                Ok(json!({ "space": "sp7", "tab": "tb7", "terminal": "t7" }))
            }
            Some("do") if args.get(1).map(String::as_str) == Some("agent.focus") => {
                Ok(json!({ "ok": true }))
            }
            Some("do") if args.get(1).map(String::as_str) == Some("space.close") => {
                *self.space_created.borrow_mut() = false;
                Ok(json!({ "ok": true }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected herdr-app args: {args:?}"),
            }),
        }
    }

    fn run_gh(&self, args: &[String]) -> Value {
        if args.first().map(String::as_str) == Some("pr")
            && args.get(1).map(String::as_str) == Some("view")
        {
            return json!({
                "number": 7,
                "title": "PR 7 for Core",
                "body": "Fixes #476",
                "url": "https://github.com/acme/service/pull/7",
                "headRefName": self.branch_name.borrow().as_str(),
                "headRefOid": self.pr_head_sha.borrow().as_str(),
                "baseRefName": "main",
                "author": { "login": "alice" }
            });
        }
        if args.first().map(String::as_str) == Some("issue")
            && args.get(1).map(String::as_str) == Some("view")
        {
            return json!({
                "number": 476,
                "title": "Issue 476",
                "body": "Body",
                "url": "https://github.com/acme/service/issues/476"
            });
        }
        json!([])
    }

    fn space_new_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(prog, args)| {
                prog == "herdr-app" && args.get(1).map(String::as_str) == Some("space.new")
            })
            .count()
    }
}

impl DispatchCommand for FakeCoreCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        assert_ne!(
            program, "herdr",
            "Core pilot must never invoke legacy TUI `herdr` binary"
        );
        match program {
            "hc" => self.run_hc(args),
            "herdr-app" => self.run_herdr_app(args),
            "gh" => Ok(self.run_gh(args)),
            "linear" => Ok(json!({
                "data": {
                    "issue": {
                        "identifier": "ENG-476",
                        "title": "Linear ticket 476",
                        "description": "Implement in Herdr Core",
                        "url": "https://linear.app/acme/issue/ENG-476"
                    }
                }
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected program: {program} {args:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        if program == "git" {
            let joined = args.join(" ");
            if joined.contains("worktree list --porcelain -z") {
                let mut out = format!(
                    "worktree {}\0HEAD {PR_HEAD_SHA}\0branch refs/heads/main\0\0",
                    self.repo_root.display()
                );
                if self.worktree_path.exists() {
                    let _ = write!(
                        out,
                        "worktree {}\0HEAD {PR_HEAD_SHA}\0branch refs/heads/{}\0\0",
                        self.worktree_path.display(),
                        self.branch_name.borrow()
                    );
                }
                return Ok(out);
            }
            if joined.contains("worktree add") {
                if let Some(branch_idx) = args.iter().position(|arg| arg == "-b")
                    && let Some(branch) = args.get(branch_idx + 1)
                {
                    (*self.branch_name.borrow_mut()).clone_from(branch);
                }
                fs::create_dir_all(&self.worktree_path).map_err(|err| {
                    RunError::WakeupDispatch {
                        message: err.to_string(),
                    }
                })?;
                return Ok(String::new());
            }
            if joined.contains("remote.origin.url") {
                return Ok("git@github.com:acme/service.git".to_owned());
            }
            if joined.contains("branch --show-current") {
                return Ok(self.branch_name.borrow().clone());
            }
            if joined.contains("worktree remove") || joined.contains("worktree prune") {
                let _ = fs::remove_dir_all(&self.worktree_path);
                return Ok(String::new());
            }
        }
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command: {program} {args:?}"),
        })
    }
}

fn setup_dispatch_fixture(
    temp: &TempDir,
    runtime: &str,
) -> Result<DispatchFixture, Box<dyn Error>> {
    let config_dir = temp.path().join("config");
    let state_dir = temp.path().join("state");
    let repo_root = temp.path().join("repo");
    init_git_repo(&repo_root)?;
    let config_path = write_core_config(&config_dir, &repo_root, runtime)?;

    let mut sources = RunSources::load_file(&config_path)?;
    let mut budget = agent_supervisor_planning::budget::BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let dispatch = sources.dispatch.ok_or("expected dispatch config")?;
    let store = StateStore::new(&state_dir, RunMode::Live);

    let now = ts("2026-12-31T10:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let adapter_result = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: now.clone(),
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        tickets: vec![
            make_github_issue("476", Some("alice"))?,
            make_github_issue("477", None)?,
        ],
        pull_requests: Vec::new(),
        partial_errors: Vec::new(),
    })?;
    state.upsert_adapter(adapter_result);
    let decision_id = DecisionId::parse("dec-issue-476")?;
    let event = EventId::Ticket {
        tracker: Tracker::GithubIssues,
        ticket_id: ExternalId::parse("476")?,
        state: TicketState::parse("open")?,
        updated_at: now.clone(),
    };
    let decision = DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("issue_start")?,
        vec![event],
        NonEmptyText::parse("Start issue 476")?,
        now,
    )?;
    state.insert_pending_decision(decision.clone())?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("could not acquire state lock".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let candidate = make_candidate(
        decision_id.as_str(),
        "acme/service#476",
        CandidateKind::Issue,
        vec!["alice"],
        false,
        false,
    )?;

    Ok(DispatchFixture {
        config_path,
        repo_root,
        store,
        policy: sources.planning,
        dispatch,
        candidate,
        decision,
    })
}

fn core_done_snapshot() -> Result<HerdrSnapshot, Box<dyn Error>> {
    let agent = AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::core_terminal("t7")?,
        workspace_id: HerdrId::core_space("sp7")?,
        tab_id: HerdrId::core_tab("tb7")?,
        pane_id: HerdrId::core_pane("p7", "t7")?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Done,
        focused: false,
        revision: 1,
        state_change_seq: 1_700_000_006_000,
        completion_seq: Some(1),
        issue_key: Some(TicketKey::parse("acme/service#476")?),
        repository: Some(RepositoryId::parse("acme/service")?),
    });
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("herdr-core")?,
        protocol: NonZeroU32::MIN,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: 0,
            working: 0,
            blocked: 0,
            done: 1,
            unknown: 0,
        },
        agents: vec![agent],
        active_issue_sessions: Vec::new(),
    })?)
}

fn core_workspace_summary(
    worktree: PathBuf,
    repo_root: PathBuf,
    tab_count: usize,
    pane_count: usize,
) -> Result<WorkspaceSummary, Box<dyn Error>> {
    Ok(WorkspaceSummary {
        id: HerdrId::core_space("sp7")?,
        label: Some("acme/service#476".to_owned()),
        agent_status: AgentStatus::Done,
        worktree: Some(WorkspaceWorktree {
            checkout_path: worktree,
            repo_root: Some(repo_root),
            is_linked_worktree: true,
        }),
        tab_count,
        pane_count,
        terminal_id: Some(HerdrId::core_terminal("t7")?),
        pane_id: Some(HerdrId::core_pane("p7", "t7")?),
        agent_name: Some("acme-service-476".to_owned()),
        completion_seq: Some(1),
    })
}

fn failing_ci_pr() -> Result<PullRequest, Box<dyn Error>> {
    Ok(serde_json::from_value(json!({
        "forge": "github",
        "repository": "acme/service",
        "number": 7,
        "title": "PR 7 for Core",
        "state": "open",
        "is_draft": false,
        "head_sha": PR_HEAD_SHA,
        "author": "alice",
        "updated_at": "2026-12-31T10:02:00Z",
        "ci_runs": [{
            "id": "10",
            "name": "ci",
            "attempt": 1,
            "status": "completed",
            "conclusion": "failure",
            "updated_at": null
        }],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": []
    }))?)
}

#[test]
fn core_pilot_config_minimal_opt_in_default_tui_and_invalid_rejected() -> TestResult {
    let temp = TempDir::new("config")?;
    let repo_dir = temp.path().join("repo");
    fs::create_dir_all(&repo_dir)?;

    let core_path = write_core_config(&temp.path().join("core"), &repo_dir, "core")?;
    let loaded = WorkflowConfig::load_file(&core_path)?;
    assert_eq!(loaded.herdr_runtime("acme/service"), HerdrRuntime::Core);
    let sources = RunSources::load_file(&core_path)?;
    assert_eq!(sources.required_herdr_runtimes(None), (false, true));

    let legacy_path = write_core_config(&temp.path().join("legacy"), &repo_dir, "tui")?;
    let legacy_raw = fs::read_to_string(&legacy_path)?.replace("herdr_runtime = \"tui\"\n", "");
    fs::write(&legacy_path, legacy_raw)?;
    let legacy = WorkflowConfig::load_file(&legacy_path)?;
    assert_eq!(legacy.herdr_runtime("acme/service"), HerdrRuntime::Tui);
    let legacy_sources = RunSources::load_file(&legacy_path)?;
    assert_eq!(legacy_sources.required_herdr_runtimes(None), (true, false));

    let bad_path = write_core_config(&temp.path().join("bad"), &repo_dir, "remote")?;
    assert!(WorkflowConfig::load_file(&bad_path).is_err());
    Ok(())
}

#[test]
fn core_pilot_planner_excludes_unassigned_blocked_and_covered_tickets() -> TestResult {
    let temp = TempDir::new("planner")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let snap = PlanSnapshot {
        candidates: vec![
            fixture.candidate,
            make_candidate(
                "dec-unassigned",
                "acme/service#477",
                CandidateKind::Issue,
                vec![],
                false,
                false,
            )?,
            make_candidate(
                "dec-blocked",
                "acme/service#478",
                CandidateKind::Issue,
                vec!["alice"],
                false,
                true,
            )?,
            make_candidate(
                "dec-covered",
                "acme/service#479",
                CandidateKind::Issue,
                vec!["alice"],
                true,
                false,
            )?,
        ],
        workload: Vec::new(),
        quota_used_percent: Some(25.0),
        default_provider_pool: Some("codex".to_owned()),
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details: BTreeMap::new(),
    };
    let computed = plan(
        &snap,
        &fixture.policy,
        &PlanState::default(),
        &ts("2026-12-31T10:00:30Z")?,
    )?;
    let by_work: BTreeMap<&str, Reason> = computed
        .items
        .iter()
        .map(|item| (item.candidate.work_id.as_str(), item.reason))
        .collect();
    assert_eq!(by_work.get("acme/service#476"), Some(&Reason::Selected));
    assert_eq!(by_work.get("acme/service#477"), Some(&Reason::NotAssigned));
    assert_eq!(
        by_work.get("acme/service#478"),
        Some(&Reason::WaitDependency)
    );
    assert_eq!(
        by_work.get("acme/service#479"),
        Some(&Reason::ActiveSession)
    );
    Ok(())
}

#[test]
fn core_pilot_launches_eligible_ticket_and_reuses_on_second_pass() -> TestResult {
    let temp = TempDir::new("happy-reuse")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let worktree = temp.path().join("wt-476");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(CoreScenarioMode::Normal, fixture.repo_root, worktree),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };

    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&fixture.candidate),
        &fixture.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Sent);

    let exec = state
        .planning()
        .executions
        .get("acme/service#476")
        .ok_or("expected Core execution")?;
    assert_eq!(exec.runtime, HerdrRuntime::Core);
    assert_eq!(exec.terminal_id, "hc:t7");
    assert!(exec.submitted && exec.verified);
    let cleanup = state
        .planning()
        .session_cleanups
        .get("hc:t7")
        .ok_or("expected cleanup record")?;
    let launch = cleanup.launch.as_ref().ok_or("expected workspace launch")?;
    assert_eq!(launch.runtime, HerdrRuntime::Core);
    assert_eq!(launch.workspace.as_str(), "hc:space:sp7");
    assert_eq!(launch.root_pane.as_str(), "hc:pane:p7:t7");
    assert_eq!(*dispatcher.commands.send_count.borrow(), 1);

    let calls = dispatcher.commands.calls.borrow();
    let space_new_payload = calls
        .iter()
        .find(|(p, args)| p == "herdr-app" && args.get(1).map(String::as_str) == Some("space.new"))
        .and_then(|(_, args)| args.get(2))
        .ok_or("expected space.new payload")?;
    let parsed: Value = serde_json::from_str(space_new_payload)?;
    assert_eq!(parsed.get("focus"), Some(&json!(false)));
    assert_eq!(parsed.get("machine"), Some(&json!("")));
    assert_eq!(
        parsed.get("argv"),
        Some(&json!(["codex", "--no-daemon", "--model", "gpt-5.4"]))
    );
    drop(calls);

    let (second_outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&fixture.candidate),
        &fixture.policy,
    )?;
    assert_eq!(second_outcome, WakeupOutcome::Skipped);
    assert_eq!(*dispatcher.commands.send_count.borrow(), 1);
    assert_eq!(dispatcher.commands.space_new_count(), 1);
    lock.release()?;
    Ok(())
}

#[test]
fn core_pilot_launches_linear_ticket_without_tui() -> TestResult {
    let temp = TempDir::new("linear")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let now = ts("2026-12-31T10:00:00Z")?;
    let commands = FakeCoreCommandRunner::new(
        CoreScenarioMode::Normal,
        fixture.repo_root,
        temp.path().join("wt-eng-476"),
    );
    *commands.branch_name.borrow_mut() = "eng-476".to_owned();
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let linear_decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-linear-476")?,
        DecisionKind::parse("issue_start")?,
        vec![EventId::Ticket {
            tracker: Tracker::Linear,
            ticket_id: ExternalId::parse("ENG-476")?,
            state: TicketState::parse("todo")?,
            updated_at: now.clone(),
        }],
        NonEmptyText::parse("Start Linear ENG-476")?,
        now,
    )?;
    let linear_candidate = make_candidate(
        linear_decision.id().as_str(),
        "ENG-476",
        CandidateKind::LinearIssue,
        vec!["alice"],
        false,
        false,
    )?;
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    state.insert_pending_decision(linear_decision.clone())?;
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![linear_decision],
    };
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        &[linear_candidate],
        &fixture.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Sent);
    let linear_exec = state
        .planning()
        .executions
        .get("ENG-476")
        .ok_or("expected Linear Core execution")?;
    assert_eq!(linear_exec.runtime, HerdrRuntime::Core);
    assert_eq!(linear_exec.terminal_id, "hc:t7");
    lock.release()?;
    Ok(())
}

#[test]
fn core_pilot_checks_pr_head_and_ci_before_dispatch() -> TestResult {
    let temp = TempDir::new("pr-ci")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let pr = failing_ci_pr()?;
    let ci_events = vec![
        pr.ci_runs()
            .first()
            .ok_or("expected ci run")?
            .event_id(&pr.key())
            .ok_or("expected ci event")?,
        pr.head_event_id(),
    ];
    state.upsert_adapter(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts("2026-12-31T10:02:00Z")?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        tickets: vec![make_github_issue("476", Some("alice"))?],
        pull_requests: vec![pr],
        partial_errors: Vec::new(),
    })?);
    let ci_decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-ci-7")?,
        DecisionKind::parse("ci_failure")?,
        ci_events,
        NonEmptyText::parse("Fix CI on PR 7")?,
        ts("2026-12-31T10:02:00Z")?,
    )?;
    state.insert_pending_decision(ci_decision.clone())?;
    let ci_candidate = make_candidate(
        ci_decision.id().as_str(),
        "pr:github:acme/service#7",
        CandidateKind::CiFix,
        vec!["alice"],
        false,
        false,
    )?;
    let ci_commands = FakeCoreCommandRunner::new(
        CoreScenarioMode::Normal,
        fixture.repo_root,
        temp.path().join("wt-pr-7"),
    );
    *ci_commands.pr_head_sha.borrow_mut() = MOVED_HEAD_SHA.to_owned();
    let ci_dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: ci_commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let ci_batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:03:00Z")?,
        route: codex_route(),
        decisions: vec![ci_decision],
    };
    let (moved_outcome, _) = ci_dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &ci_batch,
        &[ci_candidate],
        &fixture.policy,
    )?;
    assert_eq!(moved_outcome, WakeupOutcome::Skipped);
    assert_eq!(*ci_dispatcher.commands.send_count.borrow(), 0);
    lock.release()?;
    Ok(())
}

#[test]
fn core_failure_missing_runtime_fails_closed_without_tui_fallback() -> TestResult {
    let temp = TempDir::new("missing-rt")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let worktree = temp.path().join("wt-missing");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(
            CoreScenarioMode::MissingRuntime,
            fixture.repo_root,
            worktree.clone(),
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    assert!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut state,
                &batch,
                &[fixture.candidate],
                &fixture.policy
            )
            .is_err()
    );
    assert!(!worktree.exists());
    assert!(state.planning().executions.is_empty());
    lock.release()?;
    Ok(())
}

#[test]
fn core_failure_delayed_start_preserves_live_space_and_blocks_duplicates() -> TestResult {
    let temp = TempDir::new("delayed-start")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(
            CoreScenarioMode::DelayedStart,
            fixture.repo_root,
            temp.path().join("wt-delayed"),
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision.clone()],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&fixture.candidate),
        &fixture.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert!(*dispatcher.commands.space_created.borrow());
    let parked = state
        .find_decision(fixture.decision.id())
        .ok_or("expected parked decision")?;
    assert_eq!(parked.status(), DecisionStatus::AwaitingHuman);
    assert!(state.planning().session_cleanups.contains_key("hc:t7"));

    let (second, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&fixture.candidate),
        &fixture.policy,
    )?;
    assert_eq!(second, WakeupOutcome::Skipped);
    assert_eq!(dispatcher.commands.space_new_count(), 1);
    lock.release()?;
    Ok(())
}

#[test]
fn core_failure_uncertain_send_blocks_duplicate_and_recovers_on_working() -> TestResult {
    let temp = TempDir::new("uncertain-send")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(
            CoreScenarioMode::UncertainSend,
            fixture.repo_root,
            temp.path().join("wt-uncertain"),
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    assert!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut state,
                &batch,
                std::slice::from_ref(&fixture.candidate),
                &fixture.policy,
            )
            .is_err()
    );
    let exec = state
        .planning()
        .executions
        .get("acme/service#476")
        .ok_or("expected unverified Core execution")?;
    assert_eq!(exec.runtime, HerdrRuntime::Core);
    assert!(exec.submitted && !exec.verified);

    let (again, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&fixture.candidate),
        &fixture.policy,
    )?;
    assert_eq!(again, WakeupOutcome::Skipped);
    assert_eq!(*dispatcher.commands.send_count.borrow(), 1);

    *dispatcher.commands.status_state.borrow_mut() = Some("working".to_owned());
    *dispatcher.commands.status_ms.borrow_mut() += 2000;
    dispatcher.recover(&lock, &mut state, &ts("2026-12-31T10:02:00Z")?)?;
    let verified = state
        .planning()
        .executions
        .get("acme/service#476")
        .ok_or("expected execution")?;
    assert!(verified.verified);
    lock.release()?;
    Ok(())
}

#[test]
fn core_failure_missing_status_never_marks_completion() -> TestResult {
    let temp = TempDir::new("missing-status")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(
            CoreScenarioMode::MissingStatusAfterSend,
            fixture.repo_root,
            temp.path().join("wt-missing-status"),
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    assert!(
        dispatcher
            .dispatch_planned(
                &lock,
                &mut state,
                &batch,
                &[fixture.candidate],
                &fixture.policy
            )
            .is_err()
    );
    dispatcher.recover(&lock, &mut state, &ts("2026-12-31T10:15:00Z")?)?;
    let exec = state
        .planning()
        .executions
        .get("acme/service#476")
        .ok_or("expected execution")?;
    assert!(!exec.verified);
    assert!(exec.completion.is_none());
    lock.release()?;
    Ok(())
}

struct MockCleanupWorkspacePort {
    workspaces: RefCell<Vec<WorkspaceSummary>>,
    closed: RefCell<Vec<HerdrId>>,
}

impl HerdrWorkspacePort for MockCleanupWorkspacePort {
    fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>, String> {
        Ok(self.workspaces.borrow().clone())
    }

    fn close_workspace(&self, workspace_id: &HerdrId) -> Result<(), String> {
        self.closed.borrow_mut().push(workspace_id.clone());
        self.workspaces
            .borrow_mut()
            .retain(|ws| &ws.id != workspace_id);
        Ok(())
    }
}

struct UnusedCleanupForge;

impl CleanupForgePort for UnusedCleanupForge {
    fn authenticated_actor(&self) -> agent_supervisor_forge::Result<ActorId> {
        ActorId::parse("alice").map_err(|err| err.to_string())
    }

    fn view_issue(
        &self,
        _repository: &RepositoryId,
        _number: PullRequestNumber,
    ) -> agent_supervisor_forge::Result<CleanupIssue> {
        Err("unused".to_owned())
    }

    fn list_pull_requests_for_branch(
        &self,
        _repository: &RepositoryId,
        _branch: &str,
    ) -> agent_supervisor_forge::Result<Vec<CleanupPullRequestSummary>> {
        Ok(Vec::new())
    }
}

struct UnusedCleanupGit;

impl agent_supervisor_process::git::GitRepositoryPort for UnusedCleanupGit {
    fn worktrees(
        &self,
        _path: &Path,
    ) -> Result<Vec<agent_supervisor_process::git::GitWorktree>, String> {
        Ok(Vec::new())
    }
    fn origin_url(&self, _path: &Path) -> Result<String, String> {
        Ok("git@github.com:acme/service.git".to_owned())
    }
    fn head(&self, _path: &Path) -> Result<CommitSha, String> {
        CommitSha::parse(PR_HEAD_SHA).map_err(|e| e.to_string())
    }
    fn is_worktree_clean(&self, _path: &Path) -> Result<bool, String> {
        Ok(true)
    }
    fn remote_contains(&self, _path: &Path, _commit: &CommitSha) -> Result<bool, String> {
        Ok(true)
    }
    fn is_ancestor(
        &self,
        _path: &Path,
        _ancestor: &CommitSha,
        _descendant: &CommitSha,
    ) -> Result<bool, String> {
        Ok(true)
    }
}

fn run_mock_cleanup(
    lock: &agent_supervisor_store::store::RunLock,
    state: &mut MachineState,
    inputs: &CleanupInputs<'_>,
    ws: &MockCleanupWorkspacePort,
) -> TestResult {
    let _ = run_with_ports(
        lock,
        state,
        inputs,
        &CleanupPorts {
            github: &UnusedCleanupForge,
            herdr: ws,
            git: &UnusedCleanupGit,
        },
    )?;
    Ok(())
}

#[test]
fn rollback_preserves_active_core_session_through_completion_and_safe_closure() -> TestResult {
    let temp = TempDir::new("rollback-closure")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let worktree = temp.path().join("wt-476");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(
            CoreScenarioMode::Normal,
            fixture.repo_root.clone(),
            worktree.clone(),
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };

    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        &[fixture.candidate],
        &fixture.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Sent);

    let config_dir = fixture.config_path.parent().ok_or("config parent")?;
    let rolled_back_path = write_core_config(config_dir, &fixture.repo_root, "tui")?;
    let rolled_back_sources = RunSources::load_file(&rolled_back_path)?;
    assert_eq!(
        rolled_back_sources.required_herdr_runtimes(Some(&state)),
        (true, true)
    );

    *dispatcher.commands.status_state.borrow_mut() = Some("done".to_owned());
    *dispatcher.commands.turn.borrow_mut() = 1;
    *dispatcher.commands.status_ms.borrow_mut() += 5000;
    dispatcher.recover(&lock, &mut state, &ts("2026-12-31T10:02:00Z")?)?;
    dispatcher.recover(&lock, &mut state, &ts("2026-12-31T10:08:00Z")?)?;
    let exec = state
        .planning()
        .executions
        .get("acme/service#476")
        .ok_or("active Core execution must survive rollback")?;
    assert!(exec.is_completion_confirmed());

    let snapshot = core_done_snapshot()?;
    let inputs = CleanupInputs {
        policy: &fixture.policy,
        snapshot: &snapshot,
        adapters: &[],
        sources: &[],
    };
    let unsafe_ws = MockCleanupWorkspacePort {
        workspaces: RefCell::new(vec![core_workspace_summary(
            worktree.clone(),
            fixture.repo_root.clone(),
            2,
            2,
        )?]),
        closed: RefCell::new(Vec::new()),
    };
    run_mock_cleanup(&lock, &mut state, &inputs, &unsafe_ws)?;
    assert!(unsafe_ws.closed.borrow().is_empty());

    let safe_ws = MockCleanupWorkspacePort {
        workspaces: RefCell::new(vec![core_workspace_summary(
            worktree,
            fixture.repo_root,
            1,
            1,
        )?]),
        closed: RefCell::new(Vec::new()),
    };
    run_mock_cleanup(&lock, &mut state, &inputs, &safe_ws)?;
    assert_eq!(
        safe_ws.closed.borrow().as_slice(),
        &[HerdrId::core_space("sp7")?]
    );
    assert!(
        state
            .planning()
            .session_cleanups
            .get("hc:t7")
            .is_some_and(|rec| rec.closed)
    );
    lock.release()?;
    Ok(())
}

struct CoreOnlyDoctorProbe {
    config_path: PathBuf,
    repo_root: PathBuf,
    state_dir: PathBuf,
}

impl DoctorProbe for CoreOnlyDoctorProbe {
    fn timeout(&self) -> Duration {
        Duration::from_secs(5)
    }
    fn env_var_os(&self, key: &str) -> Option<OsString> {
        match key {
            "HOME" => Some(self.state_dir.as_os_str().to_owned()),
            "PATH" => Some(OsString::from("/usr/local/bin:/usr/bin")),
            _ => None,
        }
    }
    fn resolve_executable(&self, name: &str) -> Option<PathBuf> {
        match name {
            "git" | "hc" | "herdr-app" | "gh" | "codex" | "codexbar" => {
                Some(PathBuf::from(format!("/usr/local/bin/{name}")))
            }
            _ => None,
        }
    }
    fn path_exists(&self, path: &Path) -> bool {
        path == self.config_path
            || self.config_path.parent().is_some_and(|dir| path == dir)
            || path == self.repo_root
            || path == self.state_dir
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.config_path.parent().is_some_and(|dir| path == dir)
            || path == self.repo_root
            || path == self.state_dir
    }
    fn is_file(&self, path: &Path) -> bool {
        path == self.config_path
    }
    fn has_git_ancestor(&self, _path: &Path) -> bool {
        false
    }
    fn read_to_string(&self, path: &Path) -> Result<String, String> {
        fs::read_to_string(path).map_err(|err| err.to_string())
    }
    fn list_dir(&self, _path: &Path) -> Result<Vec<PathBuf>, String> {
        Ok(Vec::new())
    }
    fn run_command(
        &self,
        program: &Path,
        args: &[&str],
        _env: &[(&str, &str)],
    ) -> Result<ProbeCommandOutput, String> {
        let name = program
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default();
        assert_ne!(name, "herdr", "Core-only doctor must never run TUI herdr");
        match (name, args.first().copied()) {
            ("git", Some("--version")) => Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: "git version 2.47.0\n".to_owned(),
                stderr: String::new(),
            }),
            ("hc", Some("server")) => Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: r#"{"version":"0.1.23","live":1}"#.to_owned(),
                stderr: String::new(),
            }),
            ("herdr-app", Some("--version")) => Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: "herdr-app 0.1.21\n".to_owned(),
                stderr: String::new(),
            }),
            ("herdr-app", Some("status")) => Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: r#"{"space":"sp1","errors":[]}"#.to_owned(),
                stderr: String::new(),
            }),
            ("gh", Some("api")) => Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: r#"{"login":"alice"}"#.to_owned(),
                stderr: String::new(),
            }),
            _ => Ok(ProbeCommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            }),
        }
    }
    fn load_config_dir(&self, _dir: &Path) -> Result<WorkflowConfig, String> {
        WorkflowConfig::load_file(&self.config_path).map_err(|err| err.to_string())
    }
    fn load_config_file(&self, path: &Path) -> Result<WorkflowConfig, String> {
        WorkflowConfig::load_file(path).map_err(|err| err.to_string())
    }
    fn validate_secret_file(
        &self,
        _secret_file: &Path,
        _config_dir: &Path,
        _worktrees: &[PathBuf],
    ) -> Result<(), String> {
        Ok(())
    }
    fn check_state_dir(&self, _state_root: &Path) -> Result<String, String> {
        Ok("ok".to_owned())
    }
    fn inspect_sqlite(&self, _state_root: &Path) -> Result<Option<SqlitePragmas>, String> {
        Ok(None)
    }
    fn probe_herdr_snapshot(&self, _program: &Path) -> Result<HerdrHealth, String> {
        Err("TUI herdr must not be probed for Core-only config".to_owned())
    }
    fn probe_codexbar(
        &self,
        _program: &Path,
        _providers: &[Provider],
    ) -> Result<CodexbarHealth, String> {
        Ok(CodexbarHealth {
            detail: "ok".to_owned(),
            eligible_agent: Some("codex".to_owned()),
        })
    }
    fn inspect_git_checkout(&self, path: &Path) -> Result<GitCheckoutInfo, String> {
        Ok(GitCheckoutInfo {
            root: path.to_path_buf(),
            origin_url: Some("git@github.com:acme/service.git".to_owned()),
            forge: Some(WorkflowForge::Github),
            repository: Some("acme/service".to_owned()),
        })
    }
}

#[test]
fn operator_join_focuses_exact_core_terminal_and_doctor_passes_without_tui() -> TestResult {
    let temp = TempDir::new("join-doctor")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;

    let mut obs = Observations::default();
    obs.agents.push(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::core_terminal("t7")?,
        workspace_id: HerdrId::core_space("sp7")?,
        tab_id: HerdrId::core_tab("tb7")?,
        pane_id: HerdrId::core_pane("p7", "t7")?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Working,
        focused: false,
        revision: 0,
        state_change_seq: 1,
        completion_seq: None,
        issue_key: Some(TicketKey::parse("acme/service#476")?),
        repository: Some(RepositoryId::parse("acme/service")?),
    }));
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_observations(&obs)?;
    lock.release()?;

    let runner = FakeCoreCommandRunner::new(
        CoreScenarioMode::Normal,
        fixture.repo_root.clone(),
        temp.path().join("wt-476"),
    );
    let bridge = CommandRunnerBridge(&runner);
    let core_herdr = HerdrCoreControlAdapter::new(&bridge);
    let msg = join_session(&fixture.store, None, Some("acme/service#476"), &core_herdr)?;
    assert_eq!(msg, "Joined Herdr session");
    let calls = runner.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls.first().map(|(p, _)| p.as_str()), Some("herdr-app"));
    let focus_args = &calls.first().ok_or("missing call")?.1;
    assert_eq!(focus_args.get(1).map(String::as_str), Some("agent.focus"));
    assert_eq!(
        focus_args.get(2).map(String::as_str),
        Some(r#"{"terminal":"t7"}"#)
    );

    let probe = CoreOnlyDoctorProbe {
        config_path: fixture.config_path.clone(),
        repo_root: fixture.repo_root,
        state_dir: fixture.store.paths().root().to_path_buf(),
    };
    let report = run_doctor_with_probe(
        &DoctorOptions {
            config_dir: None,
            config_file: Some(fixture.config_path),
            state_dir: Some(fixture.store.paths().root().to_path_buf()),
            timeout: Duration::from_secs(5),
        },
        &probe,
    );
    let hc_check = report
        .checks
        .iter()
        .find(|c| c.id == "tools.hc")
        .ok_or("expected tools.hc check")?;
    let app_check = report
        .checks
        .iter()
        .find(|c| c.id == "tools.herdr_app")
        .ok_or("expected tools.herdr_app check")?;
    assert_eq!(hc_check.status, CheckStatus::Pass);
    assert_eq!(app_check.status, CheckStatus::Pass);
    assert!(report.checks.iter().all(|c| c.id != "tools.herdr"));
    Ok(())
}

struct MixedSnapshotSource(HerdrSnapshot);

impl HerdrSource for MixedSnapshotSource {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, agent_supervisor_process::herdr::HerdrError> {
        Ok(self.0.clone())
    }
}

struct StaticGithubSource(AdapterResult);

impl AdapterSource for StaticGithubSource {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct StaticCodexQuota;

impl agent_supervisor_process::route::CodexbarRunner for StaticCodexQuota {
    fn run_usage(
        &self,
        provider: Provider,
    ) -> Result<
        agent_supervisor_process::route::CommandOutput,
        agent_supervisor_process::route::RunnerError,
    > {
        if provider != Provider::Codex {
            return Err(agent_supervisor_process::route::RunnerError::SpawnFailed(
                "unavailable".to_owned(),
            ));
        }
        Ok(agent_supervisor_process::route::CommandOutput {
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
    ) -> Result<
        agent_supervisor_process::route::CommandOutput,
        agent_supervisor_process::route::RunnerError,
    > {
        Ok(agent_supervisor_process::route::CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}

fn write_mixed_pilot_config(
    config_dir: &Path,
    legacy_checkout: &Path,
    core_checkout: &Path,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(
        config_dir.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}. {{ticket.title}}",
    )?;
    let path = config_dir.join("config.toml");
    let body = format!(
        r#"version = 1

[profiles.codex_default]
harness = "codex"
provider_pool = "codex"
model = "gpt-5.4"

[workflows.ticket.steps.start]
profile = "codex_default"
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
variables = ["repo", "ticket.id", "ticket.title"]
next = {{ pr_opened = "wait" }}

[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"

[contexts.personal]
workflows = ["ticket"]

[contexts.personal.repositories."acme/legacy"]
forge = "github"
checkout = "{}"
policy = "assigned"
user = "alice"

[contexts.personal.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "assigned"
user = "alice"
herdr_runtime = "core"
"#,
        legacy_checkout.display(),
        core_checkout.display()
    );
    fs::write(&path, body)?;
    Ok(path)
}

fn make_repo_issue(repo: &str, number: &str, assignee: &str) -> Result<Ticket, Box<dyn Error>> {
    let scheduling = SchedulingMetadata {
        assignees: vec![assignee.to_owned()],
        complete: true,
        ..SchedulingMetadata::default()
    };
    Ok(Ticket::new(TicketInput {
        scheduling,
        tracker: Tracker::GithubIssues,
        id: ExternalId::parse(format!("{repo}-{number}"))?,
        key: TicketKey::parse(format!("{repo}#{number}"))?,
        title: NonEmptyText::parse(format!("Issue {number}"))?,
        state: TicketState::parse("open")?,
        updated_at: ts("2026-12-31T10:00:00Z")?,
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?)
}

fn empty_core_snapshot_with_tui_unavailable() -> Result<HerdrSnapshot, Box<dyn Error>> {
    let mut snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("herdr-core")?,
        protocol: NonZeroU32::MIN,
        counters: SnapshotCounters {
            workspaces: 0,
            tabs: 0,
            panes: 0,
            agents: 0,
            idle: 0,
            working: 0,
            blocked: 0,
            done: 0,
            unknown: 0,
        },
        agents: Vec::new(),
        active_issue_sessions: Vec::new(),
    })?;
    snapshot.mark_runtime_unavailable(HerdrRuntime::Tui);
    Ok(snapshot)
}

fn run_mixed_pass(
    store: &StateStore,
    at: &str,
    herdr: &MixedSnapshotSource,
    adapters: &[&dyn AdapterSource],
    planning: &PlanPolicy,
    active_cap: usize,
) -> Result<BTreeMap<String, Reason>, Box<dyn Error>> {
    let mut policy = planning.clone();
    policy.caps.active_agents = active_cap;
    let policies = RunPolicies {
        planning: policy,
        wakeup: agent_supervisor_planning::wakeup::WakeupPolicy::default(),
        blocked: agent_supervisor_runtime::run::BlockedConfig::default(),
        blocked_scope: agent_supervisor_runtime::run::BlockedScope::default(),
        budget: agent_supervisor_planning::budget::BudgetPolicy::default(),
    };
    let report = run_pass_with_planning(
        store,
        ts(at)?,
        herdr,
        adapters,
        &StaticCodexQuota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;
    Ok(report
        .plan
        .as_ref()
        .ok_or("expected plan")?
        .items
        .iter()
        .map(|item| (item.candidate.work_id.clone(), item.reason))
        .collect())
}

#[test]
fn mixed_multi_repo_pilot_runs_core_without_tui_server_and_preserves_legacy_guards() -> TestResult {
    let temp = TempDir::new("mixed-no-tui")?;
    let legacy_repo = temp.path().join("legacy");
    let core_repo = temp.path().join("service");
    init_git_repo(&legacy_repo)?;
    init_git_repo(&core_repo)?;
    let config_path = write_mixed_pilot_config(&temp.path().join("cfg"), &legacy_repo, &core_repo)?;
    let mut sources = RunSources::load_file(&config_path)?;
    let mut budget = agent_supervisor_planning::budget::BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    assert_eq!(sources.required_herdr_runtimes(None), (true, true));

    let store = StateStore::new(temp.path().join("state"), RunMode::Live);
    let now = ts("2026-12-31T10:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    state.planning_mut().executions.insert(
        "acme/legacy#9".to_owned(),
        Execution {
            profile: None,
            decision_id: "dec-legacy-9".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term_legacy_9".to_owned(),
            runtime: HerdrRuntime::Tui,
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let adapter_result = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: now,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        tickets: vec![
            make_repo_issue("acme/legacy", "10", "alice")?,
            make_repo_issue("acme/service", "476", "alice")?,
        ],
        pull_requests: Vec::new(),
        partial_errors: Vec::new(),
    })?;
    let herdr_source = MixedSnapshotSource(empty_core_snapshot_with_tui_unavailable()?);
    let gh_source = StaticGithubSource(adapter_result);
    let adapters: [&dyn AdapterSource; 1] = [&gh_source];

    let capped = run_mixed_pass(
        &store,
        "2026-12-31T10:01:00Z",
        &herdr_source,
        &adapters,
        &sources.planning,
        1,
    )?;
    assert_eq!(capped.get("acme/legacy#10"), Some(&Reason::Degraded));
    assert_eq!(
        capped.get("acme/service#476"),
        Some(&Reason::ActiveCapacity)
    );
    assert!(
        store
            .load_state()?
            .ok_or("missing saved state")?
            .planning()
            .executions
            .contains_key("acme/legacy#9")
    );

    let open = run_mixed_pass(
        &store,
        "2026-12-31T10:02:00Z",
        &herdr_source,
        &adapters,
        &sources.planning,
        2,
    )?;
    assert_eq!(open.get("acme/legacy#10"), Some(&Reason::Degraded));
    assert_eq!(open.get("acme/service#476"), Some(&Reason::Selected));
    assert!(
        store
            .load_state()?
            .ok_or("missing saved state")?
            .planning()
            .executions
            .contains_key("acme/legacy#9")
    );
    Ok(())
}

#[test]
fn cleanup_refuses_core_closure_when_unmanaged_shell_shares_worktree() -> TestResult {
    let temp = TempDir::new("unmanaged-shell-cleanup")?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let worktree = temp.path().join("wt-476");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: FakeCoreCommandRunner::new(
            CoreScenarioMode::Normal,
            fixture.repo_root.clone(),
            worktree.clone(),
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        &[fixture.candidate],
        &fixture.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Sent);

    *dispatcher.commands.status_state.borrow_mut() = Some("done".to_owned());
    *dispatcher.commands.turn.borrow_mut() = 1;
    *dispatcher.commands.status_ms.borrow_mut() += 5000;
    dispatcher.recover(&lock, &mut state, &ts("2026-12-31T10:02:00Z")?)?;
    dispatcher.recover(&lock, &mut state, &ts("2026-12-31T10:08:00Z")?)?;

    let snapshot = core_done_snapshot()?;
    let inputs = CleanupInputs {
        policy: &fixture.policy,
        snapshot: &snapshot,
        adapters: &[],
        sources: &[],
    };
    let unmanaged_shell = WorkspaceSummary {
        id: HerdrId::core_detached_space("t9")?,
        label: None,
        agent_status: AgentStatus::Unknown,
        worktree: Some(WorkspaceWorktree {
            checkout_path: worktree.clone(),
            repo_root: Some(fixture.repo_root.clone()),
            is_linked_worktree: true,
        }),
        tab_count: 1,
        pane_count: 1,
        terminal_id: None,
        pane_id: None,
        agent_name: None,
        completion_seq: None,
    };
    let shared_ws = MockCleanupWorkspacePort {
        workspaces: RefCell::new(vec![
            core_workspace_summary(worktree, fixture.repo_root, 1, 1)?,
            unmanaged_shell,
        ]),
        closed: RefCell::new(Vec::new()),
    };
    run_mock_cleanup(&lock, &mut state, &inputs, &shared_ws)?;
    assert!(shared_ws.closed.borrow().is_empty());
    assert!(
        state
            .planning()
            .session_cleanups
            .get("hc:t7")
            .is_some_and(|rec| !rec.closed)
    );
    lock.release()?;
    Ok(())
}

fn write_profileless_core_config(
    config_dir: &Path,
    checkout: &Path,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(
        config_dir.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}.",
    )?;
    let path = config_dir.join("config.toml");
    let body = format!(
        r#"version = 1

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
variables = ["repo", "ticket.id"]
next = {{ pr_opened = "wait" }}

[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"

[contexts.personal]
workflows = ["ticket"]

[contexts.personal.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "assigned"
user = "alice"
herdr_runtime = "core"
"#,
        checkout.display()
    );
    fs::write(&path, body)?;
    Ok(path)
}

struct ManualCodexRunner {
    repo_root: PathBuf,
    worktree: PathBuf,
    calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl DispatchCommand for ManualCodexRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        match (program, args.first().map(String::as_str)) {
            ("hc", Some("ls")) => Ok(json!({
                "hidden_finished": 0,
                "terminals": [{
                    "address": "t30",
                    "agent": "codex",
                    "cwd": self.worktree.to_string_lossy(),
                    "state": "live",
                    "status": "idle",
                    "turn": 0
                }]
            })),
            ("hc", Some("get")) => Ok(json!({
                "address": "t30",
                "argv": ["codex", "--no-daemon"],
                "cwd": self.worktree.to_string_lossy(),
                "labels": { "herdr.space": "sp30", "herdr.tab": "tb30" },
                "state": "live",
                "status": { "state": "idle", "app": "codex" },
                "status_ms": 1_700_000_001_000_u64,
                "reported": true,
                "turn": 0
            })),
            ("herdr-app", Some("ls")) => Ok(json!({
                "spaces": [{
                    "id": "sp30",
                    "name": "manual-worktree",
                    "folder": self.worktree.to_string_lossy(),
                    "machine": null,
                    "active": false,
                    "tabs": [{ "id": "tb30", "active": true, "terminals": [{ "terminal": "t30", "pane": "p30" }] }]
                }],
                "recent": []
            })),
            ("gh", Some("issue")) => Ok(json!({
                "number": 476,
                "title": "Issue 476",
                "body": "Body",
                "url": "https://github.com/acme/service/issues/476"
            })),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command: {program} {args:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        if program == "git" {
            let joined = args.join(" ");
            if joined.contains("branch --show-current") {
                return Ok("issue-476-workflow".to_owned());
            }
            if joined.contains("remote.origin.url") {
                return Ok("git@github.com:acme/service.git".to_owned());
            }
            if joined.contains("worktree list --porcelain -z") {
                return Ok(format!(
                    "worktree {}\0HEAD {PR_HEAD_SHA}\0branch refs/heads/main\0\0worktree {}\0HEAD {PR_HEAD_SHA}\0branch refs/heads/issue-476-workflow\0\0",
                    self.repo_root.display(),
                    self.worktree.display()
                ));
            }
        }
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command: {program} {args:?}"),
        })
    }
}

#[test]
fn core_dispatch_refuses_sending_or_closing_manual_idle_codex_without_profile() -> TestResult {
    let temp = TempDir::new("manual-codex")?;
    let repo_root = temp.path().join("repo");
    let worktree = temp.path().join("wt-476");
    init_git_repo(&repo_root)?;
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["worktree", "add", "-b", "issue-476-workflow"])
        .arg(&worktree)
        .status()?;
    assert!(status.success(), "git worktree add failed");
    let config_path = write_profileless_core_config(&temp.path().join("cfg"), &repo_root)?;
    let mut sources = RunSources::load_file(&config_path)?;
    let mut budget = agent_supervisor_planning::budget::BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let dispatch = sources.dispatch.ok_or("expected dispatch config")?;
    let store = StateStore::new(temp.path().join("state"), RunMode::Live);
    let now = ts("2026-12-31T10:00:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-manual-476")?,
        DecisionKind::parse("issue_start")?,
        vec![EventId::Ticket {
            tracker: Tracker::GithubIssues,
            ticket_id: ExternalId::parse("476")?,
            state: TicketState::parse("open")?,
            updated_at: now.clone(),
        }],
        NonEmptyText::parse("Start issue 476")?,
        now,
    )?;
    state.insert_pending_decision(decision.clone())?;
    let candidate = make_candidate(
        decision.id().as_str(),
        "acme/service#476",
        CandidateKind::Issue,
        vec!["alice"],
        false,
        false,
    )?;
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: ManualCodexRunner {
            repo_root,
            worktree,
            calls: RefCell::new(Vec::new()),
        },
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![decision],
    };
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    lock.save_state(&state)?;
    let (outcome, _) =
        dispatcher.dispatch_planned(&lock, &mut state, &batch, &[candidate], &sources.planning)?;
    assert_eq!(outcome, WakeupOutcome::Skipped);
    assert!(state.planning().executions.is_empty());
    assert!(state.planning().session_cleanups.is_empty());
    let calls = dispatcher.commands.calls.borrow();
    assert!(!calls.iter().any(|(prog, args)| {
        let sub = args.first().map(String::as_str);
        let action = args.get(1).map(String::as_str);
        (prog == "hc" && matches!(sub, Some("send" | "keys" | "kill" | "rm")))
            || (prog == "herdr-app"
                && matches!(
                    action,
                    Some("space.new" | "tab.new" | "pane.close" | "space.close")
                ))
    }));
    lock.release()?;
    Ok(())
}

struct NonGitSpaceRunner {
    inner: FakeCoreCommandRunner,
    non_git_dir: PathBuf,
}

impl DispatchCommand for NonGitSpaceRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        if program == "hc" && args.first().map(String::as_str) == Some("ls") {
            let mut payload = self.inner.hc_ls_payload();
            if let Some(terminals) = payload.get_mut("terminals").and_then(Value::as_array_mut) {
                terminals.insert(
                    0,
                    json!({
                        "address": "t1",
                        "agent": "fish",
                        "cwd": self.non_git_dir.to_string_lossy(),
                        "state": "live",
                        "status": null,
                        "turn": 0
                    }),
                );
            }
            return Ok(payload);
        }
        if program == "hc"
            && args.first().map(String::as_str) == Some("get")
            && args.last().map(String::as_str) == Some("t1")
        {
            return Ok(json!({
                "address": "t1",
                "argv": ["fish"],
                "cwd": self.non_git_dir.to_string_lossy(),
                "labels": { "herdr.space": "sp_home", "herdr.tab": "tb_home" },
                "state": "live",
                "status": null,
                "reported": false,
                "turn": 0
            }));
        }
        if program == "herdr-app" && args.first().map(String::as_str) == Some("ls") {
            let mut payload = self.inner.app_ls_payload();
            if let Some(spaces) = payload.get_mut("spaces").and_then(Value::as_array_mut) {
                spaces.insert(
                    0,
                    json!({
                        "id": "sp_home",
                        "name": "home",
                        "folder": self.non_git_dir.to_string_lossy(),
                        "machine": null,
                        "active": false,
                        "tabs": [{ "id": "tb_home", "active": true, "terminals": [{ "terminal": "t1", "pane": "p1" }] }]
                    }),
                );
            }
            return Ok(payload);
        }
        self.inner.run(program, args)
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        let non_git_str = self.non_git_dir.to_string_lossy();
        if program == "git" && args.iter().any(|arg| arg == non_git_str.as_ref()) {
            let output = Command::new("git").args(args).output().map_err(|err| {
                RunError::WakeupDispatch {
                    message: err.to_string(),
                }
            })?;
            if output.status.success() {
                return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
            }
            return Err(RunError::WakeupDispatch {
                message: format!(
                    "git rejected operation: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        self.inner.run_text(program, args)
    }
}

#[test]
fn core_dispatch_ignores_non_git_herdr_app_space_without_failing_dispatch() -> TestResult {
    let temp = TempDir::new("non-git-space")?;
    let non_git_dir = temp.path().join("home-dir");
    fs::create_dir_all(&non_git_dir)?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let worktree = temp.path().join("wt-476");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: NonGitSpaceRunner {
            inner: FakeCoreCommandRunner::new(
                CoreScenarioMode::Normal,
                fixture.repo_root,
                worktree,
            ),
            non_git_dir,
        },
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        &[fixture.candidate],
        &fixture.policy,
    )?;
    assert_eq!(outcome, WakeupOutcome::Sent);
    assert!(state.planning().executions.contains_key("acme/service#476"));
    lock.release()?;
    Ok(())
}

#[test]
fn core_dispatch_preserves_error_on_broken_worktree_git_file() -> TestResult {
    let temp = TempDir::new("broken-wt-space")?;
    let broken_wt = temp.path().join("broken-worktree");
    fs::create_dir_all(&broken_wt)?;
    fs::write(
        broken_wt.join(".git"),
        "gitdir: /nonexistent/agent-supervisor/missing-admin-dir\n",
    )?;
    let fixture = setup_dispatch_fixture(&temp, "core")?;
    let worktree = temp.path().join("wt-476");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: NonGitSpaceRunner {
            inner: FakeCoreCommandRunner::new(
                CoreScenarioMode::Normal,
                fixture.repo_root,
                worktree.clone(),
            ),
            non_git_dir: broken_wt,
        },
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-31T10:01:00Z")?,
        route: codex_route(),
        decisions: vec![fixture.decision],
    };
    let RunLockAcquisition::Acquired(lock) = fixture.store.try_acquire_run_lock()? else {
        return Err("lock busy".into());
    };
    let mut state = lock.load_state()?.ok_or("missing state")?;
    let err = dispatcher
        .dispatch_planned(
            &lock,
            &mut state,
            &batch,
            &[fixture.candidate],
            &fixture.policy,
        )
        .err()
        .ok_or("expected broken worktree .git error to stay visible")?;
    let msg = err.to_string();
    assert!(
        msg.contains("git rejected operation:")
            && (msg.contains("not a git repository") || msg.contains("gitfile")),
        "{msg}"
    );
    assert!(!worktree.exists());
    assert!(state.planning().executions.is_empty());
    lock.release()?;
    Ok(())
}

struct ClaudeReviewCoreRunner {
    repo_root: PathBuf,
    worktree_path: PathBuf,
    claude_config_dir: Option<PathBuf>,
    timeout_at_idle_prompt: bool,
    space_created: RefCell<bool>,
    status_state: RefCell<Option<String>>,
    status_ms: RefCell<u64>,
    session_id: RefCell<Option<String>>,
    spawned_argv: RefCell<Vec<String>>,
    sent_prompts: RefCell<Vec<String>>,
    calls: RefCell<Vec<(String, Vec<String>)>>,
}

impl ClaudeReviewCoreRunner {
    const fn new(
        repo_root: PathBuf,
        worktree_path: PathBuf,
        claude_config_dir: Option<PathBuf>,
        timeout_at_idle_prompt: bool,
    ) -> Self {
        Self {
            repo_root,
            worktree_path,
            claude_config_dir,
            timeout_at_idle_prompt,
            space_created: RefCell::new(false),
            status_state: RefCell::new(None),
            status_ms: RefCell::new(1_700_000_000_000),
            session_id: RefCell::new(None),
            spawned_argv: RefCell::new(Vec::new()),
            sent_prompts: RefCell::new(Vec::new()),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn encode_claude_project_dir(path: &Path) -> String {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        canonical
            .to_string_lossy()
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect()
    }

    fn write_entry_skill_transcript(&self) -> Result<(), RunError> {
        let (Some(config_dir), Some(session_id)) = (
            self.claude_config_dir.as_ref(),
            self.session_id.borrow().clone(),
        ) else {
            return Ok(());
        };
        let project_dir = config_dir
            .join("projects")
            .join(Self::encode_claude_project_dir(&self.worktree_path));
        fs::create_dir_all(&project_dir).map_err(|err| RunError::WakeupDispatch {
            message: err.to_string(),
        })?;
        let line = json!({
            "type": "user",
            "message": { "content": "<command-name>/pr-verdict</command-name>" }
        });
        fs::write(
            project_dir.join(format!("{session_id}.jsonl")),
            format!("{line}\n"),
        )
        .map_err(|err| RunError::WakeupDispatch {
            message: err.to_string(),
        })
    }

    fn hc_ls_payload(&self) -> Value {
        if !*self.space_created.borrow() {
            return json!({ "terminals": [], "hidden_finished": 0 });
        }
        let status = self.status_state.borrow().clone();
        let agent = if status.is_some() {
            "claude-code"
        } else {
            "fish"
        };
        json!({
            "terminals": [{
                "address": "t84",
                "agent": agent,
                "cwd": self.worktree_path.to_string_lossy(),
                "state": "live",
                "status": status,
                "turn": 0
            }],
            "hidden_finished": 0
        })
    }

    fn hc_get_payload(&self, address: &str) -> Result<Value, RunError> {
        if !*self.space_created.borrow() || address != "t84" {
            return Err(RunError::WakeupDispatch {
                message: format!(
                    r#"hc rejected operation: {{"error":{{"kind":"not_found","message":"no terminal {address}"}}}}"#
                ),
            });
        }
        let status = self
            .status_state
            .borrow()
            .as_ref()
            .map(|state| json!({ "state": state, "app": "claude-code" }));
        let status_ms = status.as_ref().map(|_| *self.status_ms.borrow());
        Ok(json!({
            "address": "t84",
            "name": null,
            "argv": self.spawned_argv.borrow().clone(),
            "cwd": self.worktree_path.to_string_lossy(),
            "labels": {
                "herdr.space": "sp84",
                "herdr.tab": "tb84",
                "agent-supervisor.managed": "1",
                "agent-supervisor.harness": "claude",
                "agent-supervisor.name": "acme-service-7",
                "agent-supervisor.checkout": self.worktree_path.to_string_lossy(),
                "agent-supervisor.repo-root": self.repo_root.to_string_lossy()
            },
            "state": "live",
            "status": status,
            "status_ms": status_ms,
            "reported": status.is_some(),
            "turn": 0
        }))
    }

    fn app_ls_payload(&self) -> Value {
        if !*self.space_created.borrow() {
            return json!({ "spaces": [], "recent": [] });
        }
        json!({
            "spaces": [{
                "id": "sp84",
                "name": "acme/service#7",
                "folder": self.worktree_path.to_string_lossy(),
                "machine": null,
                "active": false,
                "tabs": [{
                    "id": "tb84",
                    "active": true,
                    "terminals": [{ "terminal": "t84", "pane": "p84" }]
                }]
            }],
            "recent": []
        })
    }
    fn run_hc(&self, args: &[String]) -> Result<Value, RunError> {
        match args.first().map(String::as_str) {
            Some("server") => Ok(json!({"version": "0.1.23", "live": 0})),
            Some("ls") => Ok(self.hc_ls_payload()),
            Some("get") => {
                let addr = args.last().map(String::as_str).unwrap_or_default();
                self.hc_get_payload(addr)
            }
            Some("label") => Ok(json!({"address": "t84"})),
            Some("wait") => {
                let has_settings = self
                    .spawned_argv
                    .borrow()
                    .iter()
                    .any(|arg| arg == "--settings");
                if self.timeout_at_idle_prompt || !has_settings {
                    *self.status_state.borrow_mut() = None;
                    Ok(json!({
                        "terminal": "t84",
                        "ended": false,
                        "reason": "timeout",
                        "status": null,
                        "turn": 0,
                        "children": []
                    }))
                } else {
                    *self.status_state.borrow_mut() = Some("idle".to_owned());
                    Ok(json!({
                        "terminal": "t84",
                        "ended": true,
                        "reason": "status",
                        "status": "idle",
                        "turn": 0,
                        "children": []
                    }))
                }
            }
            Some("send") => {
                if let Some(prompt) = args.last() {
                    self.sent_prompts.borrow_mut().push(prompt.clone());
                }
                *self.status_state.borrow_mut() = Some("working".to_owned());
                *self.status_ms.borrow_mut() += 1000;
                self.write_entry_skill_transcript()?;
                Ok(json!({ "started": true, "status": "idle", "turn": 0 }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected hc args: {args:?}"),
            }),
        }
    }

    fn run_herdr_app(&self, args: &[String]) -> Result<Value, RunError> {
        match args.first().map(String::as_str) {
            Some("status") => Ok(json!({"space": "sp0", "errors": []})),
            Some("ls") => Ok(self.app_ls_payload()),
            Some("do") if args.get(1).map(String::as_str) == Some("space.new") => {
                let payload: Value = serde_json::from_str(args.get(2).map_or("{}", String::as_str))
                    .map_err(|err| RunError::WakeupDispatch {
                        message: err.to_string(),
                    })?;
                let launch_argv: Vec<String> = payload
                    .get("argv")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let sid = launch_argv.windows(2).find_map(|pair| match pair {
                    [flag, val] if flag == "--session-id" => Some(val.clone()),
                    _ => None,
                });
                *self.session_id.borrow_mut() = sid;
                *self.spawned_argv.borrow_mut() = launch_argv;
                *self.space_created.borrow_mut() = true;
                Ok(json!({ "space": "sp84", "tab": "tb84", "terminal": "t84" }))
            }
            Some("do") if args.get(1).map(String::as_str) == Some("space.close") => {
                *self.space_created.borrow_mut() = false;
                *self.status_state.borrow_mut() = None;
                Ok(json!({ "ok": true }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected herdr-app args: {args:?}"),
            }),
        }
    }
}

impl DispatchCommand for ClaudeReviewCoreRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        assert_ne!(program, "herdr");
        match program {
            "hc" => self.run_hc(args),
            "herdr-app" => self.run_herdr_app(args),
            "gh" => {
                if args.first().map(String::as_str) == Some("pr")
                    && args.get(1).map(String::as_str) == Some("view")
                {
                    Ok(json!({
                        "number": 7,
                        "title": "Review PR 7",
                        "body": "Body",
                        "url": "https://github.com/acme/service/pull/7",
                        "headRefName": "feat/review-7",
                        "headRefOid": PR_HEAD_SHA,
                        "baseRefName": "main",
                        "author": { "login": "contributor" },
                        "reviews": [],
                        "comments": [],
                        "requested_reviewers": [{ "login": "alice" }]
                    }))
                } else {
                    Ok(json!([[]]))
                }
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected program: {program} {args:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        if program == "hc" && args.first().map(String::as_str) == Some("read") {
            return Ok(
                "────────────────────────────────────────\n❯\n────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts\n"
                    .to_owned(),
            );
        }
        if program == "git" {
            let joined = args.join(" ");
            if joined.contains("worktree list --porcelain -z") {
                let mut out = format!(
                    "worktree {}\0HEAD {PR_HEAD_SHA}\0branch refs/heads/main\0\0",
                    self.repo_root.display()
                );
                if self.worktree_path.exists() {
                    let _ = write!(
                        out,
                        "worktree {}\0HEAD {PR_HEAD_SHA}\0branch refs/heads/feat/review-7\0\0",
                        self.worktree_path.display()
                    );
                }
                return Ok(out);
            }
            if joined.contains("worktree add") {
                fs::create_dir_all(&self.worktree_path).map_err(|err| {
                    RunError::WakeupDispatch {
                        message: err.to_string(),
                    }
                })?;
                return Ok(String::new());
            }
            if joined.contains("rev-parse --verify") {
                return Ok(PR_HEAD_SHA.to_owned());
            }
            if joined.contains("rev-parse HEAD") {
                return Ok(PR_HEAD_SHA.to_owned());
            }
            if joined.contains("remote.origin.url") {
                return Ok("git@github.com:acme/service.git".to_owned());
            }
            if joined.contains("branch --show-current") {
                return Ok("feat/review-7".to_owned());
            }
            if joined.contains("status --porcelain") {
                return Ok(String::new());
            }
            if joined.contains("worktree remove") || joined.contains("worktree prune") {
                let _ = fs::remove_dir_all(&self.worktree_path);
                return Ok(String::new());
            }
        }
        Err(RunError::WakeupDispatch {
            message: format!("unexpected text command: {program} {args:?}"),
        })
    }
}

fn write_claude_review_core_config(
    config_dir: &Path,
    checkout: &Path,
    settings_path: Option<&Path>,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(
        config_dir.join("prompts/review.md"),
        "Review PR {{pr.id}} at {{pr.head}}.",
    )?;
    let settings_line = settings_path.map_or_else(String::new, |path| {
        format!("settings = {:?}\n", path.to_string_lossy())
    });
    let config_path = config_dir.join("config.toml");
    let body = format!(
        r#"version = 1
skills = ["pr-verdict"]

[profiles.claude_review]
harness = "claude"
provider_pool = "codex"
{settings_line}
[workflows.review.steps.start]
profile = "claude_review"
on = ["review_requested"]
priority = 80
action = "agent"
prompt = "prompts/review.md"
skills = ["pr-verdict"]
entry_skill = "pr-verdict"
entry_skill_args = "{{{{pr.id}}}} — review head {{{{pr.head}}}}"
variables = ["pr.id", "pr.head"]
required_variables = ["pr.id", "pr.head"]

[contexts.personal]
workflows = ["review"]

[contexts.personal.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "assigned"
user = "alice"
herdr_runtime = "core"
"#,
        checkout.display()
    );
    fs::write(&config_path, body)?;
    Ok(config_path)
}

fn review_pr_for_core() -> Result<PullRequest, Box<dyn Error>> {
    let raw = json!({
        "forge": "github",
        "repository": "acme/service",
        "number": 7,
        "title": "Review PR 7",
        "state": "open",
        "is_draft": false,
        "head_sha": PR_HEAD_SHA,
        "author": "contributor",
        "source_branch": "feat/review-7",
        "destination_branch": "main",
        "updated_at": "2026-12-31T10:00:00Z",
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": [],
        "requested_reviewers": ["alice"]
    });
    Ok(serde_json::from_value(raw)?)
}

fn seed_core_review_fixture(
    temp: &TempDir,
    settings_path: Option<&Path>,
) -> Result<(DispatchFixture, PullRequest), Box<dyn Error>> {
    let config_dir = temp.path().join("config");
    let state_dir = temp.path().join("state");
    let repo_root = temp.path().join("repo");
    init_git_repo(&repo_root)?;
    let config_path = write_claude_review_core_config(&config_dir, &repo_root, settings_path)?;

    let mut sources = RunSources::load_file(&config_path)?;
    let mut budget = agent_supervisor_planning::budget::BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    let dispatch = sources.dispatch.ok_or("expected dispatch config")?;
    let store = StateStore::new(&state_dir, RunMode::Live);

    let now = ts("2026-12-31T10:00:00Z")?;
    let pr = review_pr_for_core()?;
    let mut state = MachineState::empty(RunMode::Live, now.clone());
    let adapter_result = AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: now.clone(),
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        tickets: Vec::new(),
        pull_requests: vec![pr.clone()],
        partial_errors: Vec::new(),
    })?;
    state.upsert_adapter(adapter_result);
    let decision_id = DecisionId::parse("review_requested-acme-service-7")?;
    let decision = DecisionRecord::new_pending(
        decision_id.clone(),
        DecisionKind::parse("review_requested")?,
        vec![pr.head_event_id()],
        NonEmptyText::parse("Review requested on acme/service#7")?,
        now,
    )?;
    state.insert_pending_decision(decision.clone())?;
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("could not acquire state lock".into());
    };
    lock.save_state(&state)?;
    lock.release()?;

    let candidate = make_candidate(
        decision_id.as_str(),
        "acme/service#7",
        CandidateKind::Review,
        vec!["alice"],
        false,
        false,
    )?;
    Ok((
        DispatchFixture {
            config_path,
            repo_root,
            store,
            policy: sources.planning,
            dispatch,
            candidate,
            decision,
        },
        pr,
    ))
}

#[test]
fn core_review_launch_uses_same_readiness_path_as_ticket_launch_and_sends_task() -> TestResult {
    let temp = TempDir::new("core-review-ready")?;
    let claude_config = temp.path().join("claude-config");
    fs::create_dir_all(&claude_config)?;
    let settings_path = temp.path().join("claude-settings.json");
    fs::write(
        &settings_path,
        json!({
            "env": {
                "CLAUDE_CONFIG_DIR": claude_config.to_string_lossy(),
                "CLAUDE_CODE_DISABLE_TERMINAL_TITLE": "1"
            }
        })
        .to_string(),
    )?;
    let (fixture, pr) = seed_core_review_fixture(&temp, Some(&settings_path))?;
    let pr_work_key = format!("pr:{}", pr.key());
    let worktree = temp.path().join("wt-review-7");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: ClaudeReviewCoreRunner::new(
            fixture.repo_root,
            worktree,
            Some(claude_config),
            false,
        ),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let herdr = MixedSnapshotSource(empty_core_snapshot_with_tui_unavailable()?);
    let adapter = StaticGithubSource(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts("2026-12-31T10:01:00Z")?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        tickets: Vec::new(),
        pull_requests: vec![pr],
        partial_errors: Vec::new(),
    })?);
    let policies = RunPolicies {
        planning: fixture.policy.clone(),
        wakeup: agent_supervisor_planning::wakeup::WakeupPolicy::default(),
        blocked: agent_supervisor_runtime::run::BlockedConfig::default(),
        blocked_scope: agent_supervisor_runtime::run::BlockedScope::default(),
        budget: agent_supervisor_planning::budget::BudgetPolicy::default(),
    };
    let report = run_pass_with_planning(
        &fixture.store,
        ts("2026-12-31T10:01:00Z")?,
        &herdr,
        &[&adapter],
        &StaticCodexQuota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(report.sent_decisions.len(), 1);

    let argv = dispatcher.commands.spawned_argv.borrow().clone();
    assert_eq!(argv.first().map(String::as_str), Some("claude"));
    assert!(argv.iter().any(|arg| arg == "--settings"), "{argv:?}");
    assert!(argv.iter().any(|arg| arg == "--session-id"), "{argv:?}");
    assert!(
        argv.iter().any(|arg| arg == "--append-system-prompt-file"),
        "{argv:?}"
    );
    let sent = dispatcher.commands.sent_prompts.borrow().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent.first()
            .is_some_and(|prompt| prompt.starts_with("/pr-verdict ")),
        "{sent:?}"
    );

    let state = fixture
        .store
        .load_state()?
        .ok_or("missing persisted state")?;
    let exec = state
        .planning()
        .executions
        .get(&pr_work_key)
        .ok_or_else(|| {
            format!(
                "expected Core review execution for {pr_work_key}, got {:?}",
                state.planning().executions.keys().collect::<Vec<_>>()
            )
        })?;
    assert_eq!(exec.runtime, HerdrRuntime::Core);
    assert!(exec.verified);
    Ok(())
}

#[test]
fn core_start_timeout_at_idle_prompt_closes_terminal_and_avoids_awaiting_human() -> TestResult {
    let temp = TempDir::new("core-review-timeout-prompt")?;
    let (fixture, pr) = seed_core_review_fixture(&temp, None)?;
    let worktree = temp.path().join("wt-review-timeout");
    let dispatcher = WorkflowDispatcher {
        config: fixture.dispatch,
        commands: ClaudeReviewCoreRunner::new(fixture.repo_root, worktree.clone(), None, true),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let herdr = MixedSnapshotSource(empty_core_snapshot_with_tui_unavailable()?);
    let adapter = StaticGithubSource(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: ts("2026-12-31T10:01:00Z")?,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)?,
        tickets: Vec::new(),
        pull_requests: vec![pr],
        partial_errors: Vec::new(),
    })?);
    let policies = RunPolicies {
        planning: fixture.policy.clone(),
        wakeup: agent_supervisor_planning::wakeup::WakeupPolicy::default(),
        blocked: agent_supervisor_runtime::run::BlockedConfig::default(),
        blocked_scope: agent_supervisor_runtime::run::BlockedScope::default(),
        budget: agent_supervisor_planning::budget::BudgetPolicy::default(),
    };
    let report = run_pass_with_planning(
        &fixture.store,
        ts("2026-12-31T10:01:00Z")?,
        &herdr,
        &[&adapter],
        &StaticCodexQuota,
        &dispatcher,
        &policies,
    )?;
    assert!(report.sent_decisions.is_empty());

    let argv = dispatcher.commands.spawned_argv.borrow().clone();
    assert!(
        argv.windows(2)
            .any(|pair| matches!(pair, [flag, val] if flag == "--settings" && val == "{}")),
        "Claude Core review launch without profile settings must pass --settings '{{}}': {argv:?}"
    );
    assert!(
        !*dispatcher.commands.space_created.borrow(),
        "orphaned idle Core space must be closed on start timeout"
    );
    assert!(
        !worktree.exists(),
        "newly created worktree must be removed after orphaned idle timeout"
    );
    assert!(
        report.partial_errors.iter().any(|err| err
            .code()
            .map(agent_supervisor_domain::ErrorCode::as_str)
            == Some("dispatch_failed")),
        "expected retryable supervisor dispatch_failed diagnostic: {:?}",
        report.partial_errors
    );

    let persisted = fixture
        .store
        .load_state()?
        .ok_or("missing persisted state")?;
    assert!(
        persisted
            .decisions()
            .iter()
            .all(|d| d.status() != DecisionStatus::AwaitingHuman),
        "start timeout at idle prompt must not create an awaiting_human decision: {:?}",
        persisted.decisions()
    );
    assert!(
        persisted
            .find_decision(fixture.decision.id())
            .is_some_and(|d| d.status() == DecisionStatus::Pending)
    );
    assert!(persisted.planning().executions.is_empty());
    assert!(persisted.planning().session_cleanups.is_empty());
    assert!(
        persisted
            .planning()
            .retry_after
            .contains_key(fixture.decision.id().as_str())
    );
    Ok(())
}
