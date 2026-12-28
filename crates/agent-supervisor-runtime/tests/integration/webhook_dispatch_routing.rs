use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use agent_supervisor_config::{SourceScope, WebhookDestinationConfig, WorkflowForge};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, AgentStatus, ApiConsumption, ConsumptionUnit,
    EventId, HerdrId, NonEmptyText, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::{budget::BudgetPolicy, wakeup::WakeupPolicy};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{
        AgentSnapshot, AgentSnapshotInput, HerdrError, HerdrSnapshot, HerdrSnapshotInput,
        SnapshotCounters, parse_snapshot_str,
    },
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    run::{
        AdapterSource, BlockedConfig, HerdrSource, RunError, RunPassOptions, RunReport,
        WakeupDispatcher,
        dispatch::{DispatchCommand, WorkflowDispatcher},
        execute_run_pass,
        sources::{RunSources, SourceOverrides},
    },
    webhook::{RoutedWebhookDispatcher, WebhookRouteTarget, WebhookRoutingConfig},
};
use agent_supervisor_store::store::{
    DecisionId, DecisionKind, DecisionRecord, MachineState, RunMode, StateStore,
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
            "runtime-dispatch-routing-{label}-{}-{}",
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

    fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        let question = match agent.terminal_id().as_str() {
            "term_personal" => "Which option should I use?",
            "term_work" => "Which validation should I run?",
            _ => return None,
        };
        Some(format!("• {question}"))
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
            Provider::Codex => {
                include_str!("../../../../tests/fixtures/codexbar/codex_usage_ok.json")
            }
            Provider::Cursor => {
                include_str!("../../../../tests/fixtures/codexbar/cursor_usage_ok.json")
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
            stdout: include_str!("../../../../tests/fixtures/codexbar/codex_guard_ok.json")
                .to_owned(),
            stderr: String::new(),
        })
    }
}

struct UnusedDispatchCommands;

impl DispatchCommand for UnusedDispatchCommands {
    fn run(&self, program: &str, args: &[String]) -> Result<serde_json::Value, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected dispatch command {program} {args:?}"),
        })
    }

    fn run_text(&self, program: &str, args: &[String]) -> Result<String, RunError> {
        Err(RunError::WakeupDispatch {
            message: format!("unexpected dispatch text command {program} {args:?}"),
        })
    }
}

#[derive(Debug, Clone)]
struct RecordedCall {
    url: String,
    secret: String,
    payload: WebhookPayload,
}

struct RecordingTransport {
    status_code: u16,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
}

impl WebhookTransport for RecordingTransport {
    fn send(&self, request: &WebhookRequest) -> Result<WebhookHttpResponse, WebhookError> {
        let payload: WebhookPayload =
            serde_json::from_slice(&request.body).map_err(|err| WebhookError::Serialization {
                message: err.to_string(),
            })?;
        let secret = String::from_utf8_lossy(request.secret.as_bytes()).into_owned();
        if let Ok(mut guard) = self.calls.lock() {
            guard.push(RecordedCall {
                url: request.url.as_str().to_owned(),
                secret,
                payload,
            });
        }
        Ok(WebhookHttpResponse {
            status_code: self.status_code,
        })
    }
}

fn recording_dispatcher(
    url: &str,
    secret: &str,
    status_code: u16,
    calls: &Arc<Mutex<Vec<RecordedCall>>>,
) -> Result<WebhookWakeupDispatcher<RecordingTransport>, Box<dyn Error>> {
    Ok(WebhookWakeupDispatcher::new(
        WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?),
        RecordingTransport {
            status_code,
            calls: Arc::clone(calls),
        },
    ))
}

fn empty_adapter(at: &Timestamp) -> Result<AdapterResult, Box<dyn Error>> {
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
        tickets: Vec::new(),
    })?)
}

fn blocked_agent(
    terminal_id: &str,
    workspace_id: &str,
    repo: &str,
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
        issue_key: None,
        repository: Some(RepositoryId::parse(repo)?),
    }))
}

fn load_config(dir: &Path, body: &str) -> Result<RunSources, Box<dyn Error>> {
    fs::create_dir_all(dir.join("prompts"))?;
    fs::write(dir.join("prompts/start.md"), "Work on {{repo}}.\n")?;
    let path = dir.join("config.toml");
    fs::write(&path, body)?;
    let mut sources = RunSources::load(&SourceOverrides {
        config: Some(path),
        ..SourceOverrides::default()
    })?;
    let mut budget = BudgetPolicy::default();
    sources.configure_workflow_policies(&mut budget)?;
    Ok(sources)
}

fn run_blocked_pass(
    store: &StateStore,
    at: &str,
    herdr: &StaticHerdr,
    sources: &RunSources,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, Box<dyn Error>> {
    let ts = Timestamp::parse(at)?;
    let adapter = StaticAdapter(empty_adapter(&ts)?);
    let blocked_scope = sources.blocked_scope();
    let wakeup = WakeupPolicy::default();
    Ok(execute_run_pass(
        store,
        ts,
        herdr,
        &[&adapter],
        &OkCodexbar,
        dispatcher,
        RunPassOptions {
            planning: &sources.planning,
            cleanup: None,
            incidents: None,
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::from_secs(1)?,
            blocked_scope: Some(&blocked_scope),
            budget_policy: None,
            session_events: agent_supervisor_store::session_events::SessionEventConfig::default(),
        },
    )?)
}

fn two_blocked_herdr() -> Result<StaticHerdr, Box<dyn Error>> {
    Ok(StaticHerdr(HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters: SnapshotCounters {
            workspaces: 2,
            tabs: 2,
            panes: 2,
            agents: 2,
            idle: 0,
            working: 0,
            blocked: 2,
            done: 0,
            unknown: 0,
        },
        agents: vec![
            blocked_agent("term_personal", "ws_p", "me/personal-app")?,
            blocked_agent("term_work", "ws_w", "acme/work-api")?,
        ],
        active_issue_sessions: Vec::new(),
    })?))
}

#[test]
fn dispatch_enabled_routes_mixed_dispatched_and_non_dispatched_contexts_to_their_webhooks()
-> TestResult {
    let temp = TempRoot::new("dispatch-mixed-contexts")?;
    let checkout_personal = temp.0.join("checkouts/personal-app");
    fs::create_dir_all(&checkout_personal)?;
    let sources = load_config(
        &temp.0.join("config"),
        &format!(
            "version = 1\n[dispatch]\ncompletion_confirm_secs = 60\n[defaults]\nworkflows = [\"ticket\"]\n\
             [workflows.ticket.steps.start]\non = [\"ticket_ready\"]\npriority = 60\naction = \"agent\"\n\
             prompt = \"prompts/start.md\"\nvariables = [\"repo\"]\n\
             [webhooks.personal_bot]\nurl_env = \"PERSONAL_WEBHOOK_URL\"\nsecret_env = \"PERSONAL_WEBHOOK_SECRET\"\n\
             [webhooks.work_bot]\nurl_env = \"WORK_WEBHOOK_URL\"\nsecret_env = \"WORK_WEBHOOK_SECRET\"\n\
             [contexts.personal]\nwebhook = \"personal_bot\"\n\
             [contexts.personal.repositories.\"me/personal-app\"]\nforge = \"github\"\ncheckout = \"{}\"\npolicy = \"trusted\"\nuser = \"octocat\"\n\
             [contexts.work]\nwebhook = \"work_bot\"\n\
             [contexts.work.repositories.\"acme/work-api\"]\nforge = \"github\"\npolicy = \"observe\"\n",
            checkout_personal.display()
        ),
    )?;
    let dispatch_config = sources.dispatch.clone().ok_or("expected dispatch config")?;
    assert_eq!(sources.webhook_routing.active_context, None);

    let personal_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let destinations = BTreeMap::from([
        (
            "personal_bot".to_owned(),
            recording_dispatcher(
                "https://personal.example.invalid/hook",
                "secret-personal",
                200,
                &personal_calls,
            )?,
        ),
        (
            "work_bot".to_owned(),
            recording_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                202,
                &work_calls,
            )?,
        ),
    ]);
    let dispatcher = WorkflowDispatcher {
        config: dispatch_config,
        commands: UnusedDispatchCommands,
        notifications: Box::new(RoutedWebhookDispatcher::new(
            sources.webhook_routing.clone(),
            None,
            destinations,
        )),
    };
    let herdr = two_blocked_herdr()?;
    let store = StateStore::new(temp.0.join("state"), RunMode::Live);
    let _ = run_blocked_pass(
        &store,
        "2026-12-15T14:00:00Z",
        &herdr,
        &sources,
        &dispatcher,
    )?;
    let report = run_blocked_pass(
        &store,
        "2026-12-15T14:05:00Z",
        &herdr,
        &sources,
        &dispatcher,
    )?;

    assert_eq!(report.webhook_deliveries.len(), 2);
    let p_calls = personal_calls.lock().map_err(|_| "lock")?.clone();
    let w_calls = work_calls.lock().map_err(|_| "lock")?.clone();
    assert_eq!(p_calls.len(), 1);
    assert_eq!(w_calls.len(), 1);
    assert_eq!(
        p_calls.first().map(|c| (c.url.as_str(), c.secret.as_str())),
        Some(("https://personal.example.invalid/hook", "secret-personal"))
    );
    assert_eq!(
        w_calls.first().map(|c| (c.url.as_str(), c.secret.as_str())),
        Some(("https://work.example.invalid/hook", "secret-work"))
    );
    assert_ne!(
        p_calls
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

fn work_pr_decision(
    id: &str,
) -> Result<(MachineState, HerdrSnapshot, DecisionRecord), Box<dyn Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let state = MachineState::empty(RunMode::Live, t0.clone());
    let herdr = parse_snapshot_str(include_str!(
        "../../../../tests/fixtures/herdr/snapshot_no_agents.json"
    ))?;
    let event: EventId =
        "github:acme/work-api#9:head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?;
    let decision = DecisionRecord::new_pending(
        DecisionId::parse(id)?,
        DecisionKind::parse("ci_intervention")?,
        vec![event],
        NonEmptyText::parse("CI failed on acme/work-api")?,
        t0,
    )?;
    Ok((state, herdr, decision))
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

#[test]
fn active_context_does_not_override_repository_context_or_mask_conflicts() -> TestResult {
    let (state, herdr, decision) = work_pr_decision("work-pr-ci")?;
    let mut routing = WebhookRoutingConfig {
        destinations: BTreeMap::from([
            ("personal_bot".to_owned(), env_dest("P_URL", "P_SECRET")),
            ("work_bot".to_owned(), env_dest("W_URL", "W_SECRET")),
        ]),
        context_destinations: BTreeMap::from([
            ("personal".to_owned(), "personal_bot".to_owned()),
            ("work".to_owned(), "work_bot".to_owned()),
        ]),
        contexts: BTreeMap::from([
            ("personal".to_owned(), github_scope("me/personal-app")),
            ("work".to_owned(), github_scope("acme/work-api")),
        ]),
        active_context: Some("personal".to_owned()),
        ..WebhookRoutingConfig::default()
    };

    let target = routing.resolve_decision_target(&decision, &state, &herdr)?;
    assert_eq!(
        target,
        WebhookRouteTarget::Named {
            context: "work".to_owned(),
            destination: "work_bot".to_owned(),
        }
    );

    routing
        .contexts
        .get_mut("personal")
        .and_then(|forges| forges.get_mut(&WorkflowForge::Github))
        .ok_or("personal scope")?
        .repos
        .push("acme/work-api".to_owned());
    let err = routing
        .resolve_decision_target(&decision, &state, &herdr)
        .err()
        .ok_or("expected ambiguity error even with active_context set")?;
    assert!(err.to_string().contains("ambiguous"), "{err}");
    Ok(())
}

#[test]
fn dispatch_enabled_without_per_context_destinations_preserves_legacy_default() -> TestResult {
    let temp = TempRoot::new("dispatch-default-legacy")?;
    let checkout_work = temp.0.join("checkouts/work-api");
    fs::create_dir_all(&checkout_work)?;
    let sources = load_config(
        &temp.0.join("config"),
        &format!(
            "version = 1\n[dispatch]\ncompletion_confirm_secs = 60\n[defaults]\nworkflows = [\"ticket\"]\n\
             [workflows.ticket.steps.start]\non = [\"ticket_ready\"]\npriority = 60\naction = \"agent\"\n\
             prompt = \"prompts/start.md\"\nvariables = [\"repo\"]\n\
             [contexts.work.repositories.\"acme/work-api\"]\nforge = \"github\"\ncheckout = \"{}\"\npolicy = \"trusted\"\nuser = \"octocat\"\n",
            checkout_work.display()
        ),
    )?;
    let (state, herdr, decision) = work_pr_decision("work-pr-legacy")?;
    assert_eq!(
        sources
            .webhook_routing
            .resolve_decision_target(&decision, &state, &herdr)?,
        WebhookRouteTarget::Legacy
    );
    Ok(())
}
