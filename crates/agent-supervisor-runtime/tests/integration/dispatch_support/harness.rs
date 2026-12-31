use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use agent_supervisor_collect::github::{GithubRepo, RawGraphqlResponse, parse_graphql_response};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, NonEmptyText, PullRequest,
    RepositoryId, Timestamp,
};
use agent_supervisor_planning::{Candidate, CandidateKind, RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::{
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RouteDecision, RunnerError},
};
use agent_supervisor_runtime::{
    plan::PlanPolicy,
    run::{
        AdapterSource, DisabledWakeupDispatcher, HerdrSource, RunError, RunPolicies, RunReport,
        WakeupBatch, WakeupDispatcher, WakeupOutcome,
        dispatch::{DispatchCommand, DispatchConfig, DispatchRepository, WorkflowDispatcher},
        run_pass_with_planning,
    },
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunLock, RunLockAcquisition, RunMode,
    StateStore,
};
use serde_json::{Value, json};

use super::{Commands, REPO, SHA, TestResult, WORK, now};

pub(crate) fn create_temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn Error>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(dir.join("prompts"))?;
    Ok(dir)
}

pub(crate) struct TempRoot(pub PathBuf);

impl TempRoot {
    pub(crate) fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        Ok(Self(create_temp_dir(prefix)?))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Quota;

impl CodexbarRunner for Quota {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        if provider != Provider::Codex {
            return Err(RunnerError::SpawnFailed("fixture unavailable".to_owned()));
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../../../tests/fixtures/codexbar/codex_usage_ok.json")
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
            stdout: include_str!("../../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}

pub(crate) fn quota_route() -> RouteDecision {
    agent_supervisor_process::route::route_with_runner(&Quota)
}

pub(crate) struct EmptyHerdr;

impl HerdrSource for EmptyHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        parse_snapshot_str(include_str!(
            "../../../../../tests/fixtures/herdr/snapshot_no_agents.json"
        ))
    }
}

pub(crate) struct StaticAdapter(pub AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

pub(crate) struct MutableAdapter(pub RefCell<AdapterResult>);

impl MutableAdapter {
    pub(crate) const fn new(result: AdapterResult) -> Self {
        Self(RefCell::new(result))
    }

    pub(crate) fn set(&self, result: AdapterResult) {
        *self.0.borrow_mut() = result;
    }
}

impl AdapterSource for MutableAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.borrow().adapter()
    }

    fn collect(
        &self,
        _previous: Option<&ApiConsumption>,
        _now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.borrow().clone())
    }
}

pub(crate) struct SpyNotifications(pub Rc<RefCell<Vec<String>>>);

impl WakeupDispatcher for SpyNotifications {
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        for decision in &batch.decisions {
            self.0
                .borrow_mut()
                .push(decision.kind().as_str().to_owned());
        }
        Ok(WakeupOutcome::Sent)
    }
}

pub(crate) struct Harness {
    pub root: PathBuf,
    pub store: StateStore,
    pub state: MachineState,
    pub batch: WakeupBatch,
    pub candidate: Candidate,
    pub policy: PlanPolicy,
}

impl Harness {
    pub(crate) fn new(ci: bool) -> Result<Self, Box<dyn Error>> {
        let root = create_temp_dir("workflow-dispatch")?;
        write_workflow(&root)?;
        let store = StateStore::new(root.join("state"), RunMode::Live);
        let mut state = MachineState::empty(RunMode::Live, now()?);
        populate_tickets(&mut state)?;
        let ticket = state
            .adapter(AdapterId::Github)
            .and_then(|adapter| adapter.tickets().first())
            .ok_or("ticket")?;
        let mut candidate = Candidate {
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
        let mut events = vec![ticket.event_id()];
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
        let batch = WakeupBatch {
            evaluated_at: now()?,
            route: super::super::quota_route(),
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

    pub(crate) fn config(&self) -> Result<DispatchConfig, Box<dyn Error>> {
        Ok(DispatchConfig {
            config_dir: self.root.clone(),
            config_path: None,
            repositories: BTreeMap::from([(
                RepositoryId::parse(REPO)?,
                DispatchRepository {
                    context: "work".to_owned(),
                    forge: agent_supervisor_config::WorkflowForge::Github,
                    bot: Some("work-bot".to_owned()),
                    user: Some("work-bot".to_owned()),
                    checkout: PathBuf::from("/tmp/acme-corp/service"),
                    herdr_runtime: agent_supervisor_config::HerdrRuntime::Tui,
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

    pub(crate) fn lock(&self) -> Result<RunLock, Box<dyn Error>> {
        match self.store.try_acquire_run_lock()? {
            RunLockAcquisition::Acquired(lock) => Ok(lock),
            RunLockAcquisition::Busy => Err("busy lock".into()),
        }
    }

    pub(crate) fn save_state(&self) -> TestResult {
        let lock = self.lock()?;
        lock.save_state(&self.state)?;
        lock.release()?;
        Ok(())
    }

    pub(crate) fn dispatcher(&self) -> Result<WorkflowDispatcher<Commands>, Box<dyn Error>> {
        Ok(dispatcher_with(self.config()?, Commands::default()))
    }

    pub(crate) fn dispatch_once(
        &mut self,
        lock: &RunLock,
        dispatcher: &WorkflowDispatcher<Commands>,
    ) -> Result<WakeupOutcome, RunError> {
        Ok(dispatcher
            .dispatch_planned(
                lock,
                &mut self.state,
                &self.batch,
                std::slice::from_ref(&self.candidate),
                &self.policy,
            )?
            .0)
    }

    pub(crate) fn github_source(&self) -> Result<StaticAdapter, Box<dyn Error>> {
        Ok(StaticAdapter(
            self.state
                .adapter(AdapterId::Github)
                .ok_or("adapter")?
                .clone(),
        ))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn dispatcher_with<C: DispatchCommand>(
    config: DispatchConfig,
    commands: C,
) -> WorkflowDispatcher<C> {
    WorkflowDispatcher {
        config,
        commands,
        notifications: Box::new(DisabledWakeupDispatcher),
    }
}

pub(crate) fn run_pass_at<H: HerdrSource>(
    h: &Harness,
    at: Timestamp,
    herdr: &H,
    sources: &[&dyn AdapterSource],
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let policies = RunPolicies {
        planning: h.policy.clone(),
        ..RunPolicies::default()
    };
    run_pass_with_planning(&h.store, at, herdr, sources, &Quota, dispatcher, &policies)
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
    let pr = serde_json::from_value::<PullRequest>(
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
    let mut input: AdapterResultInput = serde_json::from_value(serde_json::to_value(
        state.adapter(AdapterId::Github).ok_or("adapter")?,
    )?)?;
    input.pull_requests.push(pr);
    state.upsert_adapter(AdapterResult::new(input)?);
    candidate.kind = CandidateKind::CiFix;
    candidate.issue = false;
    Ok(())
}

fn write_workflow(root: &Path) -> Result<(), Box<dyn Error>> {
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
