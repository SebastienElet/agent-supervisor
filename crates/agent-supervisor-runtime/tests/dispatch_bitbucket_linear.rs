use std::{
    cell::{Cell, RefCell},
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, BktTransport, digest_bitbucket},
    linear::parse_response as parse_linear_response,
};
use agent_supervisor_config::WorkflowForge;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, ApiConsumption, EventId, ExternalId, Forge, NonEmptyText,
    PullRequestKey, PullRequestNumber, RepositoryId, Timestamp,
};
use agent_supervisor_planning::{
    Candidate, CandidateKind, ForgeRequest, Priority, Readiness, Reason, StepTrigger,
};
use agent_supervisor_process::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
};
use agent_supervisor_runtime::run::{
    AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies, WakeupBatch,
    WakeupDispatcher,
    dispatch::{DispatchCommand, WorkflowDispatcher},
    run_pass_with_planning,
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
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json").to_owned(),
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
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

struct EmptyHerdr;
impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!(
            "../../../tests/fixtures/herdr/snapshot_no_agents.json"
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
                    "completion_seq": Value::Null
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
    let responses = json!({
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
    });
    let config = BitbucketConfig::cloud_sources(vec![RepositoryId::parse(REPO)?], false)?;
    Ok(digest_bitbucket(
        &config,
        None,
        now,
        &StubBktTransport(responses),
    )?)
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
                        .any(|arg| arg.contains("# Workflow ticket / resume_pr"))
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
    state.upsert_adapter(bitbucket_snapshot(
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
                        .any(|arg| arg.contains("# Workflow ticket / review_pr"))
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
                    && args
                        .iter()
                        .any(|arg| arg.contains("# Workflow ticket / start"))
                    && args.iter().any(|arg| arg.contains("ACME-42"))
                    && args
                        .iter()
                        .any(|arg| arg.contains("Implement direct workflow dispatch for ACME-42"))
            }));
        }

        dispatcher.commands.calls.borrow_mut().clear();
        "idle".clone_into(&mut dispatcher.commands.status.borrow_mut());
        let resumed = linear_pass(&store, "2026-12-16T11:15:00Z", 1, &dispatcher, &policies)?;
        assert_eq!(resumed.sent_decisions.len(), 1);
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
                            .any(|arg| arg.contains("# Workflow ticket / resume_ticket"))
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
