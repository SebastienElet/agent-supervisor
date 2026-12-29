use std::{
    collections::BTreeMap,
    error::Error,
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
};

use agent_supervisor_config::{SourceScope, WorkflowForge};
use agent_supervisor_domain::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, CommitSha, ConsumptionUnit, EventId, ExternalId, Forge, HerdrId, NonEmptyText,
    PullRequest, PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId,
    SCHEMA_VERSION, SchedulingMetadata, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_process::{
    herdr::HerdrSnapshot,
    route::{Agent, RouteDecision},
};
use agent_supervisor_runtime::{
    inspection::read_snapshot_at,
    observations::Observations,
    plan::PlanPolicy,
    run::{
        AdapterSource, BlockedConfig, BlockedScope, RunError, RunPassOptions, RunReport,
        WakeupBatch, WakeupDispatcher, WakeupOutcome, execute_run_pass,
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

use crate::runtime_support::{
    TestResult,
    adapter::{StaticAdapter, github_adapter, linear_adapter},
    codexbar::StubCodexbar,
    fixtures::make_pr,
    herdr::{StaticHerdr, blocked_agent, empty_herdr, herdr_snapshot},
    temp_root::TempRoot,
    webhook_transport::{
        RecordedWebhookCall, RecordingWebhookTransport, env_dest, github_scope, ok_status,
        recording_webhook_dispatcher, trusted_repos_policy,
    },
};
use crate::scheduling;

mod fail_closed;
mod legacy_and_notifications;
mod linear_routing;
mod mixed_batches;
mod origin_recovery;
mod origin_stamping;
mod pr_notifications;
mod retry_isolation;
mod unrecoverable_origin;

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
    let mut routing = isolated_routing_with_default_for_personal();
    routing
        .destinations
        .insert("personal_bot".to_owned(), env_dest("P_URL", "P_SECRET"));
    routing
        .context_destinations
        .insert("personal".to_owned(), "personal_bot".to_owned());
    routing
}

fn two_repo_policy() -> Result<PlanPolicy, Box<dyn Error>> {
    trusted_repos_policy(&["example/personal-app", "example/work-api"], 4)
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
    let herdr_source = StaticHerdr::from_snapshot(herdr);
    let wakeup = WakeupPolicy::default();
    execute_run_pass(
        store,
        at,
        &herdr_source,
        adapters,
        &StubCodexbar::codex_and_cursor(),
        dispatcher,
        RunPassOptions {
            planning: policy,
            cleanup: None,
            self_update: None,
            policy: &wakeup,
            blocked_config: BlockedConfig::from_secs(1)?,
            blocked_scope,
            budget_policy: None,
        },
    )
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

type CallLog = Arc<Mutex<Vec<RecordedWebhookCall>>>;
type IsolatedDispatcher = (
    RoutedWebhookDispatcher<RecordingWebhookTransport>,
    CallLog,
    CallLog,
);

fn isolated_dispatcher(work_status: Arc<AtomicU16>) -> Result<IsolatedDispatcher, Box<dyn Error>> {
    let legacy_calls = Arc::new(Mutex::new(Vec::new()));
    let work_calls = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = build_work_and_legacy_dispatcher(
        isolated_routing_with_default_for_personal(),
        work_status,
        &legacy_calls,
        &work_calls,
    )?;
    Ok((dispatcher, legacy_calls, work_calls))
}

fn build_work_and_legacy_dispatcher(
    routing: WebhookRoutingConfig,
    work_status: Arc<AtomicU16>,
    legacy_calls: &Arc<Mutex<Vec<RecordedWebhookCall>>>,
    work_calls: &Arc<Mutex<Vec<RecordedWebhookCall>>>,
) -> Result<RoutedWebhookDispatcher<RecordingWebhookTransport>, Box<dyn Error>> {
    Ok(RoutedWebhookDispatcher::new(
        routing,
        Some(recording_webhook_dispatcher(
            "https://legacy.example.invalid/hook",
            "secret-legacy",
            ok_status(),
            legacy_calls,
        )?),
        BTreeMap::from([(
            "work_bot".to_owned(),
            recording_webhook_dispatcher(
                "https://work.example.invalid/hook",
                "secret-work",
                work_status,
                work_calls,
            )?,
        )]),
    ))
}
