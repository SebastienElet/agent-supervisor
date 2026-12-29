use std::{
    collections::BTreeMap,
    error::Error,
    sync::{Arc, Mutex, atomic::AtomicU16},
};

use agent_supervisor_config::{SourceScope, WorkflowForge};
use agent_supervisor_domain::{CiConclusion, PullRequest, Timestamp};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_runtime::{
    observations::Observations,
    plan::PlanPolicy,
    run::{BlockedConfig, RunError, RunPassOptions, RunReport, WakeupDispatcher, execute_run_pass},
    webhook::{RoutedWebhookDispatcher, WebhookRoutingConfig},
};
use agent_supervisor_store::store::{DecisionStatus, RunMode, StateStore};
use agent_supervisor_webhook::WebhookWakeupDispatcher;

use crate::runtime_support::{
    TestResult,
    adapter::{StaticAdapter, github_adapter},
    codexbar::StubCodexbar,
    fixtures::make_pr,
    herdr::{StaticHerdr, empty_herdr},
    temp_root::TempRoot,
    webhook_transport::{
        RecordedWebhookCall, RecordingWebhookTransport, env_dest, recording_webhook_dispatcher,
        trusted_repos_policy,
    },
};
use crate::scheduling;

mod failures;

fn two_repo_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    trusted_repos_policy(&["me/personal-app", "acme/work-api"], 2)
}

fn two_context_routing() -> WebhookRoutingConfig {
    let destinations = BTreeMap::from([
        (
            "personal_bot".to_owned(),
            env_dest("PERSONAL_WEBHOOK_URL", "PERSONAL_WEBHOOK_SECRET"),
        ),
        (
            "work_bot".to_owned(),
            env_dest("WORK_WEBHOOK_URL", "WORK_WEBHOOK_SECRET"),
        ),
    ]);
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
    calls: &Arc<Mutex<Vec<RecordedWebhookCall>>>,
) -> Result<WebhookWakeupDispatcher<RecordingWebhookTransport>, Box<dyn Error>> {
    recording_webhook_dispatcher(url, secret, Arc::new(AtomicU16::new(status_code)), calls)
}

fn run_test_pass(
    store: &StateStore,
    at: Timestamp,
    prs: Vec<PullRequest>,
    policy: &PlanPolicy,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let herdr =
        StaticHerdr::from_snapshot(empty_herdr().map_err(|err| RunError::WakeupDispatch {
            message: err.to_string(),
        })?);
    let adapter = StaticAdapter::ok(github_adapter(&at, prs, Vec::new(), Vec::new()).map_err(
        |err| RunError::WakeupDispatch {
            message: err.to_string(),
        },
    )?);
    let wakeup = WakeupPolicy::default();
    execute_run_pass(
        store,
        at,
        &herdr,
        &[&adapter],
        &StubCodexbar::codex_and_cursor(),
        dispatcher,
        RunPassOptions {
            planning: policy,
            cleanup: None,
            self_update: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
        },
    )
}

fn run_two_pr_failure_sequence(
    store: &StateStore,
    policy: &PlanPolicy,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<Result<RunReport, RunError>, Box<dyn Error>> {
    let t0 = Timestamp::parse("2026-12-15T14:00:00Z")?;
    let _ = run_test_pass(
        store,
        t0.clone(),
        vec![
            make_pr("me/personal-app", 1, &t0, None)?,
            make_pr("acme/work-api", 2, &t0, None)?,
        ],
        policy,
        dispatcher,
    )?;
    let t1 = Timestamp::parse("2026-12-15T14:05:00Z")?;
    Ok(run_test_pass(
        store,
        t1.clone(),
        vec![
            make_pr("me/personal-app", 1, &t1, Some(CiConclusion::Failure))?,
            make_pr("acme/work-api", 2, &t1, Some(CiConclusion::Failure))?,
        ],
        policy,
        dispatcher,
    ))
}

#[test]
fn routes_two_contexts_to_two_distinct_destinations_and_records_each_delivery() -> TestResult {
    let temp = TempRoot::new("routing", "two-contexts")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;

    let personal_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));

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
    let report =
        run_two_pr_failure_sequence(&store, &policy, &scheduling::PlannedDispatcher(&dispatcher))??;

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
    let temp = TempRoot::new("routing", "missing-dest")?;
    let store = temp.store(RunMode::Live);
    let policy = two_repo_policy()?;

    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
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
