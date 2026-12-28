use super::{
    AdapterSource, BlockedConfig, BlockedScope, HerdrSource, RunError, RunPassOptions, RunReport,
    WakeupDispatcher, execute_run_pass_with_self_update_runner,
};
use crate::{plan::PlanPolicy, worktree_overlaps::WorktreeOverlapConfig};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::{budget::BudgetPolicy, wakeup::WakeupPolicy};
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_store::{
    loop_detection::LoopDetectionConfig, outcome_metrics::OutcomeMetricsConfig,
    session_events::SessionEventConfig, store::StateStore,
};

/// Executes one locked supervisor pass with explicit options, persisting observations and state.
///
/// # Errors
/// Returns [`RunError`] on lock/store I/O errors, collection, planning, validation, or delivery
/// failures.
pub fn execute_run_pass(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    options: RunPassOptions<'_>,
) -> Result<RunReport, RunError> {
    execute_run_pass_with_self_update_runner(
        store, now, herdr, adapters, codexbar, dispatcher, None, options,
    )
    .result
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
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &policy,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            planning: &PlanPolicy::default(),
            session_events: SessionEventConfig::default(),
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
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy,
            blocked_config: BlockedConfig::default(),
            blocked_scope: None,
            budget_policy: None,
            planning: &PlanPolicy::default(),
            session_events: SessionEventConfig::default(),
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
            self_update: None,
            worktree_overlaps: None,
            loop_detection: None,
            outcome_metrics: None,
            policy: &policy,
            blocked_config,
            blocked_scope: None,
            budget_policy: None,
            planning: &PlanPolicy::default(),
            session_events: SessionEventConfig::default(),
        },
    )
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunPolicies {
    pub planning: PlanPolicy,
    pub wakeup: WakeupPolicy,
    pub budget: BudgetPolicy,
    pub blocked: BlockedConfig,
    pub blocked_scope: BlockedScope,
    pub worktree_overlaps: Option<WorktreeOverlapConfig>,
    pub loop_detection: Option<LoopDetectionConfig>,
    pub outcome_metrics: Option<OutcomeMetricsConfig>,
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
            self_update: None,
            worktree_overlaps: policies.worktree_overlaps.as_ref(),
            loop_detection: policies.loop_detection,
            outcome_metrics: policies.outcome_metrics,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: Some(&policies.budget),
            planning: &policies.planning,
            session_events: SessionEventConfig::default(),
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
            self_update: None,
            worktree_overlaps: policies.worktree_overlaps.as_ref(),
            loop_detection: policies.loop_detection,
            outcome_metrics: policies.outcome_metrics,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: Some(&policies.budget),
            planning: &policies.planning,
            session_events: SessionEventConfig::default(),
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
            self_update: None,
            worktree_overlaps: policies.worktree_overlaps.as_ref(),
            loop_detection: policies.loop_detection,
            outcome_metrics: policies.outcome_metrics,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: None,
            planning: &policies.planning,
            session_events: SessionEventConfig::default(),
        },
    )
}
