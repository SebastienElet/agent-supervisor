#[path = "../../../tests/support/planning.rs"]
#[expect(
    dead_code,
    reason = "this suite uses only the planned dispatcher fixture"
)]
mod scheduling;

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    num::NonZeroU32,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
};

use agent_supervisor_config::{SourceScope, WebhookDestinationConfig, WorkflowForge};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption,
    CiConclusion, CiRun, CiStatus, CommitSha, ConsumptionUnit, EventId, ExternalId, Forge, HerdrId,
    NonEmptyText, PullRequest, PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId,
    SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrError, HerdrSnapshot, HerdrSnapshotInput,
        SnapshotCounters, parse_snapshot_str,
    },
    route::{Agent, CodexbarRunner, GuardWindow, Provider, RouteDecision},
};
use agent_supervisor_runtime::{
    inspection::read_snapshot_at,
    observations::Observations,
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, BlockedScope, HerdrSource, RunError, RunPassOptions,
        RunReport, WakeupBatch, WakeupDispatcher, WakeupOutcome, execute_run_pass,
    },
    webhook::{
        DecisionRetryPolicy, RoutedWebhookDispatcher, WebhookRouteTarget, WebhookRoutingConfig,
    },
};
use agent_supervisor_store::{
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext,
        MachineState, PersistedWebhookRoute, RunLockAcquisition, RunMode, StateStore,
    },
};
use agent_supervisor_webhook::{
    WebhookConfig, WebhookError, WebhookHttpResponse, WebhookPayload, WebhookRequest,
    WebhookSecret, WebhookTransport, WebhookUrl, WebhookWakeupDispatcher,
};

type TestResult = Result<(), Box<dyn Error>>;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "runtime-context-isolation-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StaticHerdr(HerdrSnapshot);

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Ok(self.0.clone())
    }
}

struct StaticAdapter(AdapterResult);

impl AdapterSource for StaticAdapter {
    fn adapter_id(&self) -> AdapterId {
        self.0.adapter()
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        Ok(self.0.clone())
    }
}

struct OkCodexbar;

impl CodexbarRunner for OkCodexbar {
    fn run_usage(&self, provider: Provider) -> Result<CommandOutput, RunnerError> {
        let stdout = match provider {
            Provider::Codex => include_str!("../../../tests/fixtures/codexbar/codex_usage_ok.json"),
            Provider::Cursor => {
                include_str!("../../../tests/fixtures/codexbar/cursor_usage_ok.json")
            }
            Provider::Antigravity => return Err(RunnerError::SpawnFailed("unused".to_owned())),
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: include_str!("../../../tests/fixtures/codexbar/codex_guard_ok.json").to_owned(),
            stderr: String::new(),
        })
    }
}

#[derive(Debug, Clone)]
struct RecordedCall {
    url: String,
    payload: WebhookPayload,
}

struct RecordingTransport {
    status: Arc<AtomicU16>,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
}

impl WebhookTransport for RecordingTransport {
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        let payload: WebhookPayload =
            serde_json::from_slice(&request.body).map_err(|err| WebhookError::Serialization {
                message: err.to_string(),
            })?;
        if let Ok(mut guard) = self.calls.lock() {
            guard.push(RecordedCall {
                url: request.url.as_str().to_owned(),
                payload,
            });
        }
        Ok(WebhookHttpResponse {
            status_code: self.status.load(Ordering::SeqCst),
        })
    }
}

fn recording_dispatcher(
    url: &str,
    secret: &str,
    status: Arc<AtomicU16>,
    calls: &Arc<Mutex<Vec<RecordedCall>>>,
) -> Result<WebhookWakeupDispatcher<RecordingTransport>, Box<dyn Error>> {
    Ok(WebhookWakeupDispatcher::new(
        WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?),
        RecordingTransport {
            status,
            calls: Arc::clone(calls),
        },
    ))
}

fn ok_status() -> Arc<AtomicU16> {
    Arc::new(AtomicU16::new(200))
}

fn empty_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
    Ok(parse_snapshot_str(include_str!(
        "../../../tests/fixtures/herdr/snapshot_no_agents.json"
    ))?)
}

fn herdr_with_agents(agents: Vec<AgentSnapshot>) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let count = u64::try_from(agents.len())?;
    let blocked = u64::try_from(
        agents
            .iter()
            .filter(|agent| agent.status() == AgentStatus::Blocked)
            .count(),
    )?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: count,
            tabs: count,
            panes: count,
            agents: count,
            idle: 0,
            working: 0,
            blocked,
            done: 0,
            unknown: 0,
        },
        agents,
        active_issue_sessions: Vec::new(),
    })?)
}

fn blocked_agent(
    terminal_id: &str,
    workspace_id: &str,
    repo: Option<&str>,
    issue_key: Option<&str>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:tab"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:pane"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Blocked,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
        issue_key: issue_key.map(TicketKey::parse).transpose()?,
        repository: repo.map(RepositoryId::parse).transpose()?,
    }))
}

fn make_pr(
    repo: &str,
    number: u64,
    at: &Timestamp,
    conclusion: Option<CiConclusion>,
) -> Result<PullRequest, Box<dyn Error>> {
    let ci_runs = match conclusion {
        Some(conclusion) => vec![CiRun::new(
            ExternalId::parse(format!("check-{number}"))?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::Completed,
            Some(conclusion),
            Some(at.clone()),
        )?],
        None => Vec::new(),
    };
    Ok(PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: RepositoryId::parse(repo)?,
        number: PullRequestNumber::new(number)?,
        title: NonEmptyText::parse(format!("PR {number}"))?,
        author: ActorId::parse("octocat")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?,
        updated_at: at.clone(),
        ci_runs,
        reviews: Vec::new(),
        requested_reviewers: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?)
}

fn github_adapter(
    at: &Timestamp,
    prs: Vec<PullRequest>,
    tickets: Vec<Ticket>,
) -> Result<AdapterResult, Box<dyn Error>> {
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
        pull_requests: prs,
        tickets,
    })?)
}

fn linear_adapter(at: &Timestamp, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(999),
            Some(1000),
            None,
        )?,
        partial_errors: Vec::new(),
        pull_requests: Vec::new(),
        tickets,
    })?)
}

fn linear_ticket(
    id: &str,
    key: &str,
    at: &Timestamp,
    linked_prs: Vec<String>,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: SchedulingMetadata {
            linked_pull_requests: linked_prs,
            ..SchedulingMetadata::default()
        },
        tracker: Tracker::Linear,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(key)?,
        title: NonEmptyText::parse(format!("Ticket {key}"))?,
        state: TicketState::parse("todo")?,
        updated_at: at.clone(),
        coordinator: None,
        has_open_pull_request: false,
        comments: Vec::new(),
    })?)
}

fn env_dest(url_env: &str, secret_env: &str) -> WebhookDestinationConfig {
    WebhookDestinationConfig {
        url_env: Some(url_env.to_owned()),
        secret_env: Some(secret_env.to_owned()),
        ..WebhookDestinationConfig::default()
    }
}

fn github_scope(repo: &str) -> BTreeMap<WorkflowForge, SourceScope> {
    BTreeMap::from([(
        WorkflowForge::Github,
        SourceScope {
            repos: vec![repo.to_owned()],
            bots: Vec::new(),
            worktrees: Vec::new(),
        },
    )])
}

fn isolated_routing_with_default_for_personal() -> WebhookRoutingConfig {
    WebhookRoutingConfig {
        destinations: BTreeMap::from([("work_bot".to_owned(), env_dest("W_URL", "W_SECRET"))]),
        context_destinations: BTreeMap::from([("work".to_owned(), "work_bot".to_owned())]),
        contexts: BTreeMap::from([
            ("personal".to_owned(), github_scope("example/personal-app")),
            ("work".to_owned(), github_scope("example/work-api")),
        ]),
        active_context: None,
        ..WebhookRoutingConfig::default()
    }
}

fn two_named_contexts_routing() -> WebhookRoutingConfig {
    WebhookRoutingConfig {
        destinations: BTreeMap::from([
            ("personal_bot".to_owned(), env_dest("P_URL", "P_SECRET")),
            ("work_bot".to_owned(), env_dest("W_URL", "W_SECRET")),
        ]),
        context_destinations: BTreeMap::from([
            ("personal".to_owned(), "personal_bot".to_owned()),
            ("work".to_owned(), "work_bot".to_owned()),
        ]),
        contexts: BTreeMap::from([
            ("personal".to_owned(), github_scope("example/personal-app")),
            ("work".to_owned(), github_scope("example/work-api")),
        ]),
        active_context: None,
        ..WebhookRoutingConfig::default()
    }
}

fn two_repo_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    policy.caps.new_starts_per_pass = 4;
    for repo in ["example/personal-app", "example/work-api"] {
        policy.repositories.insert(
            RepositoryId::parse(repo)?,
            RepositoryRule {
                policy: RepositoryPolicy::Trusted,
                user: Some("octocat".to_owned()),
                active_cap: None,
            },
        );
    }
    Ok(policy)
}

fn save_state(store: &StateStore, state: &MachineState) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock acquisition".into());
    };
    lock.save_state(state)?;
    lock.release()?;
    Ok(())
}

const fn sample_route() -> RouteDecision {
    RouteDecision {
        agent: Agent::Codex,
        provider: None,
        command: None,
        evaluations: Vec::new(),
    }
}

fn run_pass_with_adapters(
    store: &StateStore,
    at: Timestamp,
    herdr: HerdrSnapshot,
    adapters: &[&dyn AdapterSource],
    policy: &PlanPolicy,
    blocked_scope: Option<&BlockedScope>,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let herdr_source = StaticHerdr(herdr);
    let wakeup = WakeupPolicy::default();
    execute_run_pass(
        store,
        at,
        &herdr_source,
        adapters,
        &OkCodexbar,
        dispatcher,
        RunPassOptions {
            planning: policy,
            cleanup: None,
            incidents: None,
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::from_secs(1)?,
            blocked_scope,
            budget_policy: None,
            session_events: agent_supervisor_store::session_events::SessionEventConfig::default(),
        },
    )
}

#[test]
fn repository_found_routes_to_bound_context_and_unbound_context_uses_default() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = empty_herdr()?;
    let routing = isolated_routing_with_default_for_personal();

    let work_decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-work-pr")?,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#4:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("CI failed on work repo")?,
        t0.clone(),
    )?;
    assert_eq!(
        routing.resolve_decision_target(&work_decision, &state, &herdr)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );

    let personal_decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-personal-pr")?,
        DecisionKind::parse("ci_intervention")?,
        vec![
            "github:example/personal-app#2:head=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .parse()?,
        ],
        NonEmptyText::parse("CI failed on personal repo")?,
        t0,
    )?;
    assert_eq!(
        routing.resolve_decision_target(&personal_decision, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );
    Ok(())
}

fn herdr_blocked_decision(
    id: &str,
    seq: u64,
    terminal: &str,
    at: &Timestamp,
) -> Result<DecisionRecord, Box<dyn Error>> {
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("declared_blocked")?,
        vec![format!("herdr:status=blocked:seq={seq}:terminal={terminal}").parse()?],
        NonEmptyText::parse("Blocked agent")?,
        at.clone(),
    )?)
}

fn assert_work_target(
    routing: &WebhookRoutingConfig,
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> TestResult {
    assert_eq!(
        routing.resolve_decision_target(decision, state, herdr)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn missing_herdr_agent_recovers_origin_from_persisted_context_and_execution() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let routing = isolated_routing_with_default_for_personal();
    let empty = empty_herdr()?;

    let mut persisted_decision =
        herdr_blocked_decision("dec-herdr-persisted", 1, "term_closed_1", &t0)?;
    persisted_decision.set_origin_context(NonEmptyText::parse("work")?)?;
    assert_work_target(
        &routing,
        &persisted_decision,
        &MachineState::empty(RunMode::Live, t0.clone()),
        &empty,
    )?;

    let mut state_with_exec = MachineState::empty(RunMode::Live, t0.clone());
    state_with_exec.planning_mut().executions.insert(
        "example/work-api#42".to_owned(),
        Execution {
            profile: None,
            decision_id: "dec-origin-exec".to_owned(),
            workflow: "ticket".to_owned(),
            step: "start".to_owned(),
            terminal_id: "term_closed_2".to_owned(),
            before_seq: 1,
            before_completion: None,
            submitted: true,
            verified: true,
            expects_pr: true,
            completion: None,
        },
    );
    let exec_decision = herdr_blocked_decision("dec-herdr-exec", 2, "term_closed_2", &t0)?;
    assert_work_target(&routing, &exec_decision, &state_with_exec, &empty)?;
    Ok(())
}

#[test]
fn missing_herdr_agent_recovers_origin_from_human_context_and_history() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let routing = isolated_routing_with_default_for_personal();
    let empty = empty_herdr()?;

    let mut state_with_human = MachineState::empty(RunMode::Live, t0.clone());
    let human_id = DecisionId::parse("dec-herdr-human")?;
    state_with_human.insert_pending_decision(herdr_blocked_decision(
        "dec-herdr-human",
        3,
        "term_closed_3",
        &t0,
    )?)?;
    state_with_human.set_decision_human_context(
        &human_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("example/work-api#77")?,
            question: None,
        },
    )?;
    let human_decision = state_with_human
        .active_decision(&human_id)
        .ok_or("human decision")?;
    assert_work_target(&routing, human_decision, &state_with_human, &empty)?;

    let mut state_with_history = MachineState::empty(RunMode::Live, t0.clone());
    let old_id = DecisionId::parse("dec-herdr-old")?;
    let mut old = herdr_blocked_decision("dec-herdr-old", 1, "term_closed_4", &t0)?;
    old.set_origin_context(NonEmptyText::parse("work")?)?;
    state_with_history.insert_pending_decision(old)?;
    state_with_history.mark_decision_obsolete(
        &old_id,
        t0.clone(),
        NonEmptyText::parse("Superseded")?,
    )?;
    let newer = herdr_blocked_decision("dec-herdr-new", 2, "term_closed_4", &t0)?;
    assert_work_target(&routing, &newer, &state_with_history, &empty)?;
    Ok(())
}

#[test]
fn baseline_pass_stamps_origin_context_so_closed_agent_retains_context() -> TestResult {
    let temp = TempRoot::new("baseline-stamp")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;
    let routing = isolated_routing_with_default_for_personal();
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        routing.clone(),
        Some(recording_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::from([(
            "work_bot".to_owned(),
            recording_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                ok_status(),
                &work_calls,
            )?,
        )]),
    );

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let adapter = StaticAdapter(github_adapter(&t0, Vec::new(), Vec::new())?);
    let herdr = herdr_with_agents(vec![blocked_agent(
        "term_work_live",
        "ws_work",
        Some("example/work-api"),
        None,
    )?])?;
    let scope = BlockedScope::from_repositories([RepositoryId::parse("example/work-api")?]);
    let _ = run_pass_with_adapters(
        &store,
        t0,
        herdr,
        &[&adapter],
        &policy,
        Some(&scope),
        &dispatcher,
    )?;

    let saved = store.load_state()?.ok_or("saved state")?;
    let decision = saved.decisions().first().ok_or("blocked decision")?;
    assert_eq!(
        decision.origin_context().map(NonEmptyText::as_str),
        Some("work")
    );
    assert_eq!(
        routing.resolve_decision_target(decision, &saved, &empty_herdr()?)?,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn unrecoverable_origin_blocks_delivery_preserves_decision_and_records_local_trace() -> TestResult {
    let temp = TempRoot::new("unrecoverable-origin")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;
    let routing = isolated_routing_with_default_for_personal();

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        routing,
        Some(recording_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::from([(
            "work_bot".to_owned(),
            recording_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                ok_status(),
                &work_calls,
            )?,
        )]),
    );

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let orphan_id = DecisionId::parse("dec-orphan-alert")?;
    let mut initial_state = MachineState::empty(RunMode::Live, t0.clone());
    initial_state.upsert_adapter(github_adapter(&t0, Vec::new(), Vec::new())?);
    initial_state.insert_pending_decision(DecisionRecord::new_pending(
        orphan_id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=1:terminal=term_unknown".parse()?],
        NonEmptyText::parse("Workflow requires human intervention")?,
        t0,
    )?)?;
    initial_state.set_decision_human_context(
        &orphan_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("session:term_unknown")?,
            question: Some(NonEmptyText::parse("Which option should I use?")?),
        },
    )?;
    save_state(&store, &initial_state)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let adapter = StaticAdapter(github_adapter(&t1, Vec::new(), Vec::new())?);
    let scope = BlockedScope::from_repositories([RepositoryId::parse("example/unmapped")?]);
    let report = run_pass_with_adapters(
        &store,
        t1.clone(),
        herdr_with_agents(vec![blocked_agent(
            "term_unknown",
            "ws_unknown",
            Some("example/unmapped"),
            None,
        )?])?,
        &[&adapter],
        &policy,
        Some(&scope),
        &dispatcher,
    )?;

    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(report.webhook_deliveries.is_empty());
    assert_eq!(report.counters.wakeups, 0);
    assert_eq!(report.blocked_webhooks.len(), 1);
    let blocked = report.blocked_webhooks.first().ok_or("blocked record")?;
    assert_eq!(blocked.decision_id, orphan_id);
    assert!(
        blocked.reason.contains("outside declared webhook contexts"),
        "{}",
        blocked.reason
    );

    let persisted = store.load_state()?.ok_or("persisted state")?;
    let decision = persisted
        .active_decision(&orphan_id)
        .ok_or("decision must not be lost")?;
    assert_eq!(decision.status(), DecisionStatus::AwaitingHuman);
    assert!(
        decision
            .transitions()
            .last()
            .and_then(|tr| tr.reason())
            .is_some_and(|reason| reason.as_str().contains("Webhook delivery blocked"))
    );

    let observations = Observations::load(store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.blocked_webhooks.len(), 1);

    let snapshot = read_snapshot_at(&store, Some(t1.as_str()))?;
    assert_eq!(snapshot.blocked_webhooks.len(), 1);
    assert_eq!(
        snapshot
            .status
            .get("blocked_webhooks")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

fn make_linear_decision(
    id: &str,
    ticket_id: &str,
    t0: &Timestamp,
) -> Result<DecisionRecord, Box<dyn Error>> {
    let event: EventId =
        format!("linear:{ticket_id}:state=todo:updated=2026-12-15T14:00:00Z").parse()?;
    Ok(DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ticket_update")?,
        vec![event],
        NonEmptyText::parse("Linear ticket updated")?,
        t0.clone(),
    )?)
}

fn linear_routing_fixture(
    t0: &Timestamp,
) -> Result<(WebhookRoutingConfig, MachineState), Box<dyn Error>> {
    let mut routing = isolated_routing_with_default_for_personal();
    routing.linear_targets.insert(
        "ENG-10".to_owned(),
        vec![RepositoryId::parse("example/work-api")?],
    );
    routing.linear_targets.insert(
        "ENG-AMBIG".to_owned(),
        vec![
            RepositoryId::parse("example/work-api")?,
            RepositoryId::parse("example/personal-app")?,
        ],
    );
    routing
        .linear_team_targets
        .insert("OPS".to_owned(), RepositoryId::parse("example/work-api")?);

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let tickets = vec![
        linear_ticket("lin-10", "ENG-10", t0, Vec::new())?,
        linear_ticket("lin-20", "OPS-20", t0, Vec::new())?,
        linear_ticket(
            "lin-30",
            "MISC-30",
            t0,
            vec!["github:example/work-api#99".to_owned()],
        )?,
        linear_ticket("lin-40", "UNMAPPED-40", t0, Vec::new())?,
        linear_ticket("lin-50", "ENG-AMBIG", t0, Vec::new())?,
    ];
    state.upsert_adapter(linear_adapter(t0, tickets)?);
    Ok((routing, state))
}

#[test]
fn external_linear_tickets_route_when_target_deduced_and_fail_closed_when_unmapped_or_ambiguous()
-> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let herdr = empty_herdr()?;
    let (routing, state) = linear_routing_fixture(&t0)?;

    for (id, ticket_id) in [("d-10", "lin-10"), ("d-20", "lin-20"), ("d-30", "lin-30")] {
        assert_work_target(
            &routing,
            &make_linear_decision(id, ticket_id, &t0)?,
            &state,
            &herdr,
        )?;
    }

    let unmapped_err = routing
        .resolve_decision_target(
            &make_linear_decision("d-40", "lin-40", &t0)?,
            &state,
            &herdr,
        )
        .err()
        .ok_or("expected fail-closed error for unmapped Linear ticket")?;
    assert!(matches!(
        unmapped_err,
        RunError::WebhookOriginUnresolved { .. }
    ));

    let ambig_err = routing
        .resolve_decision_target(
            &make_linear_decision("d-50", "lin-50", &t0)?,
            &state,
            &herdr,
        )
        .err()
        .ok_or("expected ambiguity error for multi-context Linear targets")?;
    assert!(ambig_err.to_string().contains("ambiguous"), "{ambig_err}");

    let mut reloaded_without_live_adapters =
        serde_json::from_str::<MachineState>(&serde_json::to_string(&state)?)?;
    assert!(reloaded_without_live_adapters.adapters().is_empty());
    assert_work_target(
        &routing,
        &make_linear_decision("d-10-mem", "lin-10", &t0)?,
        &reloaded_without_live_adapters,
        &herdr,
    )?;
    reloaded_without_live_adapters.set_updated_at(t0)?;
    Ok(())
}

fn build_work_and_legacy_dispatcher(
    routing: WebhookRoutingConfig,
    work_status: Arc<AtomicU16>,
    legacy_calls: &Arc<Mutex<Vec<RecordedCall>>>,
    work_calls: &Arc<Mutex<Vec<RecordedCall>>>,
) -> Result<RoutedWebhookDispatcher<RecordingTransport>, Box<dyn Error>> {
    Ok(RoutedWebhookDispatcher::new(
        routing,
        Some(recording_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            legacy_calls,
        )?),
        BTreeMap::from([(
            "work_bot".to_owned(),
            recording_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                work_status,
                work_calls,
            )?,
        )]),
    ))
}

#[test]
fn mixed_batch_splits_destinations_and_retires_absent_agent_notifications() -> TestResult {
    let temp = TempRoot::new("mixed-batch")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = build_work_and_legacy_dispatcher(
        isolated_routing_with_default_for_personal(),
        ok_status(),
        &legacy_calls,
        &work_calls,
    )?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let baseline_adapter = StaticAdapter(github_adapter(
        &t0,
        vec![
            make_pr("example/personal-app", 1, &t0, None)?,
            make_pr("example/work-api", 2, &t0, None)?,
        ],
        Vec::new(),
    )?);
    let _ = run_pass_with_adapters(
        &store,
        t0.clone(),
        empty_herdr()?,
        &[&baseline_adapter],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let orphan_id = DecisionId::parse("dec-mixed-orphan")?;
    let mut seeded = store.load_state()?.ok_or("state")?;
    seeded.insert_pending_decision(DecisionRecord::new_pending(
        orphan_id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=9:terminal=term_missing".parse()?],
        NonEmptyText::parse("Orphan alert")?,
        t0,
    )?)?;
    save_state(&store, &seeded)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let diff_adapter = StaticAdapter(github_adapter(
        &t1,
        vec![
            make_pr("example/personal-app", 1, &t1, Some(CiConclusion::Failure))?,
            make_pr("example/work-api", 2, &t1, Some(CiConclusion::Failure))?,
        ],
        Vec::new(),
    )?);
    let report = run_pass_with_adapters(
        &store,
        t1,
        empty_herdr()?,
        &[&diff_adapter],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    assert_eq!(report.webhook_deliveries.len(), 2);
    assert!(report.blocked_webhooks.is_empty());
    assert!(report.obsoleted_decisions.contains(&orphan_id));

    let l_calls = legacy_calls.lock().map_err(|_| "lock")?.clone();
    let w_calls = work_calls.lock().map_err(|_| "lock")?.clone();
    assert_eq!(l_calls.len(), 1);
    assert_eq!(w_calls.len(), 1);
    assert_eq!(
        l_calls
            .first()
            .map(|c| (c.url.as_str(), c.payload.decision_count)),
        Some(("https://legacy.example.invalid/hook", 1))
    );
    assert_eq!(
        w_calls
            .first()
            .map(|c| (c.url.as_str(), c.payload.decision_count)),
        Some(("https://work.example.invalid/hook", 1))
    );
    assert_ne!(
        l_calls
            .first()
            .and_then(|c| c.payload.decisions.first())
            .map(|d| &d.id),
        w_calls
            .first()
            .and_then(|c| c.payload.decisions.first())
            .map(|d| &d.id),
    );
    Ok(())
}

#[test]
fn dispatcher_rejects_direct_mixed_destination_batch_before_sending() -> TestResult {
    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = build_work_and_legacy_dispatcher(
        isolated_routing_with_default_for_personal(),
        ok_status(),
        &legacy_calls,
        &work_calls,
    )?;
    let direct_mixed_batch = WakeupBatch {
        evaluated_at: t1.clone(),
        route: sample_route(),
        decisions: vec![
            DecisionRecord::new_pending(
                DecisionId::parse("mix-p")?,
                DecisionKind::parse("ci_failure")?,
                vec![
                    "github:example/personal-app#1:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .parse()?,
                ],
                NonEmptyText::parse("Personal")?,
                t1.clone(),
            )?,
            DecisionRecord::new_pending(
                DecisionId::parse("mix-w")?,
                DecisionKind::parse("ci_failure")?,
                vec![
                    "github:example/work-api#2:head=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .parse()?,
                ],
                NonEmptyText::parse("Work")?,
                t1,
            )?,
        ],
    };
    assert!(
        dispatcher
            .dispatch_to_target(
                &WebhookRouteTarget::Named {
                    context: "work".to_owned(),
                    destination: "work_bot".to_owned(),
                },
                &direct_mixed_batch
            )
            .is_err()
    );
    assert!(
        dispatcher
            .dispatch_to_target(&WebhookRouteTarget::Legacy, &direct_mixed_batch)
            .is_err()
    );
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn retries_after_http_failure_and_unacknowledged_timeout_follow_initial_destination_even_after_restart()
-> TestResult {
    let temp = TempRoot::new("retry-isolation")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let mut policy = two_repo_policy()?;
    policy.webhook_retry = DecisionRetryPolicy {
        ack_timeout_secs: NonZeroU32::new(60).ok_or("timeout")?,
        max_attempts: NonZeroU32::new(3).ok_or("attempts")?,
    };

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let work_status = Arc::new(AtomicU16::new(500));
    let dispatcher = build_work_and_legacy_dispatcher(
        isolated_routing_with_default_for_personal(),
        Arc::clone(&work_status),
        &legacy_calls,
        &work_calls,
    )?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let baseline = StaticAdapter(github_adapter(
        &t0,
        vec![make_pr("example/work-api", 5, &t0, None)?],
        Vec::new(),
    )?);
    let _ = run_pass_with_adapters(
        &store,
        t0,
        empty_herdr()?,
        &[&baseline],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let failing_pr = StaticAdapter(github_adapter(
        &t1,
        vec![make_pr(
            "example/work-api",
            5,
            &t1,
            Some(CiConclusion::Failure),
        )?],
        Vec::new(),
    )?);
    let err = run_pass_with_adapters(
        &store,
        t1,
        empty_herdr()?,
        &[&failing_pr],
        &policy,
        None,
        &scheduling::PlannedDispatcher(&dispatcher),
    )
    .err()
    .ok_or("expected HTTP 500 rejection")?;
    assert!(matches!(
        err,
        RunError::WebhookRejected { status_code: 500 }
    ));

    let after_500 = store.load_state()?.ok_or("state after 500")?;
    let decision = after_500.decisions().first().ok_or("pending decision")?;
    assert_eq!(decision.status(), DecisionStatus::Pending);
    assert_eq!(
        decision.webhook_route(),
        Some(&PersistedWebhookRoute::Named {
            context: NonEmptyText::parse("work")?,
            destination: NonEmptyText::parse("work_bot")?,
        })
    );

    work_status.store(200, Ordering::SeqCst);
    for ts in ["2026-12-15T14:10:00Z", "2026-12-15T14:20:00Z"] {
        let report = run_pass_with_adapters(
            &store,
            Timestamp::parse(ts)?,
            empty_herdr()?,
            &[&failing_pr],
            &policy,
            None,
            &scheduling::PlannedDispatcher(&dispatcher),
        )?;
        assert_eq!(report.sent_decisions.len(), 1);
    }
    assert_eq!(work_calls.lock().map_err(|_| "lock")?.len(), 3);
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());

    let stripped_routing = WebhookRoutingConfig::default();
    let reloaded = store.load_state()?.ok_or("reloaded state")?;
    let sent_decision = reloaded.decisions().first().ok_or("sent decision")?;
    assert_work_target(&stripped_routing, sent_decision, &reloaded, &empty_herdr()?)?;
    Ok(())
}

#[test]
fn unavailable_named_destination_fails_closed_without_legacy_fallback() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        two_named_contexts_routing(),
        Some(recording_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::new(),
    );
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-unavail")?,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#8:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("CI failed")?,
        t0.clone(),
    )?;
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: sample_route(),
        decisions: vec![decision],
    };

    let err = dispatcher
        .dispatch_to_target(
            &WebhookRouteTarget::Named {
                context: "work".to_owned(),
                destination: "work_bot".to_owned(),
            },
            &batch,
        )
        .err()
        .ok_or("expected unavailable destination error")?;
    assert!(err.to_string().contains("work_bot"), "{err}");
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn unrouted_dispatch_call_fails_closed_when_context_destinations_are_configured() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let decision = DecisionRecord::new_pending(
        DecisionId::parse("dec-direct-dispatch-bypass")?,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#9:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?],
        NonEmptyText::parse("CI failed")?,
        t0.clone(),
    )?;
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: sample_route(),
        decisions: vec![decision],
    };

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        isolated_routing_with_default_for_personal(),
        Some(recording_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::from([(
            "work_bot".to_owned(),
            recording_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                ok_status(),
                &work_calls,
            )?,
        )]),
    );

    assert!(dispatcher.dispatch(&batch).is_err());
    assert!(dispatcher.dispatch_with_receipt(&batch).is_err());
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn config_without_per_context_destinations_preserves_legacy_behavior() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = empty_herdr()?;
    let routing = WebhookRoutingConfig {
        contexts: BTreeMap::from([("personal".to_owned(), github_scope("example/personal-app"))]),
        ..WebhookRoutingConfig::default()
    };

    let orphan = DecisionRecord::new_pending(
        DecisionId::parse("dec-legacy-orphan")?,
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=1:terminal=term_any".parse()?],
        NonEmptyText::parse("Blocked")?,
        t0.clone(),
    )?;
    assert_eq!(
        routing.resolve_decision_target(&orphan, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );

    let linear = DecisionRecord::new_pending(
        DecisionId::parse("dec-legacy-linear")?,
        DecisionKind::parse("ticket_update")?,
        vec!["linear:lin-99:state=todo:updated=2026-12-15T14:00:00Z".parse()?],
        NonEmptyText::parse("Ticket")?,
        t0.clone(),
    )?;
    assert_eq!(
        routing.resolve_decision_target(&linear, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = RoutedWebhookDispatcher::new(
        routing,
        Some(recording_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            &legacy_calls,
        )?),
        BTreeMap::new(),
    );
    let batch = WakeupBatch {
        evaluated_at: t0,
        route: sample_route(),
        decisions: vec![orphan],
    };
    assert_eq!(dispatcher.dispatch(&batch)?, WakeupOutcome::Sent);
    assert_eq!(legacy_calls.lock().map_err(|_| "lock")?.len(), 1);
    Ok(())
}

#[test]
fn rejected_notification_stays_in_its_context_and_is_not_replayed_after_agent_closes() -> TestResult
{
    let temp = TempRoot::new("notif-retry")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;
    let routing = isolated_routing_with_default_for_personal();

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let work_status = Arc::new(AtomicU16::new(500));
    let dispatcher = build_work_and_legacy_dispatcher(
        routing,
        Arc::clone(&work_status),
        &legacy_calls,
        &work_calls,
    )?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let alert_id = DecisionId::parse("dec-notif-retry")?;
    let mut initial = MachineState::empty(RunMode::Live, t0.clone());
    initial.upsert_adapter(github_adapter(&t0, Vec::new(), Vec::new())?);
    initial.insert_pending_decision(DecisionRecord::new_pending(
        alert_id.clone(),
        DecisionKind::parse("declared_blocked")?,
        vec!["herdr:status=blocked:seq=1:terminal=term_work_ephemeral".parse()?],
        NonEmptyText::parse("Workflow requires human intervention")?,
        t0,
    )?)?;
    initial.set_decision_human_context(
        &alert_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("session:term_work_ephemeral")?,
            question: Some(NonEmptyText::parse("Which configuration should I use?")?),
        },
    )?;
    save_state(&store, &initial)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let adapter = StaticAdapter(github_adapter(&t1, Vec::new(), Vec::new())?);
    let live_herdr = herdr_with_agents(vec![blocked_agent(
        "term_work_ephemeral",
        "ws_work",
        Some("example/work-api"),
        None,
    )?])?;
    let err = run_pass_with_adapters(
        &store,
        t1,
        live_herdr,
        &[&adapter],
        &policy,
        None,
        &dispatcher,
    )
    .err()
    .ok_or("expected HTTP 500 rejection on initial notification")?;
    assert!(matches!(
        err,
        RunError::WebhookRejected { status_code: 500 }
    ));
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());

    work_status.store(200, Ordering::SeqCst);
    let t2 = Timestamp::parse("2026-12-15T14:10:00Z")?;
    let adapter2 = StaticAdapter(github_adapter(&t2, Vec::new(), Vec::new())?);
    let retry_report = run_pass_with_adapters(
        &store,
        t2,
        empty_herdr()?,
        &[&adapter2],
        &policy,
        None,
        &dispatcher,
    )?;
    assert!(retry_report.sent_decisions.is_empty());
    assert!(retry_report.obsoleted_decisions.contains(&alert_id));
    assert_eq!(work_calls.lock().map_err(|_| "lock")?.len(), 1);
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());

    Ok(())
}

fn make_bitbucket_adapter(at: &Timestamp) -> Result<AdapterResult, Box<dyn Error>> {
    let bb_pr = PullRequest::new(PullRequestInput {
        forge: Forge::Bitbucket,
        repository: RepositoryId::parse("example/work-bb")?,
        number: PullRequestNumber::new(34)?,
        title: NonEmptyText::parse("Bitbucket PR")?,
        author: ActorId::parse("octocat")?,
        source_branch: None,
        destination_branch: None,
        state: PullRequestState::Open,
        is_draft: false,
        head_sha: CommitSha::parse("cccccccccccccccccccccccccccccccccccccccc")?,
        updated_at: at.clone(),
        ci_runs: vec![CiRun::new(
            ExternalId::parse("bb-check-34")?,
            NonEmptyText::parse("ci")?,
            1,
            CiStatus::Completed,
            Some(CiConclusion::Failure),
            Some(at.clone()),
        )?],
        reviews: Vec::new(),
        requested_reviewers: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })?;
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Bitbucket,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(999),
            Some(1000),
            None,
        )?,
        partial_errors: Vec::new(),
        pull_requests: vec![bb_pr],
        tickets: Vec::new(),
    })?)
}

#[test]
fn pr_operator_notifications_without_an_agent_question_stay_local() -> TestResult {
    let temp = TempRoot::new("pr-notif-human-ctx")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;

    let mut routing = isolated_routing_with_default_for_personal();
    routing
        .contexts
        .get_mut("work")
        .ok_or("work context")?
        .insert(
            WorkflowForge::Bitbucket,
            SourceScope {
                repos: vec!["example/work-bb".to_owned()],
                bots: Vec::new(),
                worktrees: Vec::new(),
            },
        );

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher =
        build_work_and_legacy_dispatcher(routing.clone(), ok_status(), &legacy_calls, &work_calls)?;

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let gh_pr = make_pr("example/work-api", 12, &t0, Some(CiConclusion::Failure))?;
    let gh_adapter = github_adapter(&t0, vec![gh_pr], Vec::new())?;
    let bb_adapter = make_bitbucket_adapter(&t0)?;

    let gh_id = DecisionId::parse("dec-gh-ci-notif")?;
    let bb_id = DecisionId::parse("dec-bb-ci-notif")?;
    let mut initial = MachineState::empty(RunMode::Live, t0.clone());
    initial.upsert_adapter(gh_adapter.clone());
    initial.upsert_adapter(bb_adapter.clone());
    initial.insert_pending_decision(DecisionRecord::new_pending(
        gh_id,
        DecisionKind::parse("ci_intervention")?,
        vec!["github:example/work-api#12:ci=check-12:attempt=1:failure".parse()?],
        NonEmptyText::parse("CI intervention on GitHub PR")?,
        t0.clone(),
    )?)?;
    initial.insert_pending_decision(DecisionRecord::new_pending(
        bb_id.clone(),
        DecisionKind::parse("ci_intervention")?,
        vec!["bitbucket:example/work-bb#34:ci=bb-check-34:attempt=1:failure".parse()?],
        NonEmptyText::parse("CI intervention on Bitbucket PR")?,
        t0,
    )?)?;
    initial.set_decision_human_context(
        &bb_id,
        HumanDecisionContext {
            work_id: NonEmptyText::parse("bitbucket:example/work-bb#34")?,
            question: None,
        },
    )?;
    let bb_decision = initial.active_decision(&bb_id).ok_or("bb decision")?;
    assert_work_target(&routing, bb_decision, &initial, &empty_herdr()?)?;
    save_state(&store, &initial)?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let gh_src = StaticAdapter(gh_adapter);
    let bb_src = StaticAdapter(bb_adapter);
    let report = run_pass_with_adapters(
        &store,
        t1,
        empty_herdr()?,
        &[&gh_src, &bb_src],
        &policy,
        None,
        &dispatcher,
    )?;

    assert!(
        report.blocked_webhooks.is_empty(),
        "{:?}",
        report.blocked_webhooks
    );
    assert!(report.sent_decisions.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn dispatch_to_target_rejects_unstamped_herdr_or_linear_decisions_when_isolated() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = build_work_and_legacy_dispatcher(
        isolated_routing_with_default_for_personal(),
        ok_status(),
        &legacy_calls,
        &work_calls,
    )?;

    for decision in [
        herdr_blocked_decision("dec-unstamped-herdr", 1, "term_any", &t0)?,
        make_linear_decision("dec-unstamped-linear", "lin-999", &t0)?,
    ] {
        let batch = WakeupBatch {
            evaluated_at: t0.clone(),
            route: sample_route(),
            decisions: vec![decision],
        };
        assert!(
            dispatcher
                .dispatch_to_target(&WebhookRouteTarget::Legacy, &batch)
                .is_err()
        );
        assert!(
            dispatcher
                .dispatch_to_target(
                    &WebhookRouteTarget::Named {
                        context: "work".to_owned(),
                        destination: "work_bot".to_owned(),
                    },
                    &batch
                )
                .is_err()
        );
    }
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    assert!(work_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn closed_herdr_workspace_cleanup_preserves_context_and_fails_closed_when_unmapped() -> TestResult {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let routing = isolated_routing_with_default_for_personal();
    let empty = empty_herdr()?;

    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let mut work_cleanup = agent_supervisor_store::cleanup::SessionCleanup::new(
        "example/work-api#55".to_owned(),
        Some(agent_supervisor_store::cleanup::WorkspaceLaunch {
            workspace: HerdrId::parse("ws_work_closed")?,
            root_pane: HerdrId::parse("pane_work_closed")?,
            checkout: std::path::PathBuf::from("/tmp/worktrees/work-closed"),
            legacy_agent_name: None,
            repository: RepositoryId::parse("example/work-api")?,
            forge: Forge::Github,
            branch: "issue-55-work".to_owned(),
        }),
    );
    work_cleanup.closed = true;
    state
        .planning_mut()
        .session_cleanups
        .insert("term_work_closed".to_owned(), work_cleanup);

    let mut unmapped_cleanup = agent_supervisor_store::cleanup::SessionCleanup::new(
        "example/other-repo#99".to_owned(),
        Some(agent_supervisor_store::cleanup::WorkspaceLaunch {
            workspace: HerdrId::parse("ws_other_closed")?,
            root_pane: HerdrId::parse("pane_other_closed")?,
            checkout: std::path::PathBuf::from("/tmp/worktrees/other-closed"),
            legacy_agent_name: None,
            repository: RepositoryId::parse("example/other-repo")?,
            forge: Forge::Github,
            branch: "issue-99-other".to_owned(),
        }),
    );
    unmapped_cleanup.closed = true;
    state
        .planning_mut()
        .session_cleanups
        .insert("term_other_closed".to_owned(), unmapped_cleanup);

    let work_decision =
        herdr_blocked_decision("dec-closed-work-workspace", 1, "term_work_closed", &t0)?;
    assert_work_target(&routing, &work_decision, &state, &empty)?;

    let unmapped_decision =
        herdr_blocked_decision("dec-closed-unmapped-workspace", 1, "term_other_closed", &t0)?;
    let err = routing
        .resolve_decision_target(&unmapped_decision, &state, &empty)
        .err()
        .ok_or("expected unmapped closed workspace to fail closed")?;
    assert!(
        matches!(err, RunError::WebhookOriginUnresolved { .. }),
        "{err}"
    );
    Ok(())
}
