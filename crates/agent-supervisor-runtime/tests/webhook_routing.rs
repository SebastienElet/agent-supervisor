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
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use agent_supervisor_config::{SourceScope, WebhookDestinationConfig, WorkflowForge};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, CommitSha, ConsumptionUnit, ExternalId, Forge, NonEmptyText, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, SCHEMA_VERSION, Timestamp,
};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, wakeup::WakeupPolicy};
use agent_supervisor_process::{
    command::{CommandOutput, RunnerError},
    herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
    route::{CodexbarRunner, GuardWindow, Provider},
};
use agent_supervisor_runtime::{
    observations::Observations,
    plan::PlanPolicy,
    run::{AdapterSource, HerdrSource, RunError, RunPassOptions, execute_run_pass},
    webhook::{RoutedWebhookDispatcher, WebhookRoutingConfig},
};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};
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
            "runtime-routing-{label}-{}-{}",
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
            Provider::Antigravity => {
                return Err(RunnerError::SpawnFailed("unused".to_owned()));
            }
        };
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: stdout.to_owned(),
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

#[derive(Debug, Clone)]
struct RecordedCall {
    url: String,
    secret: String,
    payload: WebhookPayload,
}

struct RecordingTransport {
    status_code: u16,
    calls: std::sync::Arc<Mutex<Vec<RecordedCall>>>,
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

fn empty_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
    Ok(parse_snapshot_str(include_str!(
        "../../../tests/fixtures/herdr/snapshot_no_agents.json"
    ))?)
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

fn adapter_with_prs(
    at: &Timestamp,
    prs: Vec<PullRequest>,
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
        tickets: Vec::new(),
    })?)
}

fn two_repo_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    let mut policy = PlanPolicy::default();
    policy.caps.new_starts_per_pass = 2;
    for repo in ["me/personal-app", "acme/work-api"] {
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

fn two_context_routing() -> WebhookRoutingConfig {
    let mut destinations = BTreeMap::new();
    destinations.insert(
        "personal_bot".to_owned(),
        WebhookDestinationConfig {
            url_env: Some("PERSONAL_WEBHOOK_URL".to_owned()),
            secret_env: Some("PERSONAL_WEBHOOK_SECRET".to_owned()),
            ..WebhookDestinationConfig::default()
        },
    );
    destinations.insert(
        "work_bot".to_owned(),
        WebhookDestinationConfig {
            url_env: Some("WORK_WEBHOOK_URL".to_owned()),
            secret_env: Some("WORK_WEBHOOK_SECRET".to_owned()),
            ..WebhookDestinationConfig::default()
        },
    );
    let mut context_destinations = BTreeMap::new();
    context_destinations.insert("personal".to_owned(), "personal_bot".to_owned());
    context_destinations.insert("work".to_owned(), "work_bot".to_owned());
    let mut contexts = BTreeMap::new();
    contexts.insert(
        "personal".to_owned(),
        BTreeMap::from([(
            WorkflowForge::Github,
            SourceScope {
                repos: vec!["me/personal-app".to_owned()],
                bots: Vec::new(),
                worktrees: Vec::new(),
            },
        )]),
    );
    contexts.insert(
        "work".to_owned(),
        BTreeMap::from([(
            WorkflowForge::Github,
            SourceScope {
                repos: vec!["acme/work-api".to_owned()],
                bots: vec!["work-bot".to_owned()],
                worktrees: Vec::new(),
            },
        )]),
    );
    WebhookRoutingConfig {
        destinations,
        context_destinations,
        contexts,
        active_context: None,
        ..WebhookRoutingConfig::default()
    }
}

fn make_recording_dispatcher(
    url: &str,
    secret: &str,
    status_code: u16,
    calls: &std::sync::Arc<Mutex<Vec<RecordedCall>>>,
) -> Result<WebhookWakeupDispatcher<RecordingTransport>, Box<dyn Error>> {
    Ok(WebhookWakeupDispatcher::new(
        WebhookConfig::new(WebhookUrl::parse(url)?, WebhookSecret::parse(secret)?),
        RecordingTransport {
            status_code,
            calls: std::sync::Arc::clone(calls),
        },
    ))
}

fn run_test_pass(
    store: &StateStore,
    at: Timestamp,
    prs: Vec<PullRequest>,
    policy: &PlanPolicy,
    dispatcher: &dyn agent_supervisor_runtime::run::WakeupDispatcher,
) -> Result<agent_supervisor_runtime::run::RunReport, RunError> {
    let herdr = StaticHerdr(empty_herdr().map_err(|err| RunError::WakeupDispatch {
        message: err.to_string(),
    })?);
    let adapter =
        StaticAdapter(
            adapter_with_prs(&at, prs).map_err(|err| RunError::WakeupDispatch {
                message: err.to_string(),
            })?,
        );
    let wakeup = WakeupPolicy::default();
    execute_run_pass(
        store,
        at,
        &herdr,
        &[&adapter],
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
            blocked_config: agent_supervisor_runtime::run::BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            session_events: agent_supervisor_store::session_events::SessionEventConfig::default(),
        },
    )
}

#[test]
fn routes_two_contexts_to_two_distinct_destinations_and_records_each_delivery() -> TestResult {
    let temp = TempRoot::new("two-contexts")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;

    let personal_calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let work_calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let legacy_calls = std::sync::Arc::new(Mutex::new(Vec::new()));

    let mut destinations = BTreeMap::new();
    destinations.insert(
        "personal_bot".to_owned(),
        make_recording_dispatcher(
            "https://personal.example.invalid/hook",
            "secret-personal-only",
            200,
            &personal_calls,
        )?,
    );
    destinations.insert(
        "work_bot".to_owned(),
        make_recording_dispatcher(
            "https://work.example.invalid/hook",
            "secret-work-only",
            202,
            &work_calls,
        )?,
    );
    let legacy = make_recording_dispatcher(
        "https://legacy.example.invalid/hook",
        "secret-legacy-unused",
        200,
        &legacy_calls,
    )?;
    let dispatcher =
        RoutedWebhookDispatcher::new(two_context_routing(), Some(legacy), destinations);

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let _ = run_test_pass(
        &store,
        t0.clone(),
        vec![
            make_pr("me/personal-app", 1, &t0, None)?,
            make_pr("acme/work-api", 2, &t0, None)?,
        ],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let report = run_test_pass(
        &store,
        t1.clone(),
        vec![
            make_pr("me/personal-app", 1, &t1, Some(CiConclusion::Failure))?,
            make_pr("acme/work-api", 2, &t1, Some(CiConclusion::Failure))?,
        ],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    assert_eq!(report.counters.wakeups, 2);
    assert_eq!(report.sent_decisions.len(), 2);
    assert_eq!(report.webhook_deliveries.len(), 2);
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());

    let p_calls = personal_calls.lock().map_err(|_| "lock")?.clone();
    let w_calls = work_calls.lock().map_err(|_| "lock")?.clone();
    assert_eq!(p_calls.len(), 1);
    assert_eq!(w_calls.len(), 1);
    let p_call = p_calls.first().ok_or("personal call")?;
    let w_call = w_calls.first().ok_or("work call")?;
    assert_eq!(p_call.url, "https://personal.example.invalid/hook");
    assert_eq!(w_call.url, "https://work.example.invalid/hook");
    assert_eq!(p_call.secret, "secret-personal-only");
    assert_eq!(w_call.secret, "secret-work-only");
    assert_eq!(p_call.payload.decision_count, 1);
    assert_eq!(w_call.payload.decision_count, 1);
    assert_ne!(
        p_call.payload.decisions.first().map(|d| &d.id),
        w_call.payload.decisions.first().map(|d| &d.id)
    );

    let report_json = serde_json::to_string(&report)?;
    assert!(!report_json.contains("secret-personal-only"));
    assert!(!report_json.contains("secret-work-only"));
    assert!(!report_json.contains("personal.example.invalid"));
    assert!(!report_json.contains("work.example.invalid"));
    assert!(report_json.contains("personal_bot"));
    assert!(report_json.contains("work_bot"));

    let observations = Observations::load(store.paths())?;
    let last_pass = observations.passes.last().ok_or("last pass")?;
    assert_eq!(last_pass.deliveries().len(), 2);
    Ok(())
}

#[test]
fn missing_bound_destination_env_fails_closed_without_falling_back_to_legacy() -> TestResult {
    let temp = TempRoot::new("missing-dest")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;

    let legacy_calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let legacy = make_recording_dispatcher(
        "https://legacy.example.invalid/hook",
        "secret-legacy",
        200,
        &legacy_calls,
    )?;
    let dispatcher =
        RoutedWebhookDispatcher::new(two_context_routing(), Some(legacy), BTreeMap::new());

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let _ = run_test_pass(
        &store,
        t0.clone(),
        vec![make_pr("acme/work-api", 2, &t0, None)?],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let err = run_test_pass(
        &store,
        t1.clone(),
        vec![make_pr(
            "acme/work-api",
            2,
            &t1,
            Some(CiConclusion::Failure),
        )?],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )
    .err()
    .ok_or("expected fail-closed error")?;
    assert!(err.to_string().contains("work_bot"), "{err}");
    assert!(err.to_string().contains("WORK_WEBHOOK_URL"), "{err}");
    assert!(legacy_calls.lock().map_err(|_| "lock")?.is_empty());
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .decisions()
            .first()
            .map(agent_supervisor_store::store::DecisionRecord::status),
        Some(DecisionStatus::Pending)
    );
    Ok(())
}

#[test]
fn ambiguous_repository_across_two_destinations_fails_closed_before_sending() -> TestResult {
    let temp = TempRoot::new("ambiguous")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;

    let mut routing = two_context_routing();
    routing
        .contexts
        .get_mut("personal")
        .and_then(|forges| forges.get_mut(&WorkflowForge::Github))
        .ok_or("personal scope")?
        .repos
        .push("acme/work-api".to_owned());

    let sent_calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let mut destinations = BTreeMap::new();
    for (name, host) in [("personal_bot", "personal"), ("work_bot", "work")] {
        destinations.insert(
            name.to_owned(),
            make_recording_dispatcher(
                &format!("https://{host}.example.invalid/hook"),
                &format!("secret-{name}"),
                200,
                &sent_calls,
            )?,
        );
    }
    let dispatcher = RoutedWebhookDispatcher::new(routing, None, destinations);

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let _ = run_test_pass(
        &store,
        t0.clone(),
        vec![
            make_pr("me/personal-app", 1, &t0, None)?,
            make_pr("acme/work-api", 2, &t0, None)?,
        ],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let err = run_test_pass(
        &store,
        t1.clone(),
        vec![
            make_pr("me/personal-app", 1, &t1, Some(CiConclusion::Failure))?,
            make_pr("acme/work-api", 2, &t1, Some(CiConclusion::Failure))?,
        ],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )
    .err()
    .ok_or("expected ambiguity error")?;
    assert!(err.to_string().contains("ambiguous"), "{err}");
    assert!(sent_calls.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn partial_failure_preserves_first_accepted_delivery_and_rolls_back_second() -> TestResult {
    let temp = TempRoot::new("partial-failure")?;
    let store = StateStore::new(&temp.0, RunMode::Live);
    let policy = two_repo_policy()?;

    let personal_calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let work_calls = std::sync::Arc::new(Mutex::new(Vec::new()));
    let mut destinations = BTreeMap::new();
    destinations.insert(
        "personal_bot".to_owned(),
        make_recording_dispatcher(
            "https://personal.example.invalid/hook",
            "secret-personal",
            200,
            &personal_calls,
        )?,
    );
    destinations.insert(
        "work_bot".to_owned(),
        make_recording_dispatcher(
            "https://work.example.invalid/hook",
            "secret-work",
            500,
            &work_calls,
        )?,
    );
    let dispatcher = RoutedWebhookDispatcher::new(two_context_routing(), None, destinations);

    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let _ = run_test_pass(
        &store,
        t0.clone(),
        vec![
            make_pr("me/personal-app", 1, &t0, None)?,
            make_pr("acme/work-api", 2, &t0, None)?,
        ],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )?;

    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    let err = run_test_pass(
        &store,
        t1.clone(),
        vec![
            make_pr("me/personal-app", 1, &t1, Some(CiConclusion::Failure))?,
            make_pr("acme/work-api", 2, &t1, Some(CiConclusion::Failure))?,
        ],
        &policy,
        &scheduling::PlannedDispatcher(&dispatcher),
    )
    .err()
    .ok_or("expected work_bot rejection")?;
    assert!(matches!(
        err,
        RunError::WebhookRejected { status_code: 500 }
    ));

    let state = store.load_state()?.ok_or("state")?;
    let sent = state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Sent)
        .count();
    let pending = state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Pending)
        .count();
    assert_eq!(sent, 1);
    assert_eq!(pending, 1);
    Ok(())
}
