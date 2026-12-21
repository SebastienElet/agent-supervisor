mod blocked;
mod cli;
mod debounce;
pub(crate) mod decision_id;
pub mod dispatch;
mod evaluate;
mod personal;
mod planning;
mod ports;
mod preview;
pub(crate) mod sources;
pub use preview::preview_pass;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    io::Write as _,
};

use serde::{Deserialize, Serialize};

use crate::{
    budget::{BudgetDeferral, BudgetError, BudgetGate, BudgetPolicy, evaluate_state_budget_gate},
    digest::{DigestError, DigestSnapshot, is_rate_limit_skipped, reconcile_snapshot},
    herdr::{HerdrError, HerdrSnapshot, SnapshotCounters},
    route::{Agent, CodexbarRunner, RouteDecision, route_with_runner},
    state::{
        AdapterId, AdapterResult, AdapterResultInput, EventId, NonEmptyText, PartialError,
        PullRequest, SCHEMA_VERSION, Ticket, Timestamp, ValidationError,
    },
    store::{
        DecisionId, DecisionRecord, DecisionStatus, MachineState, RunLockAcquisition, RunMode,
        StateStore, StoreError,
    },
};

pub(crate) use blocked::read_blocked_state;
pub use blocked::{
    BLOCKED_STATE_FILE_NAME, BLOCKED_STATE_SCHEMA_VERSION, BlockedConfig, BlockedEvaluation,
    BlockedTracker, BlockedTrackerState, BlockedTrackerStateInput, CiProgress,
    DEFAULT_BLOCKED_THRESHOLD, DEFAULT_BLOCKED_THRESHOLD_SECS, HerdrProgress,
    KIND_DECLARED_BLOCKED, PrProgress, ProgressSnapshot, ReviewProgress, TrackedWork, WorkKey,
    WorkObservation, blocked_state_path,
};
pub use cli::{RunArgs, run_cli, run_tick};
pub use debounce::{
    DEFAULT_DEBOUNCE_INTERVAL, DEFAULT_DEBOUNCE_INTERVAL_SECS, DEFAULT_HOURLY_WINDOW,
    DEFAULT_HOURLY_WINDOW_SECS, DEFAULT_MAX_WAKEUPS_PER_HOUR, DEFAULT_POLL_INTERVAL,
    DEFAULT_POLL_INTERVAL_SECS, DEFAULT_WINDOW_END_HOUR, DEFAULT_WINDOW_START_HOUR, UtcOffset,
    WakeupBlockReason, WakeupDeferral, WakeupGate, WakeupPolicy, WindowTimezone,
    evaluate_state_wakeup_gate, evaluate_wakeup_gate, extract_wakeup_timestamps,
    is_within_weekday_window,
};
pub use decision_id::derive_decision_id;
pub(crate) use decision_id::sha256;
pub use evaluate::{
    DegradedScopes, KIND_CI_FAILURE, KIND_CI_PASSED, KIND_PR_APPROVED, KIND_PR_COMMENT,
    KIND_PR_TASK, KIND_REVIEW_CHANGES_REQUESTED, KIND_TICKET_COMMENT, KIND_TICKET_UPDATE,
    ReevaluationOutcome, evaluate_pending_decision,
};
pub(crate) use personal::{has_active_session, is_personal, may_dispatch};
pub use ports::{
    AdapterSource, BitbucketAdapterSource, DisabledWakeupDispatcher, GithubAdapterSource,
    HerdrSource, WakeupBatch, WakeupDispatcher, WakeupOutcome,
};

#[derive(Debug)]
pub enum RunError {
    InvalidConfig {
        reason: &'static str,
    },
    Herdr(HerdrError),
    Digest(DigestError),
    Linear(crate::linear::LinearError),
    Bitbucket(crate::bitbucket::BitbucketError),
    SourceConfig {
        message: String,
    },
    Store(StoreError),
    Validation(ValidationError),
    AdapterMismatch {
        expected: AdapterId,
        found: AdapterId,
    },
    ClockRegression {
        previous: Timestamp,
        current: Timestamp,
    },
    WakeupDispatch {
        message: String,
    },
    WebhookRejected {
        status_code: u16,
    },
    Budget(BudgetError),
    InvalidJson {
        message: String,
    },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid run configuration: {reason}"),
            Self::Herdr(err) => write!(f, "herdr snapshot failed: {err}"),
            Self::Linear(err) => write!(f, "Linear adapter failed: {err}"),
            Self::Bitbucket(err) => write!(f, "Bitbucket adapter failed: {err}"),
            Self::SourceConfig { message } => {
                write!(f, "invalid run source configuration: {message}")
            }
            Self::Digest(err) => write!(f, "adapter digest failed: {err}"),
            Self::Store(err) => write!(f, "state store failed: {err}"),
            Self::Validation(err) => write!(f, "state validation failed: {err}"),
            Self::AdapterMismatch { expected, found } => {
                write!(
                    f,
                    "adapter mismatch: expected `{expected}`, found `{found}`"
                )
            }
            Self::ClockRegression { previous, current } => write!(
                f,
                "run timestamp `{current}` precedes previous state timestamp `{previous}`"
            ),
            Self::WakeupDispatch { message } => write!(f, "wakeup dispatch failed: {message}"),
            Self::WebhookRejected { status_code } => write!(
                f,
                "wakeup dispatch failed: webhook rejected request with HTTP {status_code}"
            ),
            Self::Budget(err) => write!(f, "budget evaluation failed: {err}"),
            Self::InvalidJson { message } => write!(f, "JSON serialization failed: {message}"),
        }
    }
}

impl Error for RunError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Herdr(err) => Some(err),
            Self::Digest(err) => Some(err),
            Self::Linear(err) => Some(err),
            Self::Bitbucket(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Validation(err) => Some(err),
            Self::Budget(err) => Some(err),
            Self::InvalidConfig { .. }
            | Self::AdapterMismatch { .. }
            | Self::ClockRegression { .. }
            | Self::WakeupDispatch { .. }
            | Self::WebhookRejected { .. }
            | Self::InvalidJson { .. }
            | Self::SourceConfig { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    BaselineInitialized,
    Evaluated,
    LockedBusy,
    Paused,
}

impl RunStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BaselineInitialized => "baseline_initialized",
            Self::Evaluated => "evaluated",
            Self::LockedBusy => "locked_busy",
            Self::Paused => "paused",
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunCounters {
    pub events_detected: usize,
    pub decisions_needed: usize,
    pub decisions_created: usize,
    pub decisions_obsoleted: usize,
    pub decisions_deferred: usize,
    pub wakeups: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub plan: Option<crate::plan::Plan>,
    pub mode: RunMode,
    pub status: RunStatus,
    pub evaluated_at: Timestamp,
    pub state_path: String,
    pub counters: RunCounters,
    pub herdr: Option<SnapshotCounters>,
    pub route: Option<RouteDecision>,
    pub rate_limit_skipped: bool,
    pub partial_errors: Vec<PartialError>,
    pub new_events: Vec<EventId>,
    pub created_decisions: Vec<DecisionId>,
    pub obsoleted_decisions: Vec<DecisionId>,
    pub pending_decisions: Vec<DecisionId>,
    pub sent_decisions: Vec<DecisionId>,
    #[serde(default)]
    pub active_issue_sessions: Vec<crate::state::TicketKey>,
    #[serde(skip)]
    pub(crate) observed_agents: Vec<crate::herdr::AgentSnapshot>,
    #[serde(skip)]
    pub(crate) blocked_threshold_secs: Option<u64>,
    #[serde(skip)]
    pub(crate) webhook_delivery: Option<crate::webhook::WebhookDelivery>,
    #[serde(skip)]
    pub(crate) eligible_decisions: Vec<DecisionId>,
    #[serde(skip)]
    pub(crate) delivery_skipped: bool,
    #[serde(skip)]
    pub(crate) event_reasons: BTreeMap<EventId, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wakeup_deferral: Option<WakeupDeferral>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_deferral: Option<BudgetDeferral>,
}

/// Executes a single deterministic supervisor pass.
///
/// Acquires the mode-scoped run lock, reads Herdr, the normalized forge/tracker adapter, and quota
/// routing, compares against persisted state, re-evaluates `pending` decisions against current
/// state before any wake-up, archives unjustified decisions as `obsolete`, and atomically persists
/// state. In [`RunMode::DryRun`], `dispatcher` is never invoked and writes target only the dry-run
/// store.
///
/// # Errors
/// Returns [`RunError`] on lock/store I/O errors, Herdr or adapter read failures, validation
/// errors, timestamp regression, or wake-up dispatch failures.
pub fn run_pass(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    let policy = WakeupPolicy::default();
    execute_run_pass(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        RunPassOptions {
            cleanup: None,
            incidents: None,
            policy: &policy,
            blocked_config: BlockedConfig::default(),
            budget_policy: None,
            planning: &crate::plan::PlanPolicy::default(),
        },
    )
}

/// Executes a single deterministic supervisor pass with an explicit [`WakeupPolicy`].
///
/// Polling, state reconciliation, pending decision creation, and re-evaluation run on every pass;
/// `policy` gates only wake-up delivery.
///
/// # Errors
/// Returns [`RunError`] on lock/store I/O errors, Herdr or adapter read failures, validation
/// errors, timestamp regression, or wake-up dispatch failures.
pub fn run_pass_with_policy(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    policy: &WakeupPolicy,
) -> Result<RunReport, RunError> {
    execute_run_pass(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        RunPassOptions {
            cleanup: None,
            incidents: None,
            policy,
            blocked_config: BlockedConfig::default(),
            budget_policy: None,
            planning: &crate::plan::PlanPolicy::default(),
        },
    )
}

/// Executes a single deterministic supervisor pass with an explicit declared-blocked threshold.
///
/// # Errors
/// Returns [`RunError`] on lock/store I/O errors, Herdr or adapter read failures, validation
/// errors, timestamp regression, or wake-up dispatch failures.
pub fn run_pass_with_blocked_config(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    blocked_config: BlockedConfig,
) -> Result<RunReport, RunError> {
    let policy = WakeupPolicy::default();
    execute_run_pass(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        RunPassOptions {
            cleanup: None,
            incidents: None,
            policy: &policy,
            blocked_config,
            budget_policy: None,
            planning: &crate::plan::PlanPolicy::default(),
        },
    )
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunPolicies {
    pub planning: crate::plan::PlanPolicy,
    pub wakeup: WakeupPolicy,
    pub budget: BudgetPolicy,
    pub blocked: BlockedConfig,
}

/// Executes a single deterministic supervisor pass with explicit debounce, budget, and blocked
/// policies.
///
/// # Errors
/// Returns [`RunError`] on lock/store I/O errors, Herdr or adapter read failures, validation
/// errors, timestamp regression, budget errors, or wake-up dispatch failures.
pub fn run_pass_with_budget(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    policies: &RunPolicies,
) -> Result<RunReport, RunError> {
    execute_run_pass(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        RunPassOptions {
            cleanup: None,
            incidents: None,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            budget_policy: Some(&policies.budget),
            planning: &policies.planning,
        },
    )
}

/// Executes one pass over distinct adapters, sharing the lock, state and grouped wake-up.
///
/// # Errors
/// Returns [`RunError`] for duplicate adapters or any collection, state or delivery failure.
pub fn run_pass_with_sources(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    policies: &RunPolicies,
) -> Result<RunReport, RunError> {
    execute_run_pass(
        store,
        now,
        herdr,
        adapters,
        codexbar,
        dispatcher,
        RunPassOptions {
            cleanup: None,
            incidents: None,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            budget_policy: Some(&policies.budget),
            planning: &policies.planning,
        },
    )
}

/// Runs configured sources through the planner without the optional Grok Bot budget gate.
///
/// # Errors
/// Returns a run error on invalid inputs, collection, planning, persistence or delivery failure.
pub fn run_pass_with_planning(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    policies: &RunPolicies,
) -> Result<RunReport, RunError> {
    execute_run_pass(
        store,
        now,
        herdr,
        adapters,
        codexbar,
        dispatcher,
        RunPassOptions {
            cleanup: None,
            incidents: None,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            budget_policy: None,
            planning: &policies.planning,
        },
    )
}

#[derive(Clone, Copy)]
struct RunPassOptions<'a> {
    planning: &'a crate::plan::PlanPolicy,
    cleanup: Option<&'a crate::cleanup::CleanupConfig>,
    incidents: Option<&'a crate::incidents::PublicationConfig>,
    policy: &'a WakeupPolicy,
    blocked_config: BlockedConfig,
    budget_policy: Option<&'a BudgetPolicy>,
}

fn execute_run_pass(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let mut planning_policy = options.planning.clone();
    planning_policy.wakeup = *options.policy;
    let options = RunPassOptions {
        planning: &planning_policy,
        ..options
    };
    let mode = store.mode();
    let state_path = store.paths().state_file().display().to_string();

    let lock = match store.try_acquire_run_lock().map_err(RunError::Store)? {
        RunLockAcquisition::Acquired(lock) => lock,
        RunLockAcquisition::Busy => return Ok(locked_busy_report(mode, now, state_path)),
    };

    let result = if crate::control::is_paused(store.paths()).map_err(RunError::Store)? {
        let mut report = locked_busy_report(mode, now.clone(), state_path);
        report.status = RunStatus::Paused;
        Ok(report)
    } else {
        execute_locked_pass(
            &lock,
            now.clone(),
            herdr,
            adapters,
            codexbar,
            dispatcher,
            options,
        )
    };
    if crate::inspect::record_pass(&lock, store, &now, &result).is_err() {
        let _ = writeln!(
            std::io::stderr().lock(),
            "run: could not persist inspection observations"
        );
    }
    if result.is_ok() {
        lock.release().map_err(RunError::Store)?;
    }
    result
}

fn execute_locked_pass(
    lock: &crate::store::RunLock,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let mode = lock.mode();
    let state_path = lock.paths().state_file().display().to_string();

    let previous_state = lock.load_state().map_err(RunError::Store)?;
    let pass_inputs = collect_inputs(
        previous_state.as_ref(),
        mode,
        now,
        state_path,
        herdr,
        adapters,
        codexbar,
        options.blocked_config,
    )?;

    match previous_state {
        None => initialize_baseline_pass(lock, pass_inputs, options),
        Some(state) => evaluate_diff_pass(
            lock,
            state,
            pass_inputs,
            DispatchSources {
                herdr,
                adapters,
                codexbar,
            },
            dispatcher,
            options,
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pass collection joins explicit read-only source boundaries"
)]
fn collect_inputs(
    previous_state: Option<&MachineState>,
    mode: RunMode,
    now: Timestamp,
    state_path: String,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    blocked_config: BlockedConfig,
) -> Result<PassInputs, RunError> {
    if let Some(prev) = &previous_state
        && now < *prev.updated_at()
    {
        return Err(RunError::ClockRegression {
            previous: prev.updated_at().clone(),
            current: now,
        });
    }

    let mut seen = BTreeSet::new();
    if adapters.is_empty()
        || adapters
            .iter()
            .any(|adapter| !seen.insert(adapter.adapter_id()))
    {
        return Err(RunError::InvalidConfig {
            reason: "sources must contain distinct adapters",
        });
    }
    let herdr_snapshot = herdr.read_snapshot().map_err(RunError::Herdr)?;
    let mut adapter_results = Vec::new();
    for adapter in adapters {
        let expected = adapter.adapter_id();
        let previous = previous_state
            .as_ref()
            .and_then(|state| state.adapter(expected));
        let result = adapter.collect_with_previous(previous, now.clone())?;
        if result.adapter() != expected {
            return Err(RunError::AdapterMismatch {
                expected,
                found: result.adapter(),
            });
        }
        adapter_results.push(result);
    }
    let degraded = adapter_results
        .iter()
        .map(|result| {
            (
                result.adapter(),
                DegradedScopes::from_adapter_result(result),
            )
        })
        .collect();
    let route_decision = route_with_runner(codexbar);

    Ok(PassInputs {
        mode,
        now,
        state_path,
        herdr_snapshot,
        adapter_results,
        degraded,
        route_decision,
        blocked_config,
    })
}

struct PassInputs {
    mode: RunMode,
    now: Timestamp,
    state_path: String,
    herdr_snapshot: HerdrSnapshot,
    adapter_results: Vec<AdapterResult>,
    degraded: BTreeMap<AdapterId, DegradedScopes>,
    route_decision: RouteDecision,
    blocked_config: BlockedConfig,
}

impl PassInputs {
    fn enqueue(
        &self,
        state: &mut MachineState,
        paths: &crate::store::StatePaths,
        policy: &crate::plan::PlanPolicy,
    ) -> Result<Vec<DecisionId>, RunError> {
        personal::enqueue_open_issues(
            state,
            paths,
            &self.degraded,
            &self.now,
            self.herdr_snapshot.active_issue_sessions(),
            policy,
        )
    }

    const fn blocked_context(&self) -> blocked::BlockedPassContext<'_> {
        blocked::BlockedPassContext {
            herdr: &self.herdr_snapshot,
            refreshed: &self.degraded,
            now: &self.now,
            config: self.blocked_config,
        }
    }

    fn derive_decisions(
        &self,
        state: &mut MachineState,
        new_events: &[EventId],
        obsoleted_decisions: &mut Vec<DecisionId>,
    ) -> Result<evaluate::DecisionDerivation, RunError> {
        let mut candidates = Vec::new();
        let mut reasons = BTreeMap::new();
        for (adapter, degraded) in &self.degraded {
            obsoleted_decisions.extend(obsolete_unjustified_decisions(
                state, *adapter, degraded, &self.now,
            )?);
            let derivation = evaluate::derive_new_decisions(
                new_events,
                state.adapters(),
                *adapter,
                degraded,
                &self.now,
            )
            .map_err(RunError::Store)?;
            candidates.extend(derivation.decisions);
            reasons.extend(derivation.reasons);
        }
        Ok(evaluate::DecisionDerivation {
            decisions: candidates,
            reasons,
        })
    }

    fn plan(
        &self,
        state: &MachineState,
        policy: &crate::plan::PlanPolicy,
    ) -> Result<crate::plan::Plan, RunError> {
        planning::evaluate(
            state,
            &self.herdr_snapshot,
            &self.route_decision,
            &self.degraded,
            policy,
            &self.now,
        )
    }

    fn partial_errors(&self) -> Vec<PartialError> {
        self.adapter_results
            .iter()
            .flat_map(|result| result.partial_errors().iter().cloned())
            .collect()
    }

    fn rate_limit_skipped(&self) -> bool {
        self.adapter_results.iter().any(is_rate_limit_skipped)
    }
}

const fn locked_busy_report(mode: RunMode, now: Timestamp, state_path: String) -> RunReport {
    RunReport {
        preview: false,
        plan: None,
        mode,
        status: RunStatus::LockedBusy,
        evaluated_at: now,
        state_path,
        counters: RunCounters {
            events_detected: 0,
            decisions_needed: 0,
            decisions_created: 0,
            decisions_obsoleted: 0,
            decisions_deferred: 0,
            wakeups: 0,
        },
        herdr: None,
        route: None,
        rate_limit_skipped: false,
        partial_errors: Vec::new(),
        new_events: Vec::new(),
        created_decisions: Vec::new(),
        obsoleted_decisions: Vec::new(),
        pending_decisions: Vec::new(),
        sent_decisions: Vec::new(),
        active_issue_sessions: Vec::new(),
        observed_agents: Vec::new(),
        blocked_threshold_secs: None,
        webhook_delivery: None,
        eligible_decisions: Vec::new(),
        delivery_skipped: false,
        event_reasons: BTreeMap::new(),
        wakeup_deferral: None,
        budget_deferral: None,
    }
}

fn initialize_baseline_pass(
    lock: &crate::store::RunLock,
    inputs: PassInputs,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let rate_limit_skipped = inputs.rate_limit_skipped();
    let partial_errors = inputs.partial_errors();
    let herdr_counters = inputs.herdr_snapshot.counters();
    let mut baseline = MachineState::empty(inputs.mode, inputs.now.clone());
    for result in &inputs.adapter_results {
        baseline.upsert_adapter(build_reconciled_adapter(
            result,
            result.pull_requests().to_vec(),
            result.tickets().to_vec(),
        )?);
    }
    let blocked_ctx = inputs.blocked_context();
    let mut created_decisions = personal::enqueue_open_issues(
        &mut baseline,
        lock.paths(),
        &inputs.degraded,
        &inputs.now,
        inputs.herdr_snapshot.active_issue_sessions(),
        options.planning,
    )?;
    let (blocked_baseline, blocked_decisions) =
        blocked::baseline_state(inputs.mode, baseline.adapters(), &blocked_ctx)?;
    created_decisions.extend(queue_new_decisions(
        &mut baseline,
        blocked_decisions,
        lock.paths(),
        &mut BTreeMap::new(),
    )?);
    planning::refresh_ignored(&mut baseline, &inputs.herdr_snapshot, lock.paths())?;
    let planned = planning::evaluate(
        &baseline,
        &inputs.herdr_snapshot,
        &inputs.route_decision,
        &inputs.degraded,
        options.planning,
        &inputs.now,
    )?;
    crate::incidents::collect(&mut baseline, &inputs.herdr_snapshot, &inputs.now, &planned)
        .map_err(|message| RunError::SourceConfig { message })?;
    lock.save_state(&baseline).map_err(RunError::Store)?;
    publish_incidents(lock, &mut baseline, options)?;
    blocked::save_blocked_state(lock.paths(), &blocked_baseline)?;
    Ok(RunReport {
        preview: false,
        plan: Some(planned),
        mode: inputs.mode,
        status: RunStatus::BaselineInitialized,
        evaluated_at: inputs.now,
        state_path: inputs.state_path,
        counters: RunCounters {
            decisions_created: created_decisions.len(),
            decisions_needed: created_decisions.len(),
            ..RunCounters::default()
        },
        herdr: Some(herdr_counters),
        route: Some(inputs.route_decision),
        rate_limit_skipped,
        partial_errors,
        new_events: Vec::new(),
        created_decisions: created_decisions.clone(),
        obsoleted_decisions: Vec::new(),
        pending_decisions: created_decisions,
        sent_decisions: Vec::new(),
        active_issue_sessions: inputs.herdr_snapshot.active_issue_sessions().to_vec(),
        observed_agents: inputs.herdr_snapshot.agents().to_vec(),
        blocked_threshold_secs: Some(inputs.blocked_config.threshold().as_secs()),
        webhook_delivery: None,
        eligible_decisions: Vec::new(),
        delivery_skipped: false,
        event_reasons: BTreeMap::new(),
        wakeup_deferral: None,
        budget_deferral: None,
    })
}

fn evaluate_diff_pass(
    lock: &crate::store::RunLock,
    mut state: MachineState,
    inputs: PassInputs,
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    let rate_limit_skipped = inputs.rate_limit_skipped();
    let partial_errors = inputs.partial_errors();
    let herdr_counters = inputs.herdr_snapshot.counters();
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::track(&mut state, cleanup);
    }
    state
        .set_updated_at(inputs.now.clone())
        .map_err(RunError::Store)?;
    let PreparedPass {
        blocked_state,
        new_events,
        obsoleted_decisions,
        created_decisions,
        event_reasons,
        applied_controls,
        mut planned,
    } = prepare_pass(
        &mut state,
        &inputs,
        sources.adapters,
        lock.paths(),
        options.planning,
    )?;
    if inputs.mode == RunMode::Live {
        dispatcher.recover(lock, &mut state, &inputs.now)?;
        planned = inputs.plan(&state, options.planning)?;
    }
    record_incidents(lock, &mut state, &inputs, options, &planned)?;
    let (justified_pending, deferred_count) = classify_pending_decisions(&state, &inputs.degraded);

    let mut counters = RunCounters {
        events_detected: new_events.len(),
        decisions_needed: justified_pending.len(),
        decisions_created: created_decisions.len(),
        decisions_obsoleted: obsoleted_decisions.len(),
        decisions_deferred: deferred_count,
        wakeups: 0,
    };

    lock.save_state(&state).map_err(RunError::Store)?;
    crate::control::acknowledge(applied_controls).map_err(RunError::Store)?;
    blocked::save_blocked_state(lock.paths(), &blocked_state)?;
    if let Some(cleanup) = options.cleanup {
        crate::cleanup::run(lock, &mut state, cleanup)?;
    }

    let mut notifications = dispatch::notify(
        lock,
        &mut state,
        dispatcher,
        &inputs.route_decision,
        &inputs.now,
        options.policy,
        &justified_pending,
    )?;
    let dispatch = dispatch_wakeups_if_allowed(
        lock,
        &mut state,
        &inputs,
        &justified_pending,
        sources,
        dispatcher,
        options,
    )?;
    counters.wakeups =
        usize::from(!dispatch.sent_decisions.is_empty()) + usize::from(!notifications.is_empty());

    let pending_decisions = pending_decision_ids(&state);

    Ok(RunReport {
        preview: false,
        plan: Some(dispatch.plan.unwrap_or(planned)),
        mode: inputs.mode,
        status: RunStatus::Evaluated,
        evaluated_at: inputs.now,
        state_path: inputs.state_path,
        counters,
        herdr: Some(herdr_counters),
        route: Some(inputs.route_decision),
        rate_limit_skipped,
        partial_errors,
        new_events,
        created_decisions,
        obsoleted_decisions,
        pending_decisions,
        sent_decisions: {
            notifications.extend(dispatch.sent_decisions);
            notifications
        },
        active_issue_sessions: inputs.herdr_snapshot.active_issue_sessions().to_vec(),
        observed_agents: inputs.herdr_snapshot.agents().to_vec(),
        blocked_threshold_secs: Some(inputs.blocked_config.threshold().as_secs()),
        webhook_delivery: dispatch.webhook_delivery,
        eligible_decisions: justified_pending
            .iter()
            .map(|record| record.id().clone())
            .collect(),
        delivery_skipped: dispatch.skipped,
        event_reasons,
        wakeup_deferral: dispatch.wakeup_deferral,
        budget_deferral: dispatch.budget_deferral,
    })
}

struct PreparedPass {
    blocked_state: BlockedTrackerState,
    new_events: Vec<EventId>,
    obsoleted_decisions: Vec<DecisionId>,
    created_decisions: Vec<DecisionId>,
    event_reasons: BTreeMap<EventId, String>,
    applied_controls: Vec<std::path::PathBuf>,
    planned: crate::plan::Plan,
}

fn prepare_pass(
    state: &mut MachineState,
    inputs: &PassInputs,
    adapters: &[&dyn AdapterSource],
    paths: &crate::store::StatePaths,
    policy: &crate::plan::PlanPolicy,
) -> Result<PreparedPass, RunError> {
    let mut blocked_state = blocked::load_blocked_state(paths)?
        .unwrap_or_else(|| BlockedTrackerState::empty(inputs.mode, inputs.now.clone()));

    state
        .set_updated_at(inputs.now.clone())
        .map_err(RunError::Store)?;

    let new_events = collect_new_events(state, &inputs.adapter_results)?;
    if inputs.mode == RunMode::Live {
        reconcile_sent_decisions(state, paths, &inputs.now)?;
    }
    let mut obsoleted_decisions = Vec::new();
    let evaluate::DecisionDerivation {
        decisions: mut candidates,
        reasons: mut event_reasons,
    } = inputs.derive_decisions(state, &new_events, &mut obsoleted_decisions)?;
    let blocked_decisions = blocked::evaluate_pass_and_apply_obsoletions(
        &mut blocked_state,
        state,
        &inputs.blocked_context(),
        &mut obsoleted_decisions,
    )?;
    candidates.extend(blocked_decisions);

    let mut created_decisions = queue_new_decisions(state, candidates, paths, &mut event_reasons)?;

    planning::reconcile_reservations(state, &inputs.herdr_snapshot, adapters);
    let applied_controls =
        crate::control::apply(state, paths, &inputs.now).map_err(RunError::Store)?;
    obsoleted_decisions.extend(planning::discard_ineligible_pending(
        state,
        &inputs.herdr_snapshot,
        policy,
        &inputs.now,
    )?);
    created_decisions.extend(inputs.enqueue(state, paths, policy)?);
    planning::refresh_ignored(state, &inputs.herdr_snapshot, paths)?;
    let planned = if crate::control::is_paused(paths).map_err(RunError::Store)? {
        let mut paused_state = state.clone();
        paused_state
            .planning_mut()
            .paused_repositories
            .extend(policy.repositories.keys().cloned());
        inputs.plan(&paused_state, policy)?
    } else {
        inputs.plan(state, policy)?
    };

    Ok(PreparedPass {
        blocked_state,
        new_events,
        obsoleted_decisions,
        created_decisions,
        event_reasons,
        applied_controls,
        planned,
    })
}

fn collect_new_events(
    state: &mut MachineState,
    results: &[AdapterResult],
) -> Result<Vec<EventId>, RunError> {
    let mut new_events = Vec::new();
    for result in results {
        new_events.extend(reconcile_into_state(state, result.adapter(), result)?);
    }
    let mut seen = BTreeSet::new();
    new_events.retain(|event| seen.insert(event.clone()));
    Ok(new_events)
}

fn pending_decision_ids(state: &MachineState) -> Vec<DecisionId> {
    state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .map(|decision| decision.id().clone())
        .collect()
}

fn queue_new_decisions(
    state: &mut MachineState,
    candidates: Vec<DecisionRecord>,
    paths: &crate::store::StatePaths,
    event_reasons: &mut BTreeMap<EventId, String>,
) -> Result<Vec<DecisionId>, RunError> {
    let mut created_decisions = Vec::new();
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    for candidate in candidates {
        if candidate
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
        {
            for event in candidate.event_ids() {
                event_reasons.insert(event.clone(), "Work item ignored by operator".to_owned());
            }
            continue;
        }
        if state.find_decision(candidate.id()).is_none() {
            let id = candidate.id().clone();
            state
                .insert_pending_decision(candidate)
                .map_err(RunError::Store)?;
            created_decisions.push(id);
        }
    }

    Ok(created_decisions)
}

#[derive(Clone, Copy)]
struct DispatchSources<'a> {
    herdr: &'a dyn HerdrSource,
    adapters: &'a [&'a dyn AdapterSource],
    codexbar: &'a dyn CodexbarRunner,
}

struct DispatchResult {
    plan: Option<crate::plan::Plan>,
    skipped: bool,
    webhook_delivery: Option<crate::webhook::WebhookDelivery>,
    sent_decisions: Vec<DecisionId>,
    wakeup_deferral: Option<WakeupDeferral>,
    budget_deferral: Option<BudgetDeferral>,
}

fn dispatch_wakeups_if_allowed(
    lock: &crate::store::RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    justified_pending: &[DecisionRecord],
    sources: DispatchSources<'_>,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<DispatchResult, RunError> {
    if let Some(result) = delivery_gate(
        state,
        inputs,
        !justified_pending.is_empty(),
        sources.codexbar,
        lock.paths(),
        options,
    )? {
        return Ok(result);
    }
    let mut result = DispatchResult {
        plan: None,
        skipped: false,
        webhook_delivery: None,
        sent_decisions: Vec::new(),
        wakeup_deferral: None,
        budget_deferral: None,
    };
    let (planned, route) =
        verify_dispatch(state, sources, options.planning, &inputs.now, lock.paths())?;
    if crate::control::is_paused(lock.paths()).map_err(RunError::Store)? {
        return Ok(result);
    }
    result.plan = Some(planned.clone());
    let selected: Vec<_> = planned
        .selected()
        .filter(|candidate| {
            justified_pending
                .iter()
                .any(|decision| decision.id().as_str() == candidate.id)
        })
        .take(dispatcher.batch_limit())
        .cloned()
        .collect();
    let decisions: Vec<_> = selected
        .iter()
        .filter_map(|candidate| {
            justified_pending
                .iter()
                .find(|decision| decision.id().as_str() == candidate.id)
                .cloned()
        })
        .collect();
    if decisions.is_empty() {
        return Ok(result);
    }
    let previous_reservations = state.planning().reservations.clone();
    planning::reserve(state, &selected, &inputs.now);
    lock.save_state(state).map_err(RunError::Store)?;
    let batch = WakeupBatch {
        evaluated_at: inputs.now.clone(),
        route,
        decisions: decisions.clone(),
    };
    let (outcome, receipt) = match inputs.mode {
        RunMode::Live => {
            match dispatcher.dispatch_planned(lock, state, &batch, &selected, options.planning) {
                Ok(delivery) => delivery,
                Err(error) => {
                    if matches!(
                        error,
                        RunError::WebhookRejected {
                            status_code: 300..=599
                        }
                    ) {
                        state.planning_mut().reservations = previous_reservations;
                        lock.save_state(state).map_err(RunError::Store)?;
                    }
                    return Err(error);
                }
            }
        }
        RunMode::DryRun => (WakeupOutcome::Sent, None),
    };
    result.webhook_delivery = receipt;
    finalize_delivery(
        lock,
        state,
        &selected,
        &decisions,
        &inputs.now,
        outcome,
        previous_reservations,
        &mut result,
    )?;
    Ok(result)
}

fn delivery_gate(
    state: &MachineState,
    inputs: &PassInputs,
    has_pending: bool,
    codexbar: &dyn CodexbarRunner,
    paths: &crate::store::StatePaths,
    options: RunPassOptions<'_>,
) -> Result<Option<DispatchResult>, RunError> {
    let mut result = DispatchResult {
        plan: None,
        skipped: false,
        webhook_delivery: None,
        sent_decisions: Vec::new(),
        wakeup_deferral: None,
        budget_deferral: None,
    };
    if !has_pending || inputs.route_decision.agent == Agent::None {
        return Ok(Some(result));
    }
    if crate::control::is_paused(paths).map_err(RunError::Store)? {
        return Ok(Some(result));
    }

    match debounce::evaluate_state_wakeup_gate(state, &inputs.now, options.policy)? {
        WakeupGate::Allow { .. } => {}
        WakeupGate::Defer(deferral) => {
            result.wakeup_deferral = Some(deferral);
            return Ok(Some(result));
        }
    }

    if let Some(budget_policy) = options.budget_policy {
        match evaluate_state_budget_gate(state, &inputs.now, codexbar, budget_policy)
            .map_err(RunError::Budget)?
        {
            BudgetGate::Allow { .. } => {}
            BudgetGate::Block(deferral) => {
                result.budget_deferral = Some(deferral);
                return Ok(Some(result));
            }
        }
    }

    Ok(None)
}

fn reconcile_sent_decisions(
    state: &mut MachineState,
    paths: &crate::store::StatePaths,
    now: &Timestamp,
) -> Result<(), RunError> {
    crate::webhook::reconcile_unacknowledged_sent(
        state,
        paths,
        now,
        crate::webhook::DEFAULT_SENT_ACK_TIMEOUT,
    )
    .map(|_| ())
    .map_err(|err| RunError::WakeupDispatch {
        message: err.to_string(),
    })
}

fn reconcile_into_state(
    state: &mut MachineState,
    expected_adapter: AdapterId,
    adapter_result: &AdapterResult,
) -> Result<Vec<EventId>, RunError> {
    if let Some(prev_adapter) = state.adapter(expected_adapter) {
        let previous_snapshot = DigestSnapshot {
            pull_requests: prev_adapter.pull_requests().to_vec(),
            tickets: prev_adapter.tickets().to_vec(),
            api_consumption: Some(prev_adapter.api_consumption().clone()),
        };
        let reconciled = reconcile_snapshot(&previous_snapshot, adapter_result);
        let stored_adapter = build_reconciled_adapter(
            adapter_result,
            reconciled.snapshot.pull_requests,
            reconciled.snapshot.tickets,
        )?;
        state.upsert_adapter(stored_adapter);
        Ok(reconciled.new_events)
    } else {
        let stored_adapter = build_reconciled_adapter(
            adapter_result,
            adapter_result.pull_requests().to_vec(),
            adapter_result.tickets().to_vec(),
        )?;
        state.upsert_adapter(stored_adapter);
        Ok(Vec::new())
    }
}

fn build_reconciled_adapter(
    source: &AdapterResult,
    pull_requests: Vec<PullRequest>,
    tickets: Vec<Ticket>,
) -> Result<AdapterResult, RunError> {
    AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: source.adapter(),
        collected_at: source.collected_at().clone(),
        api_consumption: source.api_consumption().clone(),
        pull_requests,
        tickets,
        partial_errors: Vec::new(),
    })
    .map_err(RunError::Validation)
}

fn should_reevaluate_decision(status: DecisionStatus, mode: RunMode) -> bool {
    status == DecisionStatus::Pending || (mode == RunMode::DryRun && status == DecisionStatus::Sent)
}

fn obsolete_unjustified_decisions(
    state: &mut MachineState,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let to_obsolete: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter(|d| should_reevaluate_decision(d.status(), state.mode()))
        .filter_map(|decision| {
            match evaluate_pending_decision(decision, refreshed_adapter, degraded, state.adapters())
            {
                ReevaluationOutcome::Obsolete { reason } => Some((decision.id().clone(), reason)),
                ReevaluationOutcome::Justified | ReevaluationOutcome::DeferredDegraded => None,
            }
        })
        .collect();

    let mut obsoleted_ids = Vec::with_capacity(to_obsolete.len());
    for (id, reason_raw) in to_obsolete {
        let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
        state
            .mark_decision_obsolete(&id, now.clone(), reason)
            .map_err(RunError::Store)?;
        obsoleted_ids.push(id);
    }
    Ok(obsoleted_ids)
}

fn classify_pending_decisions(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> (Vec<DecisionRecord>, usize) {
    let mut justified = Vec::new();
    let mut deferred: usize = 0;

    for decision in state
        .decisions()
        .iter()
        .filter(|d| d.status() == DecisionStatus::Pending)
    {
        match refreshed
            .iter()
            .map(|(adapter, degraded)| {
                evaluate_pending_decision(decision, *adapter, degraded, state.adapters())
            })
            .find(|outcome| *outcome != ReevaluationOutcome::DeferredDegraded)
            .unwrap_or(ReevaluationOutcome::DeferredDegraded)
        {
            ReevaluationOutcome::Justified => {
                if personal::may_dispatch(decision, state) {
                    justified.push(decision.clone());
                }
            }
            ReevaluationOutcome::DeferredDegraded => deferred = deferred.saturating_add(1),
            ReevaluationOutcome::Obsolete { .. } => {}
        }
    }

    (justified, deferred)
}

fn verify_dispatch(
    state: &MachineState,
    sources: DispatchSources<'_>,
    policy: &crate::plan::PlanPolicy,
    now: &Timestamp,
    paths: &crate::store::StatePaths,
) -> Result<(crate::plan::Plan, RouteDecision), RunError> {
    let fresh_herdr = sources.herdr.read_snapshot().map_err(RunError::Herdr)?;
    let mut verified = state.clone();
    let mut refreshed = BTreeMap::new();
    for source in sources.adapters {
        let result =
            source.collect_with_previous(state.adapter(source.adapter_id()), now.clone())?;
        if result.adapter() != source.adapter_id() {
            return Err(RunError::AdapterMismatch {
                expected: source.adapter_id(),
                found: result.adapter(),
            });
        }
        refreshed.insert(
            result.adapter(),
            DegradedScopes::from_adapter_result(&result),
        );
        reconcile_into_state(&mut verified, result.adapter(), &result)?;
    }
    planning::refresh_ignored(&mut verified, &fresh_herdr, paths)?;
    let route = route_with_runner(sources.codexbar);
    let planned = planning::evaluate(&verified, &fresh_herdr, &route, &refreshed, policy, now)?;
    Ok((planned, route))
}

#[expect(
    clippy::too_many_arguments,
    reason = "delivery finalization joins the reserved batch and its durable outcome"
)]
fn finalize_delivery(
    lock: &crate::store::RunLock,
    state: &mut MachineState,
    selected: &[crate::plan::Candidate],
    decisions: &[DecisionRecord],
    now: &Timestamp,
    outcome: WakeupOutcome,
    previous_reservations: BTreeMap<String, crate::plan::Reservation>,
    result: &mut DispatchResult,
) -> Result<(), RunError> {
    match outcome {
        WakeupOutcome::Sent => {
            for decision in decisions {
                state
                    .mark_decision_sent(decision.id(), now.clone())
                    .map_err(RunError::Store)?;
                result.sent_decisions.push(decision.id().clone());
            }
            for candidate in selected {
                if let Some(reservation) = state
                    .planning_mut()
                    .reservations
                    .get_mut(&candidate.work_id)
                {
                    reservation.delivery = crate::plan::ReservationDelivery::Dispatched;
                }
            }
            state.planning_mut().wakeups = extract_wakeup_timestamps(state)?;
            lock.save_state(state).map_err(RunError::Store)?;
        }
        WakeupOutcome::Skipped => {
            result.skipped = true;
            state.planning_mut().reservations = previous_reservations;
            lock.save_state(state).map_err(RunError::Store)?;
        }
    }
    Ok(())
}

fn publish_incidents(
    lock: &crate::store::RunLock,
    state: &mut MachineState,
    options: RunPassOptions<'_>,
) -> Result<(), RunError> {
    if let Some(config) = options.incidents.filter(|_| lock.mode() == RunMode::Live) {
        crate::incidents::publish_checkpoint(
            lock,
            state,
            config,
            options.planning,
            &crate::incidents::GithubIssues {
                commands: &dispatch::SystemDispatchCommand {
                    timeout: std::time::Duration::from_secs(20),
                },
            },
        )
        .map_err(|message| RunError::SourceConfig { message })?;
    }
    Ok(())
}

fn record_incidents(
    lock: &crate::store::RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    options: RunPassOptions<'_>,
    planned: &crate::plan::Plan,
) -> Result<(), RunError> {
    crate::incidents::collect(state, &inputs.herdr_snapshot, &inputs.now, planned)
        .map_err(|message| RunError::SourceConfig { message })?;
    lock.save_state(state).map_err(RunError::Store)?;
    publish_incidents(lock, state, options)
}
