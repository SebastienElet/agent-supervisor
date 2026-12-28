use std::{
    cell::{Cell, RefCell},
    error::Error,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, BktTransport, digest_bitbucket},
    linear::{
        LinearConfig, LinearError, LinearRequest, LinearResponse, LinearTransport,
        parse_response as parse_linear_response,
    },
    polling::POLL_INTERVAL_CODE,
};
use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    EventId, ExternalId, Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequestKey,
    PullRequestNumber, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, ForgeRequest, Priority, Readiness, Reason, StepTrigger,
};
use agent_supervisor_process::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::run::{
    AdapterSource, BitbucketAdapterSource, DisabledWakeupDispatcher, HerdrSource,
    LinearAdapterSource, RunError, RunPolicies, WakeupBatch, WakeupDispatcher,
    dispatch::{DispatchCommand, WorkflowDispatcher},
    preview_pass, run_pass_with_planning,
    sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::{
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, RunLock, RunLockAcquisition,
        RunMode, StateStore,
    },
};
use serde_json::{Value, json};

mod discovery;
mod finished_pr;
mod step_log_resilience;

type TestResult = Result<(), Box<dyn Error>>;

const REPO: &str = "acme-corp/service";
const FULL_SHA: &str = "a1b2c3d4e5f60123456789abcdef0123456789ab";
const SHORT_SHA: &str = "a1b2c3d4e5f6";
const PIPELINE_UUID: &str = "{11111111-2222-3333-4444-555555555555}";
const STEP_UUID: &str = "{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}";

fn temp_dir(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "dispatch-bb-linear-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(root.join("prompts"))?;
    Ok(root)
}

fn ts(raw: &str) -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse(raw)?)
}

struct Quota;
impl CodexbarRunner for Quota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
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

struct EmptyHerdr;
impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!(
            "../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))
    }
}

struct StaticAdapter {
    id: AdapterId,
    result: AdapterResult,
}

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.id
    }
    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.result.clone())
    }
}

struct StubBktTransport(Value);
impl BktTransport for StubBktTransport {
    fn get(
        &self,
        path: &str,
    ) -> Result<String, agent_supervisor_collect::bitbucket::BitbucketError> {
        self.0.get(path).map(ToString::to_string).ok_or_else(|| {
            agent_supervisor_collect::bitbucket::BitbucketError::Transport(format!(
                "unexpected bkt path {path}"
            ))
        })
    }
}

struct DispatchFixtureCommands {
    calls: RefCell<Vec<(String, Vec<String>)>>,
    origin: RefCell<String>,
    branch: RefCell<String>,
    exists: Cell<bool>,
    has_agent: Cell<bool>,
    status: RefCell<String>,
    seq: Cell<u64>,
    completion: Cell<Option<u64>>,
    pr_head: RefCell<String>,
    status_state: RefCell<String>,
    status_description: RefCell<String>,
    step_log: RefCell<String>,
    linear_error: Cell<bool>,
}

impl Default for DispatchFixtureCommands {
    fn default() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            origin: RefCell::new("git@bitbucket.org:acme-corp/service.git".to_owned()),
            branch: RefCell::new("ACME-42-workflow".to_owned()),
            exists: Cell::new(false),
            has_agent: Cell::new(false),
            status: RefCell::new("idle".to_owned()),
            seq: Cell::new(1),
            completion: Cell::new(None),
            pr_head: RefCell::new(SHORT_SHA.to_owned()),
            status_state: RefCell::new("FAILED".to_owned()),
            status_description: RefCell::new("test failed: assertion mismatch".to_owned()),
            step_log: RefCell::new("error[E0308]: mismatched types\n".to_owned()),
            linear_error: Cell::new(false),
        }
    }
}

impl HerdrSource for DispatchFixtureCommands {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let present = self.exists.get() && self.has_agent.get();
        let status = self.status.borrow();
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
                "idle": usize::from(present && *status == "idle"),
                "working": usize::from(present && *status == "working"),
                "blocked": usize::from(present && *status == "blocked"),
                "done": usize::from(present && *status == "done"),
                "unknown": usize::from(present && *status == "unknown")
            },
            "agents": agents,
            "active_issue_sessions": []
        }))
        .map_err(HerdrError::InvalidJson)
    }
}

impl DispatchCommand for DispatchFixtureCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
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
                Ok(json!({
                    "result": {
                        "snapshot": {
                            "workspaces": if present {
                                json!([{"workspace_id": "w1", "worktree": {"checkout_path": "/tmp/acme-corp/service"}}])
                            } else {
                                json!([])
                            },
                            "panes": if present {
                                json!([{"workspace_id": "w1", "terminal_id": "term-1", "pane_id": "pane-1"}])
                            } else {
                                json!([])
                            },
                            "agents": if present { json!([session]) } else { json!([]) }
                        }
                    }
                }))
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
            ("herdr", ["agent", "prompt", "pane-1", ..]) => {
                self.seq.set(self.seq.get() + 1);
                "working".clone_into(&mut self.status.borrow_mut());
                Ok(json!({"result": {}}))
            }
            ("bkt", ["api", path, ..]) => self.handle_bkt_json(path),
            ("gh", ["pr", "list", ..]) => Ok(json!([])),
            ("linear", ["api", ..]) => {
                if self.linear_error.get() {
                    return Ok(json!({"errors": [{"message": "forbidden"}]}));
                }
                Ok(json!({
                    "data": {
                        "issue": {
                            "identifier": "ACME-42",
                            "title": "Ship Bitbucket and Linear dispatch",
                            "description": "Implement direct workflow dispatch for ACME-42",
                            "url": "https://linear.app/acme/issue/ACME-42"
                        }
                    }
                }))
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match (program, words.as_slice()) {
            ("git", ["-C", _, "branch", "--show-current"]) => Ok(self.branch.borrow().clone()),
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => {
                Ok(self.origin.borrow().clone())
            }
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => Ok(
                "worktree /tmp/acme-corp/service\0HEAD abc\0branch refs/heads/main\0\0".to_owned(),
            ),
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => Ok(FULL_SHA.to_owned()),
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            ("bkt", ["api", path, ..])
                if *path
                    == "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D/log" =>
            {
                Ok(self.step_log.borrow().clone())
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected text command {program} {words:?}"),
            }),
        }
    }
}

impl DispatchFixtureCommands {
    fn handle_bkt_json(&self, path: &str) -> Result<Value, RunError> {
        match path {
            "/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100"
            | "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/comments?pagelen=100" => {
                Ok(json!({"values": []}))
            }
            "/repositories/acme-corp/service/pullrequests/42" => Ok(json!({
                "id": 42,
                "title": "Fix billing pipeline",
                "description": "Neutral Bitbucket PR body",
                "links": {"html": {"href": "https://bitbucket.org/acme-corp/service/pull-requests/42"}},
                "source": {
                    "commit": {"hash": *self.pr_head.borrow()},
                    "branch": {"name": *self.branch.borrow()}
                },
                "destination": {
                    "branch": {"name": "main"},
                    "repository": {"full_name": "acme-corp/service"}
                },
                "author": {"uuid": "{work-bot}"}
            })),
            "/repositories/acme-corp/service/commit/a1b2c3d4e5f6" => Ok(json!({
                "hash": FULL_SHA
            })),
            "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/statuses?pagelen=100" => {
                Ok(json!({
                    "values": [{
                        "key": "tests:unit",
                        "state": *self.status_state.borrow(),
                        "name": "Unit tests",
                        "description": *self.status_description.borrow()
                    }]
                }))
            }
            "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D" => {
                Ok(json!({
                    "uuid": PIPELINE_UUID,
                    "target": {"commit": {"hash": FULL_SHA}},
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }))
            }
            "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps/%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D" => {
                Ok(json!({
                    "uuid": STEP_UUID,
                    "name": "Cargo check",
                    "state": {"name": "COMPLETED", "result": {"name": "FAILED"}}
                }))
            }
            other => Err(RunError::WakeupDispatch {
                message: format!("unexpected bkt api path: {other}"),
            }),
        }
    }
}

fn write_bitbucket_linear_config(
    root: &std::path::Path,
    forge: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    fs::write(
        root.join("prompts/start.md"),
        "Start {{ticket.id}} in {{repo}}: {{ticket.title}} | {{ticket.acceptance}} | {{ticket.links}}",
    )?;
    fs::write(
        root.join("prompts/pr.md"),
        "Work on PR {{pr.id}} in {{repo}}: {{pr.title}} ({{pr.head}}) {{pr.url}}",
    )?;
    let config_path = root.join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"version = 1
skills = ["implement", "tdd", "review"]

[bitbucket]
bkt_context = "work-bkt"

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
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]
required_variables = ["ticket.id", "ticket.title"]
next = {{ pr_opened = "wait_ci", resume = "resume_ticket" }}

[workflows.ticket.steps.resume_ticket]
on = ["resume"]
when = ["open"]
priority = 80
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id", "ticket.title", "ticket.description", "ticket.acceptance", "ticket.links"]

[workflows.ticket.steps.wait_ci]
on = ["ci_passed"]
priority = 10
action = "wait"
next = {{ ci_failed = "fix_ci", review_requested = "review_pr", resume = "resume_pr" }}

[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
prompt = "prompts/pr.md"
skills = ["tdd"]
variables = ["repo", "pr.id", "pr.title", "pr.description", "pr.url", "pr.head", "pr.base", "pr.author"]
required_variables = ["pr.id", "pr.head"]
next = {{ resume = "resume_pr" }}

[workflows.ticket.steps.review_pr]
on = ["review_requested"]
priority = 100
action = "agent"
prompt = "prompts/pr.md"
skills = ["review"]
variables = ["repo", "pr.id", "pr.title", "pr.url", "pr.head", "pr.author"]

[workflows.ticket.steps.resume_pr]
on = ["resume"]
priority = 75
action = "agent"
prompt = "prompts/pr.md"
skills = ["implement"]
variables = ["repo", "pr.id", "pr.title", "pr.url", "pr.head"]

[contexts.work]
bot = "{{work-bot}}"

[contexts.work.repositories."{REPO}"]
forge = "{forge}"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
user = "linear-user-1"
workflows = ["ticket"]
"#
        ),
    )?;
    Ok(config_path)
}

fn load_sources(config_path: &Path) -> Result<RunSources, Box<dyn Error>> {
    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(config_path.to_path_buf()),
        ..SourceOverrides::default()
    })?;
    let mut budget = agent_supervisor_planning::budget::BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    Ok(sources)
}

fn bitbucket_pass(
    store: &StateStore,
    at: &str,
    step_state: &str,
    status_state: &str,
    comments: usize,
    dispatcher: &WorkflowDispatcher<DispatchFixtureCommands>,
    policies: &RunPolicies,
) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
    let adapter = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_snapshot(step_state, status_state, comments, ts(at)?)?,
    };
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        &dispatcher.commands,
        &[&adapter],
        &Quota,
        dispatcher,
        policies,
    )?)
}

fn linear_pass(
    store: &StateStore,
    at: &str,
    comments: usize,
    dispatcher: &WorkflowDispatcher<DispatchFixtureCommands>,
    policies: &RunPolicies,
) -> Result<agent_supervisor_runtime::run::RunReport, Box<dyn Error>> {
    let adapter = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(comments, ts(at)?)?,
    };
    Ok(run_pass_with_planning(
        store,
        ts(at)?,
        &EmptyHerdr,
        &[&adapter],
        &Quota,
        dispatcher,
        policies,
    )?)
}

fn review_pr_fixture() -> Result<(DecisionRecord, Candidate), Box<dyn Error>> {
    let pr_key = PullRequestKey::new(
        Forge::Bitbucket,
        RepositoryId::parse(REPO)?,
        PullRequestNumber::new(42)?,
    );
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("bb-review-1")?,
        DecisionKind::parse("review_requested")?,
        vec![EventId::PullRequestHead {
            pr: pr_key.clone(),
            head_sha: agent_supervisor_domain::CommitSha::parse(FULL_SHA)?,
        }],
        NonEmptyText::parse("Review requested on Bitbucket PR")?,
        ts("2026-12-16T11:00:00Z")?,
    )?;
    let candidate = Candidate {
        id: "bb-review-1".to_owned(),
        work_id: format!("pr:{pr_key}"),
        repository: Some(RepositoryId::parse(REPO)?),
        human_request: None,
        trigger: StepTrigger::ReviewRequested {
            request: ForgeRequest {
                forge: Forge::Bitbucket,
                id: ExternalId::parse("req-42")?,
            },
        },
        readiness: Readiness::Ready,
        step_score: None,
        kind: CandidateKind::Review,
        issue: false,
        resume_authorized: false,
        priority: Priority::P2,
        queued_at: ts("2026-12-16T11:00:00Z")?,
        author: None,
        assignees: Vec::new(),
        labels: Vec::new(),
        open: true,
        linked_pr: true,
        active_session: false,
        metadata_complete: true,
        dependencies: Vec::new(),
        available: true,
    };
    Ok((decision, candidate))
}

fn bitbucket_snapshot(
    step_state: &str,
    status_state: &str,
    comment_count: usize,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let responses = bitbucket_responses_json(step_state, status_state, comment_count);
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        now,
        &StubBktTransport(responses),
    )?)
}

fn bitbucket_review_snapshot(
    step_state: &str,
    status_state: &str,
    comment_count: usize,
    now: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    let mut snapshot = serde_json::to_value(bitbucket_snapshot(
        step_state,
        status_state,
        comment_count,
        now,
    )?)?;
    let pr = snapshot
        .pointer_mut("/pull_requests/0")
        .ok_or("PR fixture")?;
    pr["review_viewer"] = json!("{reader}");
    pr["requested_reviewers"] = json!(["{reader}"]);
    Ok(serde_json::from_value(snapshot)?)
}

fn linear_snapshot(comment_count: usize, now: Timestamp) -> Result<AdapterResult, Box<dyn Error>> {
    let conn = |nodes| json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}});
    let mut comments = Vec::new();
    if comment_count > 0 {
        comments.push(json!({
            "id": "comment-1",
            "user": {"id": "reviewer-1"},
            "createdAt": "2026-12-16T11:05:00Z",
            "updatedAt": "2026-12-16T11:05:00Z"
        }));
    }
    let body = json!({
        "data": {
            "issues": conn(json!([{
                "id": "linear-uuid-42",
                "identifier": "ACME-42",
                "title": "Ship Bitbucket and Linear dispatch",
                "state": {"type": "unstarted"},
                "createdAt": "2026-12-15T14:00:00Z",
                "updatedAt": "2026-12-16T11:00:00Z",
                "priority": 2,
                "description": "Implement direct workflow dispatch for ACME-42",
                "creator": {"id": "linear-user-1"},
                "assignee": {"id": "linear-user-1"},
                "labels": conn(json!([])),
                "comments": conn(json!(comments))
            }]))
        }
    })
    .to_string();
    Ok(parse_linear_response(&body, now)?)
}

fn acquire_lock(store: &StateStore) -> Result<RunLock, Box<dyn Error>> {
    match store.try_acquire_run_lock()? {
        RunLockAcquisition::Acquired(lock) => Ok(lock),
        RunLockAcquisition::Busy => Err("busy lock".into()),
    }
}

fn assert_bitbucket_ci_fix_calls(calls: &[(String, Vec<String>)]) {
    assert!(!calls.iter().any(|(program, _)| program == "gh"));
    assert!(calls.iter().any(|(program, args)| {
        program == "bkt"
            && args
                .windows(2)
                .any(|pair| pair == ["--context", "work-bkt"])
            && args.iter().any(|arg| arg.contains("/pullrequests/42"))
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "bkt" && args.iter().any(|arg| arg.ends_with("/log"))
    }));
    assert!(calls.iter().any(|(program, args)| {
        program == "herdr"
            && args.get(1).is_some_and(|sub| sub == "prompt")
            && args.iter().any(|arg| arg.contains("Work on PR"))
            && args.iter().any(|arg| arg.contains(FULL_SHA))
    }));
}

#[test]
fn bitbucket_repository_resolves_workflow_and_dispatches_ci_failed_resume_and_ci_passed()
-> TestResult {
    let root = temp_dir("bb-full")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    assert_eq!(
        dispatch.entry(&RepositoryId::parse(REPO)?).map(|e| e.forge),
        Some(WorkflowForge::Bitbucket)
    );
    assert_eq!(dispatch.bkt_context.as_deref(), Some("work-bkt"));

    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    bitbucket_pass(
        &store,
        "2026-12-16T11:00:00Z",
        "SUCCESSFUL",
        "SUCCESSFUL",
        1,
        &dispatcher,
        &policies,
    )?;
    let failed_report = bitbucket_pass(
        &store,
        "2026-12-16T11:12:00Z",
        "FAILED",
        "SUCCESSFUL",
        1,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(failed_report.sent_decisions.len(), 1);
    assert_bitbucket_ci_fix_calls(&dispatcher.commands.calls.borrow());

    bitbucket_pass(
        &store,
        "2026-12-16T11:25:00Z",
        "SUCCESSFUL",
        "SUCCESSFUL",
        1,
        &dispatcher,
        &policies,
    )?;
    let state = store.load_state()?.ok_or("state after ci_passed")?;
    assert!(
        state
            .decisions()
            .iter()
            .all(|decision| decision.kind().as_str() != "ci_passed")
    );
    assert!(state.history().iter().any(|decision| {
        decision.kind().as_str() == "ci_passed" && decision.status() == DecisionStatus::Obsolete
    }));

    dispatcher.commands.calls.borrow_mut().clear();
    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    let resume_report = bitbucket_pass(
        &store,
        "2026-12-16T11:40:00Z",
        "SUCCESSFUL",
        "SUCCESSFUL",
        2,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(resume_report.sent_decisions.len(), 1);
    let resumed_state = store.load_state()?.ok_or("state after resume_pr")?;
    assert_eq!(
        resumed_state
            .planning()
            .executions
            .get("pr:bitbucket:acme-corp/service#42")
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("ticket", "resume_pr"))
    );
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "prompt")
                    && args
                        .iter()
                        .any(|arg| arg.contains("Work on PR") && arg.contains(FULL_SHA))
            })
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn bitbucket_review_requested_pr_opened_transition_and_origin_guard_work() -> TestResult {
    let root = temp_dir("bb-review-and-guard")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let mut state = agent_supervisor_store::store::MachineState::empty(
        RunMode::Live,
        ts("2026-12-16T11:00:00Z")?,
    );
    state.upsert_adapter(bitbucket_review_snapshot(
        "FAILED",
        "SUCCESSFUL",
        1,
        ts("2026-12-16T11:00:00Z")?,
    )?);

    let (review_decision, review_candidate) = review_pr_fixture()?;
    state.insert_pending_decision(review_decision.clone())?;
    state.planning_mut().executions.insert(
        review_candidate.work_id.clone(),
        Execution {
            profile: None,
            decision_id: "prior-start".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term-1".to_owned(),
            before_seq: 0,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-16T11:00:00Z")?,
        route: agent_supervisor_process::route::route_with_runner(&Quota),
        decisions: vec![review_decision],
    };

    let bad_origin = WorkflowDispatcher {
        config: dispatch.clone(),
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    "git@github.com:acme-corp/service.git".clone_into(&mut bad_origin.commands.origin.borrow_mut());
    let lock = acquire_lock(&store)?;
    let err = bad_origin
        .dispatch_planned(
            &lock,
            &mut state.clone(),
            &batch,
            std::slice::from_ref(&review_candidate),
            &sources.planning,
        )
        .err()
        .ok_or("expected origin mismatch error")?;
    assert!(err.to_string().contains("trusted checkout origin"), "{err}");

    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(true);
    dispatcher.commands.has_agent.set(true);
    let (outcome, _) = dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&review_candidate),
        &sources.planning,
    )?;
    assert_eq!(outcome, agent_supervisor_runtime::run::WakeupOutcome::Sent);
    assert_eq!(
        state
            .planning()
            .executions
            .get(&review_candidate.work_id)
            .map(|e| (e.workflow.as_str(), e.step.as_str())),
        Some(("ticket", "review_pr"))
    );
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "prompt")
                    && args
                        .iter()
                        .any(|arg| arg.contains("Work on PR") && arg.contains(FULL_SHA))
            })
    );
    lock.release()?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn linear_ticket_starts_and_resumes_through_direct_dispatch_for_bitbucket_and_github_targets()
-> TestResult {
    for (forge, origin) in [
        ("bitbucket", "git@bitbucket.org:acme-corp/service.git"),
        ("github", "git@github.com:acme-corp/service.git"),
    ] {
        let root = temp_dir(&format!("linear-{forge}"))?;
        let config_path = write_bitbucket_linear_config(&root, forge)?;
        let sources = load_sources(&config_path)?;
        let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
        assert_eq!(dispatch.linear_workspace.as_deref(), Some("work-linear"));

        let store = StateStore::new(root.join("state"), RunMode::Live);
        let dispatcher = WorkflowDispatcher {
            config: dispatch,
            commands: DispatchFixtureCommands::default(),
            notifications: Box::new(DisabledWakeupDispatcher),
        };
        origin.clone_into(&mut dispatcher.commands.origin.borrow_mut());
        let policies = RunPolicies {
            planning: sources.planning,
            ..RunPolicies::default()
        };

        let baseline = linear_pass(&store, "2026-12-16T11:00:00Z", 0, &dispatcher, &policies)?;
        assert_eq!(baseline.pending_decisions.len(), 1);
        let baseline_plan = baseline.plan.ok_or("baseline plan")?;
        assert_eq!(baseline_plan.items.len(), 1);
        assert_eq!(
            baseline_plan.items.first().map(|item| item.reason),
            Some(Reason::Selected)
        );

        let started = linear_pass(&store, "2026-12-16T11:02:00Z", 0, &dispatcher, &policies)?;
        assert_eq!(started.sent_decisions.len(), 1);
        {
            let calls = dispatcher.commands.calls.borrow();
            assert!(!calls.iter().any(|(program, _)| program == "gh"));
            assert!(calls.iter().any(|(program, args)| {
                program == "linear"
                    && args
                        .windows(2)
                        .any(|pair| pair == ["--workspace", "work-linear"])
            }));
            assert!(calls.iter().any(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "create")
                    && args.iter().any(|arg| arg == "ACME-42-workflow")
            }));
            assert!(calls.iter().any(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "prompt")
                    && args.iter().any(|arg| arg.contains("Start "))
                    && args.iter().any(|arg| arg.contains("ACME-42"))
                    && args
                        .iter()
                        .any(|arg| arg.contains("Implement direct workflow dispatch for ACME-42"))
            }));
        }
        let started_state = store.load_state()?.ok_or("state after linear start")?;
        assert_eq!(
            started_state
                .planning()
                .executions
                .get("ACME-42")
                .map(|e| (e.workflow.as_str(), e.step.as_str())),
            Some(("ticket", "start"))
        );

        dispatcher.commands.calls.borrow_mut().clear();
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
        let resumed = linear_pass(&store, "2026-12-16T11:15:00Z", 1, &dispatcher, &policies)?;
        assert_eq!(resumed.sent_decisions.len(), 1);
        let resumed_state = store.load_state()?.ok_or("state after linear resume")?;
        assert_eq!(
            resumed_state
                .planning()
                .executions
                .get("ACME-42")
                .map(|e| (e.workflow.as_str(), e.step.as_str())),
            Some(("ticket", "resume_ticket"))
        );
        assert!(
            dispatcher
                .commands
                .calls
                .borrow()
                .iter()
                .any(|(program, args)| {
                    program == "herdr"
                        && args.get(1).is_some_and(|sub| sub == "prompt")
                        && args
                            .iter()
                            .any(|arg| arg.contains("Start ") && arg.contains("ACME-42"))
                })
        );
        let _ = fs::remove_dir_all(&root);
    }
    Ok(())
}

#[test]
fn linear_graphql_errors_fail_closed_before_herdr_launch() -> TestResult {
    let root = temp_dir("linear-error")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.linear_error.set(true);
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    linear_pass(&store, "2026-12-16T11:00:00Z", 0, &dispatcher, &policies)?;
    assert!(linear_pass(&store, "2026-12-16T11:02:00Z", 0, &dispatcher, &policies).is_err());
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "herdr")
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn bitbucket_infrastructure_ci_failure_requests_intervention_via_bkt_without_code_fix() -> TestResult
{
    let root = temp_dir("bb-ci-infra")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    "503 service unavailable: runner lost"
        .clone_into(&mut dispatcher.commands.status_description.borrow_mut());
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        ..RunPolicies::default()
    };

    let baseline_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_snapshot("SUCCESSFUL", "SUCCESSFUL", 1, ts("2026-12-16T11:00:00Z")?)?,
    };
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&baseline_bb],
        &Quota,
        &dispatcher,
        &policies,
    )?;

    let infra_failed_bb = StaticAdapter {
        id: AdapterId::Bitbucket,
        result: bitbucket_snapshot("SUCCESSFUL", "FAILED", 1, ts("2026-12-16T11:12:00Z")?)?,
    };
    let report = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&infra_failed_bb],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert!(report.sent_decisions.is_empty());
    let mut state = store.load_state()?.ok_or("state")?;
    state.set_live_adapters(std::slice::from_ref(&infra_failed_bb.result));
    let intervention = state
        .decisions()
        .iter()
        .find(|decision| decision.kind().as_str() == "ci_intervention")
        .ok_or("expected ci_intervention decision")?
        .clone();
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "gh")
    );
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, args)| {
                program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt")
            })
    );

    dispatcher.commands.calls.borrow_mut().clear();
    let action = dispatcher.evaluate_ci_intervention(
        &intervention,
        &state,
        &EmptyHerdr.read_snapshot()?,
        &sources.planning,
        std::slice::from_ref(&intervention),
    )?;
    assert_eq!(
        action,
        agent_supervisor_runtime::run::CiInterventionAction::Deliver
    );
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "bkt")
    );
    assert!(
        !dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, _)| program == "gh")
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn cli_overrides_propagate_to_dispatch_and_unmanaged_linear_tickets_never_launch() -> TestResult {
    let root = temp_dir("overrides-and-guards")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = RunSources::load(&SourceOverrides {
        config: Some(config_path),
        bitbucket_bkt_context: Some("cli-bkt".to_owned()),
        linear_workspace: Some("cli-linear".to_owned()),
        ..SourceOverrides::default()
    })?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    assert_eq!(dispatch.bkt_context.as_deref(), Some("cli-bkt"));
    assert_eq!(dispatch.linear_workspace.as_deref(), Some("cli-linear"));

    let mut untargeted = sources.planning;
    untargeted.linear_targets.clear();
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let linear = StaticAdapter {
        id: AdapterId::Linear,
        result: linear_snapshot(0, ts("2026-12-16T11:00:00Z")?)?,
    };
    let policies = RunPolicies {
        planning: untargeted,
        ..RunPolicies::default()
    };
    for minute in [0, 2] {
        let report = run_pass_with_planning(
            &store,
            ts(&format!("2026-12-16T11:{minute:02}:00Z"))?,
            &EmptyHerdr,
            &[&linear],
            &Quota,
            &dispatcher,
            &policies,
        )?;
        assert!(report.sent_decisions.is_empty());
        let plan = report.plan.ok_or("plan")?;
        assert_eq!(
            plan.items.first().map(|item| item.reason),
            Some(Reason::NeedsTriage)
        );
    }
    assert!(dispatcher.commands.calls.borrow().is_empty());
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

struct CountingLinearTransport {
    body: String,
    calls: Rc<Cell<usize>>,
}

impl LinearTransport for CountingLinearTransport {
    fn execute(&self, _request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        self.calls.set(self.calls.get() + 1);
        Ok(LinearResponse {
            status_code: 200,
            headers: std::collections::BTreeMap::new(),
            body: self.body.clone(),
        })
    }
}

struct CountingHerdr {
    reads: Cell<usize>,
    appear_active_on_read: Option<usize>,
}

impl HerdrSource for CountingHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        let read = self.reads.get();
        self.reads.set(read + 1);
        let mut value =
            serde_json::to_value(EmptyHerdr.read_snapshot()?).map_err(HerdrError::InvalidJson)?;
        if self
            .appear_active_on_read
            .is_some_and(|threshold| read >= threshold)
        {
            *value
                .get_mut("active_issue_sessions")
                .ok_or(HerdrError::EmptySnapshot)? = json!(["ACME-42"]);
        }
        serde_json::from_value(value).map_err(HerdrError::InvalidJson)
    }
}

fn bitbucket_responses_json(step_state: &str, status_state: &str, comment_count: usize) -> Value {
    let mut comments = vec![json!({
        "id": 9001,
        "user": {"uuid": "{bob}"},
        "created_on": "2026-12-16T10:00:00+00:00",
        "updated_on": "2026-12-16T10:00:01+00:00",
        "deleted": false
    })];
    if comment_count > 1 {
        comments.push(json!({
            "id": 9002,
            "user": {"uuid": "{reviewer}"},
            "created_on": "2026-12-16T11:05:00+00:00",
            "updated_on": "2026-12-16T11:05:00+00:00",
            "deleted": false
        }));
    }
    json!({
        "/repositories/acme-corp/service/pullrequests?state=OPEN&pagelen=50": {
            "values": [{
                "id": 42,
                "title": "Fix billing pipeline",
                "state": "OPEN",
                "draft": false,
                "source": {"commit": {"hash": SHORT_SHA}},
                "author": {"uuid": "{work-bot}"},
                "updated_on": "2026-12-16T11:00:00+00:00"
            }]
        },
        "/repositories/acme-corp/service/commit/a1b2c3d4e5f6": {
            "type": "commit",
            "hash": FULL_SHA
        },
        "/repositories/acme-corp/service/commit/a1b2c3d4e5f60123456789abcdef0123456789ab/statuses?pagelen=100": {
            "values": [{
                "key": "tests:unit",
                "state": status_state,
                "updated_on": "2026-12-16T11:01:00+00:00",
                "name": "Unit tests"
            }]
        },
        "/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100": {
            "values": comments
        },
        "/repositories/acme-corp/service/pullrequests/42/tasks?pagelen=100": {
            "values": []
        },
        "/repositories/acme-corp/service/pipelines?target.commit.hash=a1b2c3d4e5f60123456789abcdef0123456789ab&pagelen=100": {
            "values": [{
                "uuid": PIPELINE_UUID,
                "build_number": 9,
                "target": {"commit": {"hash": FULL_SHA}},
                "state": {"name": "COMPLETED", "result": {"name": step_state}},
                "created_on": "2026-12-16T10:30:00+00:00",
                "completed_on": "2026-12-16T11:01:00+00:00"
            }]
        },
        "/repositories/acme-corp/service/pipelines/%7B11111111-2222-3333-4444-555555555555%7D/steps?pagelen=100": {
            "values": [{
                "uuid": STEP_UUID,
                "name": "Cargo check",
                "run_number": 1,
                "state": {"name": "COMPLETED", "result": {"name": step_state}},
                "started_on": "2026-12-16T10:30:00+00:00",
                "completed_on": "2026-12-16T11:01:00+00:00"
            }]
        }
    })
}

fn linear_response_body() -> String {
    let conn = |nodes| json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}});
    json!({
        "data": {
            "issues": conn(json!([{
                "id": "linear-uuid-42",
                "identifier": "ACME-42",
                "title": "Ship Bitbucket and Linear dispatch",
                "state": {"type": "unstarted"},
                "createdAt": "2026-12-15T14:00:00Z",
                "updatedAt": "2026-12-16T11:00:00Z",
                "priority": 2,
                "description": "Implement direct workflow dispatch for ACME-42",
                "creator": {"id": "linear-user-1"},
                "assignee": {"id": "linear-user-1"},
                "labels": conn(json!([])),
                "comments": conn(json!([]))
            }]))
        }
    })
    .to_string()
}

fn assert_poll_interval_preview_behavior(
    store: &StateStore,
    linear: &LinearAdapterSource<CountingLinearTransport>,
    policies: &RunPolicies,
) -> TestResult {
    let bb_failing_ci = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(bitbucket_responses_json("FAILED", "SUCCESSFUL", 1)),
    );
    let failing_plan = preview_pass(
        store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&bb_failing_ci, linear],
        &Quota,
        policies,
    )?
    .plan
    .ok_or("failing preview plan")?;
    assert!(
        failing_plan.items.iter().any(|item| {
            item.candidate.work_id == "pr:bitbucket:acme-corp/service#42"
                && item.reason == Reason::Selected
        }),
        "Bitbucket candidate must remain Selected instead of DEGRADED: {:?}",
        failing_plan.items
    );
    assert!(
        failing_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.candidate.available),
        "Linear ticket must remain present and available in plan: {:?}",
        failing_plan.items
    );
    assert!(
        failing_plan
            .items
            .iter()
            .all(|item| item.reason != Reason::Degraded),
        "no candidate should be DEGRADED on poll_interval skip: {:?}",
        failing_plan.items
    );

    let bb_green = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(bitbucket_responses_json("SUCCESSFUL", "SUCCESSFUL", 1)),
    );
    let preview_herdr = CountingHerdr {
        reads: Cell::new(0),
        appear_active_on_read: None,
    };
    let preview_plan = preview_pass(
        store,
        ts("2026-12-16T11:12:00Z")?,
        &preview_herdr,
        &[&bb_green, linear],
        &Quota,
        policies,
    )?
    .plan
    .ok_or("preview plan")?;
    assert!(preview_herdr.reads.get() >= 2);
    assert!(
        preview_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::Selected),
        "expected ACME-42 selected in preview plan, got {:?}",
        preview_plan.items
    );

    let active_on_verify_herdr = CountingHerdr {
        reads: Cell::new(0),
        appear_active_on_read: Some(1),
    };
    let blocked_plan = preview_pass(
        store,
        ts("2026-12-16T11:12:00Z")?,
        &active_on_verify_herdr,
        &[&bb_green, linear],
        &Quota,
        policies,
    )?
    .plan
    .ok_or("blocked plan")?;
    assert!(
        blocked_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::ActiveSession),
        "dispatch verification must still refresh Herdr and block active sessions: {:?}",
        blocked_plan.items
    );
    Ok(())
}

#[test]
fn dispatch_verification_preserves_collected_data_when_adapters_skip_for_poll_interval()
-> TestResult {
    let root = temp_dir("poll-interval-verify")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    let linear_calls = Rc::new(Cell::new(0));
    let linear = LinearAdapterSource::new(
        LinearConfig::new("ACME".to_owned())?,
        CountingLinearTransport {
            body: linear_response_body(),
            calls: Rc::clone(&linear_calls),
        },
    );
    let bb_green = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(bitbucket_responses_json("SUCCESSFUL", "SUCCESSFUL", 1)),
    );

    let baseline = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&bb_green, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    assert_eq!(baseline.pending_decisions.len(), 1);
    assert_eq!(linear_calls.get(), 1);

    assert_poll_interval_preview_behavior(&store, &linear, &policies)?;

    let live = run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&bb_green, &linear],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let live_plan = live.plan.ok_or("live plan")?;
    assert!(
        live_plan
            .items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::Selected),
        "expected ACME-42 selected in live plan, got {:?}",
        live_plan.items
    );
    assert!(
        live_plan
            .items
            .iter()
            .all(|item| item.reason != Reason::Degraded),
        "Bitbucket candidates must not become DEGRADED in live plan: {:?}",
        live_plan.items
    );
    assert_eq!(live.sent_decisions.len(), 1);
    assert_eq!(
        linear_calls.get(),
        5,
        "each pass after baseline must poll Linear once and skip verification via poll_interval"
    );
    let observations = agent_supervisor_runtime::observations::Observations::load(store.paths())?;
    let observed_linear = observations
        .adapters
        .iter()
        .find(|adapter| adapter.adapter() == AdapterId::Linear)
        .ok_or("observed Linear adapter")?;
    assert_eq!(observed_linear.tickets().len(), 1);
    assert!(observed_linear.partial_errors().is_empty());
    assert!(
        dispatcher
            .commands
            .calls
            .borrow()
            .iter()
            .any(|(program, args)| {
                program == "herdr"
                    && args.get(1).is_some_and(|sub| sub == "prompt")
                    && args.iter().any(|arg| arg.contains("ACME-42"))
            })
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

struct SequenceLinearAdapter {
    results: RefCell<std::collections::VecDeque<Result<AdapterResult, RunError>>>,
}

impl AdapterSource for SequenceLinearAdapter {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.results
            .borrow_mut()
            .pop_front()
            .ok_or(RunError::InvalidConfig {
                reason: "exhausted sequence adapter",
            })?
    }
}

fn linear_error_result(
    now: Timestamp,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: now,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 0, None, None, None)?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors,
    })?)
}

fn assert_verification_error_blocks_dispatch(
    label: &str,
    t0: &Timestamp,
    t1: &Timestamp,
    first_call: Result<AdapterResult, RunError>,
    second_call: Result<AdapterResult, RunError>,
    expect_err: bool,
) -> TestResult {
    let root = temp_dir(&format!("verify-error-{label}"))?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    let adapter = SequenceLinearAdapter {
        results: RefCell::new(
            [Ok(linear_snapshot(0, t0.clone())?), first_call, second_call].into(),
        ),
    };

    run_pass_with_planning(
        &store,
        t0.clone(),
        &EmptyHerdr,
        &[&adapter],
        &Quota,
        &dispatcher,
        &policies,
    )?;
    let outcome = run_pass_with_planning(
        &store,
        t1.clone(),
        &EmptyHerdr,
        &[&adapter],
        &Quota,
        &dispatcher,
        &policies,
    );
    if expect_err {
        assert!(outcome.is_err(), "{label}: expected fatal error");
    } else {
        let report = outcome?;
        assert!(
            report.sent_decisions.is_empty(),
            "{label}: unsafe dispatch must be prevented"
        );
        let plan = report.plan.ok_or("plan")?;
        assert!(
            plan.selected().next().is_none(),
            "{label}: degraded verification must select nothing, got {:?}",
            plan.items
        );
    }
    assert!(
        dispatcher.commands.calls.borrow().is_empty(),
        "{label}: Herdr/forge must not be invoked on error"
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn real_adapter_errors_during_dispatch_verification_still_prevent_unsafe_dispatch() -> TestResult {
    let t0 = ts("2026-12-16T11:00:00Z")?;
    let t1 = ts("2026-12-16T11:02:00Z")?;

    let partial_degraded = linear_error_result(
        t1.clone(),
        vec![PartialError::new(
            PartialErrorScope::Adapter,
            Some(ErrorCode::parse("graphql_truncated")?),
            NonEmptyText::parse("Linear pagination failed")?,
        )],
    )?;
    let mixed_poll_and_error = linear_error_result(
        t1.clone(),
        vec![
            PartialError::new(
                PartialErrorScope::Adapter,
                Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
                NonEmptyText::parse("poll interval")?,
            ),
            PartialError::new(
                PartialErrorScope::Adapter,
                Some(ErrorCode::parse("linear_partial")?),
                NonEmptyText::parse("unexpected upstream failure")?,
            ),
        ],
    )?;

    for (label, first_call, second_call, expect_err) in [
        (
            "partial-adapter-error",
            Ok(linear_snapshot(0, t1.clone())?),
            Ok(partial_degraded.clone()),
            false,
        ),
        (
            "mixed-poll-and-real-error",
            Ok(linear_snapshot(0, t1.clone())?),
            Ok(mixed_poll_and_error),
            false,
        ),
        (
            "pre-existing-degraded-then-poll-interval",
            Ok(partial_degraded),
            Ok(linear_error_result(
                t1.clone(),
                vec![PartialError::new(
                    PartialErrorScope::Adapter,
                    Some(ErrorCode::parse(POLL_INTERVAL_CODE)?),
                    NonEmptyText::parse("poll interval")?,
                )],
            )?),
            false,
        ),
        (
            "fatal-transport-error",
            Ok(linear_snapshot(0, t1.clone())?),
            Err(RunError::Linear(LinearError::new("network timeout"))),
            true,
        ),
    ] {
        assert_verification_error_blocks_dispatch(
            label,
            &t0,
            &t1,
            first_call,
            second_call,
            expect_err,
        )?;
    }
    Ok(())
}

#[test]
fn poll_interval_skip_preserves_prior_scoped_bitbucket_partial_error() -> TestResult {
    let root = temp_dir("scoped-partial-poll-skip")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    let linear = LinearAdapterSource::new(
        LinearConfig::new("ACME".to_owned())?,
        CountingLinearTransport {
            body: linear_response_body(),
            calls: Rc::new(Cell::new(0)),
        },
    );
    let bb_baseline = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(bitbucket_responses_json("SUCCESSFUL", "SUCCESSFUL", 1)),
    );
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:00:00Z")?,
        &EmptyHerdr,
        &[&bb_baseline, &linear],
        &Quota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let bb_failed_ci = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(bitbucket_responses_json("FAILED", "SUCCESSFUL", 1)),
    );
    run_pass_with_planning(
        &store,
        ts("2026-12-16T11:12:00Z")?,
        &EmptyHerdr,
        &[&bb_failed_ci, &linear],
        &Quota,
        &DisabledWakeupDispatcher,
        &policies,
    )?;

    let mut broken_pr = bitbucket_responses_json("FAILED", "SUCCESSFUL", 1);
    broken_pr
        .as_object_mut()
        .ok_or("responses object")?
        .remove("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100");
    let bb_partial_error = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?,
        StubBktTransport(broken_pr),
    );
    let report = preview_pass(
        &store,
        ts("2026-12-16T11:24:00Z")?,
        &EmptyHerdr,
        &[&bb_partial_error, &linear],
        &Quota,
        &policies,
    )?;
    let plan = report.plan.ok_or("plan")?;
    assert!(
        plan.items.iter().any(|item| {
            item.candidate.work_id == "pr:bitbucket:acme-corp/service#42"
                && item.reason == Reason::Degraded
        }),
        "pre-existing PR partial error must stay Degraded after poll_interval skip: {:?}",
        plan.items
    );
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.work_id == "ACME-42" && item.reason == Reason::Selected),
        "healthy Linear ticket must still be Selected: {:?}",
        plan.items
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn bitbucket_reads_pending_reviewers_for_the_selected_account() -> TestResult {
    let mut responses = bitbucket_responses_json("SUCCESSFUL", "SUCCESSFUL", 0);
    let replies = responses.as_object_mut().ok_or("Bitbucket replies")?;
    replies.insert("/user".to_owned(), json!({"uuid": "{reader}"}));
    let listing = format!("/repositories/{REPO}/pullrequests?state=OPEN&pagelen=50");
    let mut expanded = replies.remove(&listing).ok_or("PR listing")?;
    let pr = expanded
        .pointer_mut("/values/0")
        .and_then(Value::as_object_mut)
        .ok_or("listed PR")?;
    pr.insert(
        "reviewers".to_owned(),
        json!([{"uuid": "{reader}"}, {"uuid": "{completed}"}]),
    );
    pr.insert(
        "participants".to_owned(),
        json!([{"user": {"uuid": "{completed}"}, "state": "approved"}]),
    );
    replies.insert(
        format!("{listing}&fields=%2Bvalues.reviewers%2C%2Bvalues.participants"),
        expanded,
    );
    let repository = RepositoryId::parse(REPO)?;
    let config = BitbucketConfig::cloud_sources(vec![repository.clone()], false)?
        .with_review_repositories(std::collections::BTreeSet::from([repository]));
    let result = digest_bitbucket(
        &config,
        None,
        ts("2026-12-16T11:00:00Z")?,
        &StubBktTransport(responses),
    )?;
    assert!(result.partial_errors().is_empty());
    let pr = result.pull_requests().first().ok_or("PR")?;
    assert_eq!(
        pr.review_viewer()
            .map(agent_supervisor_domain::ActorId::as_str),
        Some("{reader}")
    );
    let [reviewer] = pr.requested_reviewers().ok_or("reviewers")? else {
        return Err("expected one outstanding reviewer".into());
    };
    assert_eq!(reviewer.as_str(), "{reader}");
    Ok(())
}

#[test]
fn linear_ticket_prompt_equals_substituted_template_without_hardcoded_rules() -> TestResult {
    let root = temp_dir("linear-exact-prompt")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    let policies = RunPolicies {
        planning: sources.planning,
        ..RunPolicies::default()
    };

    linear_pass(&store, "2026-12-16T11:00:00Z", 0, &dispatcher, &policies)?;
    assert_eq!(
        linear_pass(&store, "2026-12-16T11:02:00Z", 0, &dispatcher, &policies)?
            .sent_decisions
            .len(),
        1
    );
    let start_prompt = dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .find_map(|(program, args)| {
            (program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt"))
                .then(|| args.get(3).cloned())
                .flatten()
        })
        .ok_or("Linear start prompt")?;

    dispatcher.commands.calls.borrow_mut().clear();
    "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
    assert_eq!(
        linear_pass(&store, "2026-12-16T11:15:00Z", 1, &dispatcher, &policies)?
            .sent_decisions
            .len(),
        1
    );
    let resume_prompt = dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .find_map(|(program, args)| {
            (program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt"))
                .then(|| args.get(3).cloned())
                .flatten()
        })
        .ok_or("Linear resume prompt")?;

    let expected = concat!(
        "Start \n```text\nACME-42\n```\n in \n```text\nacme-corp/service\n```\n",
        ": \n```text\nShip Bitbucket and Linear dispatch\n```\n",
        " | \n```text\nImplement direct workflow dispatch for ACME-42\n```\n",
        " | \n```text\nhttps://linear.app/acme/issue/ACME-42\n```\n",
    );
    assert_eq!(start_prompt, expected);
    assert_eq!(resume_prompt, expected);

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn pull_request_review_prompt_equals_substituted_template_without_hardcoded_rules() -> TestResult {
    let root = temp_dir("pr-review-exact-prompt")?;
    let config_path = write_bitbucket_linear_config(&root, "bitbucket")?;
    let sources = load_sources(&config_path)?;
    let dispatch = sources.dispatch.clone().ok_or("dispatch config")?;
    let store = StateStore::new(root.join("state"), RunMode::Live);
    let mut state = agent_supervisor_store::store::MachineState::empty(
        RunMode::Live,
        ts("2026-12-16T11:00:00Z")?,
    );
    state.upsert_adapter(bitbucket_review_snapshot(
        "SUCCESSFUL",
        "SUCCESSFUL",
        1,
        ts("2026-12-16T11:00:00Z")?,
    )?);
    let (review_decision, review_candidate) = review_pr_fixture()?;
    state.insert_pending_decision(review_decision.clone())?;
    let batch = WakeupBatch {
        evaluated_at: ts("2026-12-16T11:00:00Z")?,
        route: agent_supervisor_process::route::route_with_runner(&Quota),
        decisions: vec![review_decision],
    };
    let dispatcher = WorkflowDispatcher {
        config: dispatch,
        commands: DispatchFixtureCommands::default(),
        notifications: Box::new(DisabledWakeupDispatcher),
    };
    dispatcher.commands.exists.set(true);
    dispatcher.commands.has_agent.set(true);
    let lock = acquire_lock(&store)?;
    dispatcher.dispatch_planned(
        &lock,
        &mut state,
        &batch,
        std::slice::from_ref(&review_candidate),
        &sources.planning,
    )?;
    lock.release()?;

    let prompt = dispatcher
        .commands
        .calls
        .borrow()
        .iter()
        .find_map(|(program, args)| {
            (program == "herdr" && args.get(1).is_some_and(|sub| sub == "prompt"))
                .then(|| args.get(3).cloned())
                .flatten()
        })
        .ok_or("PR review prompt")?;
    let expected = format!(
        "Work on PR \n```text\n42\n```\n in \n```text\n{REPO}\n```\n: \n```text\nFix billing pipeline\n```\n (\n```text\n{FULL_SHA}\n```\n) \n```text\nhttps://bitbucket.org/acme-corp/service/pull-requests/42\n```\n"
    );
    assert_eq!(prompt, expected);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
