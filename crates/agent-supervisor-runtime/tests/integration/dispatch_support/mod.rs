use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    error::Error,
    fs,
    path::PathBuf,
};

use agent_supervisor_collect::github::{GithubRepo, RawGraphqlResponse, parse_graphql_response};
use agent_supervisor_domain::{AdapterId, NonEmptyText, RepositoryId, Timestamp};
use agent_supervisor_planning::{Candidate, CandidateKind, RepositoryPolicy, RepositoryRule};
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    RunError, WakeupBatch, dispatch::DispatchCommand, dispatch::DispatchConfig,
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLock, RunLockAcquisition, RunMode,
    StateStore,
};
use serde_json::{Value, json};

pub type TestResult = Result<(), Box<dyn Error>>;
pub const REPO: &str = "acme-corp/service";
pub const WORK: &str = "acme-corp/service#1";
pub const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

pub fn now() -> Result<Timestamp, Box<dyn Error>> {
    Ok(Timestamp::parse("2026-12-15T14:00:00Z")?)
}

pub struct Harness {
    pub root: PathBuf,
    pub store: StateStore,
    pub state: MachineState,
    pub batch: WakeupBatch,
    pub candidate: Candidate,
    pub policy: PlanPolicy,
}

impl Harness {
    pub fn new(ci: bool) -> Result<Self, Box<dyn Error>> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "workflow-dispatch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("prompts"))?;
        write_workflow(&root)?;
        let store = StateStore::new(root.join("state"), RunMode::Live);
        let mut state = MachineState::empty(RunMode::Live, now()?);
        populate_tickets(&mut state)?;
        let ticket = state
            .adapter(AdapterId::Github)
            .and_then(|adapter| adapter.tickets().first())
            .ok_or("ticket")?;
        let mut candidate = agent_supervisor_planning::Candidate {
            id: "launch-1".to_owned(),
            work_id: WORK.to_owned(),
            repository: Some(RepositoryId::parse(REPO)?),
            human_request: None,
            trigger: agent_supervisor_planning::StepTrigger::default(),
            readiness: agent_supervisor_planning::Readiness::default(),
            step_score: None,
            kind: CandidateKind::Issue,
            issue: true,
            resume_authorized: false,
            priority: agent_supervisor_planning::Priority::default(),
            queued_at: now()?,
            author: Some("work-bot".to_owned()),
            assignees: vec!["work-bot".to_owned()],
            labels: vec![],
            open: true,
            linked_pr: false,
            active_session: false,
            metadata_complete: true,
            dependencies: vec![],
            available: true,
        };
        let event = ticket.event_id();
        let mut events = vec![event];
        if ci {
            populate_ci(&mut state, &mut candidate, &mut events)?;
        }
        let decision = DecisionRecord::new_pending(
            DecisionId::parse(&candidate.id)?,
            DecisionKind::parse(if ci { "ci_failure" } else { "issue_start" })?,
            events,
            NonEmptyText::parse("Ready workflow step")?,
            now()?,
        )?;
        state.insert_pending_decision(decision.clone())?;
        let route = super::quota_route();
        let batch = WakeupBatch {
            evaluated_at: now()?,
            route,
            decisions: vec![decision],
        };
        let policy = PlanPolicy {
            repositories: BTreeMap::from([(
                RepositoryId::parse(REPO)?,
                RepositoryRule {
                    policy: RepositoryPolicy::Trusted,
                    user: Some("work-bot".to_owned()),
                    active_cap: None,
                },
            )]),
            ..PlanPolicy::default()
        };
        Ok(Self {
            root,
            store,
            state,
            batch,
            candidate,
            policy,
        })
    }
    pub fn config(&self) -> Result<DispatchConfig, Box<dyn Error>> {
        Ok(DispatchConfig {
            config_dir: self.root.clone(),
            config_path: None,
            repositories: BTreeMap::from([(
                RepositoryId::parse(REPO)?,
                agent_supervisor_runtime::run::dispatch::DispatchRepository {
                    context: "work".to_owned(),
                    forge: agent_supervisor_config::WorkflowForge::Github,
                    bot: Some("work-bot".to_owned()),
                    user: Some("work-bot".to_owned()),
                    checkout: PathBuf::from("/tmp/acme-corp/service"),
                },
            )]),
            completion_confirm_secs: std::num::NonZeroU32::new(
                agent_supervisor_runtime::run::dispatch::DEFAULT_COMPLETION_CONFIRM_SECS,
            )
            .ok_or("default completion confirm secs")?,
            bkt_context: None,
            linear_workspace: None,
        })
    }
    pub fn lock(&self) -> Result<RunLock, Box<dyn Error>> {
        match self.store.try_acquire_run_lock()? {
            RunLockAcquisition::Acquired(lock) => Ok(lock),
            RunLockAcquisition::Busy => Err("busy lock".into()),
        }
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub struct Commands {
    pub pane_output: Cell<Option<&'static str>>,
    pub calls: RefCell<Vec<(String, Vec<String>)>>,
    pub detached_calls: RefCell<Vec<(String, Vec<String>)>>,
    pub exists: Cell<bool>,
    pub has_agent: Cell<bool>,
    pub reject_start: Cell<bool>,
    pub blocked_start: Cell<bool>,
    pub creation: Value,
    pub create_rejection: Option<String>,
    pub worktrees: String,
    pub removal: Result<Value, &'static str>,
    pub status: RefCell<String>,
    pub agent: RefCell<String>,
    pub seq: Cell<u64>,
    pub completion: Cell<Option<u64>>,
    pub start_effective: Cell<bool>,
    pub disconnect: Cell<bool>,
    pub check_head: RefCell<String>,
    pub check_keys: RefCell<VecDeque<Option<&'static str>>>,
    pub pr_targets: RefCell<VecDeque<(Option<&'static str>, Option<&'static str>)>>,
    pub pr_head: RefCell<String>,
    pub review_lookup: RefCell<Result<Value, String>>,
    pub reviewer_recheck_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub withdrawal_response: RefCell<Result<Value, String>>,
    pub bkt_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub pr_head_responses: RefCell<VecDeque<String>>,
    pub local_head: RefCell<Result<String, String>>,
    pub checkout_path: RefCell<Option<String>>,
    pub snapshot_responses: RefCell<VecDeque<Result<Value, String>>>,
    pub branch_responses: RefCell<VecDeque<String>>,
    pub origin_responses: RefCell<VecDeque<String>>,
    pub evidence: RefCell<String>,
    pub check_details_url: RefCell<Option<String>>,
    pub failed_job_logs: RefCell<Option<Result<String, String>>>,
}
impl Default for Commands {
    fn default() -> Self {
        Self {
            pane_output: Cell::new(None),
            calls: RefCell::new(vec![]),
            detached_calls: RefCell::new(vec![]),
            exists: Cell::new(true),
            has_agent: Cell::new(true),
            reject_start: Cell::new(false),
            blocked_start: Cell::new(false),
            create_rejection: None,
            creation: json!({"result":{"type":"worktree_created","workspace":{"workspace_id":"w1"},"root_pane":{"pane_id":"pane-1"}}}),
            worktrees: "worktree /tmp/checkout\0HEAD abc\0branch refs/heads/main\0\0".to_owned(),
            removal: Ok(
                json!({"result":{"type":"worktree_removed","workspace_id":"w1","forced":false}}),
            ),
            status: RefCell::new("idle".to_owned()),
            agent: RefCell::new("codex".to_owned()),
            seq: Cell::new(1),
            completion: Cell::new(None),
            start_effective: Cell::new(true),
            disconnect: Cell::new(false),
            check_head: RefCell::new(SHA.to_owned()),
            check_keys: RefCell::new(VecDeque::new()),
            pr_targets: RefCell::new(VecDeque::new()),
            review_lookup: RefCell::new(Ok(json!([[]]))),
            reviewer_recheck_responses: RefCell::new(VecDeque::new()),
            withdrawal_response: RefCell::new(Ok(json!({"requested_reviewers": []}))),
            bkt_responses: RefCell::new(VecDeque::new()),
            pr_head: RefCell::new(SHA.to_owned()),
            pr_head_responses: RefCell::new(VecDeque::new()),
            local_head: RefCell::new(Ok(SHA.to_owned())),
            checkout_path: RefCell::new(Some("/tmp/acme-corp/service".to_owned())),
            snapshot_responses: RefCell::new(VecDeque::new()),
            branch_responses: RefCell::new(VecDeque::new()),
            origin_responses: RefCell::new(VecDeque::new()),
            evidence: RefCell::new("test failed: assertion mismatch".to_owned()),
            check_details_url: RefCell::new(None),
            failed_job_logs: RefCell::new(None),
        }
    }
}
impl Commands {
    fn pull_request(&self, words: &[&str]) -> Value {
        let head = self
            .pr_head_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| self.pr_head.borrow().clone());
        let (destination, author) = if words
            .last()
            .is_some_and(|fields| fields.contains("baseRefName"))
        {
            self.pr_targets
                .borrow_mut()
                .pop_front()
                .unwrap_or((Some("main"), Some("work-bot")))
        } else {
            (None, None)
        };
        json!({"headRefOid":head,"headRefName":"issue-1-workflow","number":7,"title":"Implement result","body":"Neutral PR body","url":"https://github.com/acme-corp/service/pull/7","baseRefName":destination,"author":{"login":author}})
    }
}
impl agent_supervisor_runtime::run::HerdrSource for Commands {
    fn read_snapshot(
        &self,
    ) -> Result<
        agent_supervisor_process::herdr::HerdrSnapshot,
        agent_supervisor_process::herdr::HerdrError,
    > {
        let present = self.exists.get() && self.has_agent.get();
        let status = self.status.borrow();
        let agents = if present {
            vec![
                json!({"terminal_id":"term-1","workspace_id":"w1","tab_id":"tab-1","pane_id":"pane-1","agent":*self.agent.borrow(),"status":*status,"focused":false,"revision":1,"state_change_seq":self.seq.get(),"completion_seq":self.completion.get(),"issue_key":WORK,"repository":REPO}),
            ]
        } else {
            vec![]
        };
        let active = present && matches!(status.as_str(), "working" | "blocked" | "unknown");
        serde_json::from_value(json!({"schema_version":1,"herdr_version":"0.9.5","protocol":22,"counters":{"workspaces":usize::from(present),"tabs":usize::from(present),"panes":usize::from(present),"agents":usize::from(present),"idle":usize::from(present && *status == "idle"),"working":usize::from(present && *status == "working"),"blocked":usize::from(present && *status == "blocked"),"done":usize::from(present && *status == "done"),"unknown":usize::from(present && *status == "unknown")},"agents":agents,"active_issue_sessions":if active {vec![WORK]} else {vec![]}})).map_err(agent_supervisor_process::herdr::HerdrError::InvalidJson)
    }

    fn read_recent_agent_output(
        &self,
        _: &agent_supervisor_process::herdr::AgentSnapshot,
    ) -> Option<String> {
        self.pane_output.get().map(str::to_owned)
    }
}

impl Commands {
    fn github_api_response(&self, words: &[&str]) -> Result<Value, RunError> {
        match words {
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--paginate",
                "--slurp",
            ] if path.contains("/reviews?") => self
                .review_lookup
                .borrow()
                .clone()
                .map_err(|message| RunError::WakeupDispatch { message }),
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--paginate",
                "--slurp",
            ] if path.contains("/comments?") => Ok(json!([[]])),
            ["api", "--hostname", "github.com", "graphql", ..] => {
                if let Some(next) = self.reviewer_recheck_responses.borrow_mut().pop_front() {
                    return next.map_err(|message| RunError::WakeupDispatch { message });
                }
                Ok(json!({
                    "data": {
                        "repository": {
                            "nameWithOwner": REPO,
                            "pullRequest": {
                                "headRefOid": *self.pr_head.borrow(),
                                "baseRefName": "develop",
                                "state": "OPEN",
                                "isDraft": false,
                                "author": { "login": "contributor" },
                                "reviewRequests": {
                                    "pageInfo": { "hasNextPage": false },
                                    "nodes": [
                                        {
                                            "requestedReviewer": {
                                                "__typename": "User",
                                                "login": "work-bot",
                                                "databaseId": 1001
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }))
            }
            [
                "api",
                "--hostname",
                "github.com",
                path,
                "--method",
                "DELETE",
                "-f",
                _,
            ] if path.ends_with("/requested_reviewers") => self
                .withdrawal_response
                .borrow()
                .clone()
                .map_err(|message| RunError::WakeupDispatch { message }),
            ["api", _] => {
                let key = self
                    .check_keys
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or(Some("test"));
                Ok(
                    json!({"name":key,"head_sha":*self.check_head.borrow(),"status":"completed","conclusion":"failure","details_url":*self.check_details_url.borrow(),"output":{"summary":*self.evidence.borrow()}}),
                )
            }
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected GitHub API fixture command {words:?}"),
            }),
        }
    }
}

impl DispatchCommand for Commands {
    fn run(&self, program: &str, args: &[String]) -> Result<Value, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        match (program, words.as_slice()) {
            ("herdr", ["api", "snapshot"]) => {
                if let Some(next) = self.snapshot_responses.borrow_mut().pop_front() {
                    return next.map_err(|message| RunError::WakeupDispatch { message });
                }
                let session = json!({"terminal_id":"term-1","pane_id":"pane-1","agent":if self.has_agent.get() {json!(*self.agent.borrow())} else {Value::Null},"agent_status":*self.status.borrow(),"state_change_seq":self.seq.get(),"completion_seq":self.completion.get()});
                let workspace = self.checkout_path.borrow().as_deref().map_or_else(
                    || json!({"workspace_id":"w1"}),
                    |path| json!({"workspace_id":"w1","worktree":{"checkout_path":path}}),
                );
                Ok(
                    json!({"result":{"snapshot":{"workspaces":if self.exists.get() {json!([workspace])} else {json!([])},"panes":if self.exists.get() {json!([{"workspace_id":"w1","terminal_id":"term-1","pane_id":"pane-1"}])} else {json!([])},"agents":if self.exists.get() {json!([session])} else {json!([])}}}}),
                )
            }
            ("herdr", ["worktree", "create", ..]) if self.create_rejection.is_some() => {
                Err(RunError::WakeupDispatch {
                    message: self.create_rejection.clone().unwrap_or_default(),
                })
            }
            ("herdr", ["worktree", "create" | "open", ..]) => {
                self.exists.set(true);
                Ok(self.creation.clone())
            }
            ("herdr", ["worktree", "remove", "--workspace", "w1"]) => {
                let result = self
                    .removal
                    .clone()
                    .map_err(|message| RunError::WakeupDispatch {
                        message: message.into(),
                    })?;
                self.exists.set(false);
                Ok(result)
            }
            ("herdr", ["workspace", "close", "w1"]) => {
                self.exists.set(false);
                Ok(json!({"result":{"type":"ok"}}))
            }
            ("herdr", ["agent", "start", ..]) => {
                if self.reject_start.get() {
                    return Err(RunError::WakeupDispatch {
                        message: "start rejected".into(),
                    });
                }
                self.has_agent.set(true);
                if self.blocked_start.get() {
                    "blocked".clone_into(&mut self.status.borrow_mut());
                }
                if let Some(kind) = words
                    .windows(2)
                    .find(|pair| pair.first() == Some(&"--kind"))
                    .and_then(|pair| pair.get(1))
                {
                    (*kind).clone_into(&mut self.agent.borrow_mut());
                }
                Ok(json!({"result":{}}))
            }
            ("herdr", ["agent", "prompt", "pane-1", ..]) => {
                if self.start_effective.get() {
                    self.seq.set(self.seq.get() + 1);
                    "working".clone_into(&mut self.status.borrow_mut());
                }
                if self.disconnect.get() {
                    Err(RunError::WakeupDispatch {
                        message: "fixture timeout".to_owned(),
                    })
                } else {
                    Ok(json!({"result":{}}))
                }
            }
            ("gh", ["api", ..]) => self.github_api_response(&words),
            ("bkt", ["api", ..]) => self
                .bkt_responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(format!(
                        "unexpected Bitbucket API fixture command {words:?}"
                    ))
                })
                .map_err(|message| RunError::WakeupDispatch { message }),
            ("gh", ["pr", "list", ..]) => Ok(serde_json::json!([])),
            ("gh", ["pr", "view", ..]) => Ok(self.pull_request(&words)),
            ("gh", ["issue", "view", ..]) => Ok(
                json!({"number":1,"title":"Implement result","body":"Neutral task body","url":"https://github.com/acme-corp/service/issues/1"}),
            ),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture command {program} {words:?}"),
            }),
        }
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        self.calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        match (program, words.as_slice()) {
            ("git", ["-C", _, "branch", "--show-current"]) => Ok(self
                .branch_responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| "issue-1-workflow".to_owned())),
            ("git", ["-C", _, "config", "--local", "--get", "remote.origin.url"]) => Ok(self
                .origin_responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| "git@github.com:acme-corp/service.git".to_owned())),
            ("git", ["-C", _, "worktree", "list", "--porcelain", "-z"]) => {
                Ok(self.worktrees.clone())
            }
            ("git", ["-C", _, "rev-parse", "--verify", "HEAD^{commit}"]) => self
                .local_head
                .borrow()
                .clone()
                .map_err(|message| RunError::WakeupDispatch { message }),
            ("git", ["-C", _, "cat-file", "-e", _] | ["-C", _, "status", "--porcelain"]) => {
                Ok(String::new())
            }
            ("gh", ["run", "view", "--repo", _, "--job", _, "--log-failed"]) => self
                .failed_job_logs
                .borrow()
                .clone()
                .unwrap_or_else(|| {
                    Err(format!(
                        "unexpected fixture text command {program} {words:?}"
                    ))
                })
                .map_err(|message| RunError::WakeupDispatch { message }),
            _ => Err(RunError::WakeupDispatch {
                message: format!("unexpected fixture text command {program} {words:?}"),
            }),
        }
    }

    fn spawn_detached(&self, program: &str, args: &[String]) -> Result<(), RunError> {
        self.detached_calls
            .borrow_mut()
            .push((program.to_owned(), args.to_vec()));
        Ok(())
    }
}

fn populate_tickets(state: &mut MachineState) -> Result<(), Box<dyn Error>> {
    let mut fixture: Value = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/github_graphql_complete.json"
    ))?;
    let empty = json!({"nodes":[],"pageInfo":{"hasNextPage":false}});
    *fixture
        .pointer_mut("/data/r0/nameWithOwner")
        .ok_or("repo")? = json!(REPO);
    fixture
        .get_mut("data")
        .ok_or("data")?
        .as_object_mut()
        .ok_or("data")?
        .retain(|key, _| key == "r0" || key == "rateLimit");
    *fixture
        .pointer_mut("/data/r0/pullRequests")
        .ok_or("pull requests")? = empty.clone();
    *fixture.pointer_mut("/data/r0/issues").ok_or("issues")? = json!({"nodes":[{"id":"work-item","number":1,"title":"Implement result","state":"OPEN","body":"Neutral task body","createdAt":"2026-12-14T14:00:00Z","updatedAt":"2026-12-15T14:00:00Z","author":{"login":"work-bot"},"assignees":{"nodes":[{"login":"work-bot"}],"pageInfo":{"hasNextPage":false}},"labels":empty,"projectItems":empty,"issueFieldValues":empty,"blockedBy":empty,"closedByPullRequestsReferences":empty,"comments":empty}],"pageInfo":{"hasNextPage":false}});
    let adapter = parse_graphql_response(
        &[GithubRepo::parse(REPO)?],
        &RawGraphqlResponse {
            status_code: 200,
            body: fixture.to_string(),
        },
        now()?,
    )?;
    state.upsert_adapter(adapter);
    Ok(())
}

fn populate_ci(
    state: &mut MachineState,
    candidate: &mut Candidate,
    events: &mut Vec<agent_supervisor_domain::EventId>,
) -> Result<(), Box<dyn Error>> {
    let pr = serde_json::from_value::<agent_supervisor_domain::PullRequest>(
        json!({"forge":"github","repository":REPO,"number":7,"title":"Implement result","state":"open","is_draft":false,"head_sha":SHA,"author":"work-bot","updated_at":"2026-12-15T14:00:00Z","ci_runs":[{"id":"10","name":"test","attempt":1,"status":"completed","conclusion":"failure","updated_at":null}],"reviews":[],"comments":[],"threads":[],"tasks":[]}),
    )?;
    *events = vec![
        pr.ci_runs()
            .first()
            .ok_or("ci")?
            .event_id(&pr.key())
            .ok_or("event")?,
        pr.head_event_id(),
    ];
    let mut input: agent_supervisor_domain::AdapterResultInput = serde_json::from_value(
        serde_json::to_value(state.adapter(AdapterId::Github).ok_or("adapter")?)?,
    )?;
    input.pull_requests.push(pr);
    state.upsert_adapter(agent_supervisor_domain::AdapterResult::new(input)?);
    candidate.kind = CandidateKind::CiFix;
    candidate.issue = false;
    Ok(())
}

fn write_workflow(root: &std::path::Path) -> Result<(), Box<dyn Error>> {
    fs::write(
        root.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement", "tdd"]
[defaults]
workflows = ["ticket"]
[workflows.ticket.steps.start]
on = ["ticket_ready", "ci_failed", "resume"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement", "tdd"]
variables = ["repo", "ticket.id", "ticket.description", "pr.head"]
next = {{pr_opened = "wait"}}
[workflows.ticket.steps.wait]
on = ["ci_passed"]
priority = 0
action = "wait"
[contexts.work]
bots = ["work-bot"]
[contexts.work.repositories."{REPO}"]
forge = "github"
"#
        ),
    )?;
    fs::write(
        root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}. {{ticket.description}} {{pr.head}}",
    )?;
    Ok(())
}
