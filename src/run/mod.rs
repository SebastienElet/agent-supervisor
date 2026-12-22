mod model;
pub use model::{RunCounters, RunError, RunReport, RunStatus};
mod api;
pub use api::{
    RunPolicies, run_pass, run_pass_with_blocked_config, run_pass_with_budget,
    run_pass_with_planning, run_pass_with_policy, run_pass_with_sources,
};
mod inputs;
use inputs::collect_inputs;
mod pass;
use pass::{execute_run_pass, locked_busy_report};
mod reconcile;
use reconcile::{
    classify_pending_decisions, obsolete_unjustified_decisions, pending_decision_ids, prepare_pass,
    queue_new_decisions, should_reevaluate_decision,
};
mod delivery;
use delivery::{delivery_gate, dispatch_deliveries, verify_dispatch};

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

use std::collections::BTreeMap;

use crate::{
    budget::{BudgetDeferral, BudgetPolicy},
    herdr::HerdrSnapshot,
    route::{CodexbarRunner, RouteDecision},
    state::{AdapterId, AdapterResult, EventId, Timestamp},
    store::{DecisionId, RunMode},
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

#[derive(Clone, Copy)]
struct RunPassOptions<'a> {
    planning: &'a crate::plan::PlanPolicy,
    cleanup: Option<&'a crate::cleanup::CleanupConfig>,
    incidents: Option<&'a crate::incidents::PublicationConfig>,
    policy: &'a WakeupPolicy,
    blocked_config: BlockedConfig,
    budget_policy: Option<&'a BudgetPolicy>,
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

#[derive(Clone, Copy)]
struct DispatchSources<'a> {
    herdr: &'a dyn HerdrSource,
    adapters: &'a [&'a dyn AdapterSource],
    codexbar: &'a dyn CodexbarRunner,
}

#[derive(Default)]
struct DispatchResult {
    plan: Option<crate::plan::Plan>,
    herdr: Option<HerdrSnapshot>,
    adapters: Option<Vec<AdapterResult>>,
    skipped: bool,
    webhook_delivery: Option<crate::webhook::WebhookDelivery>,
    sent_decisions: Vec<DecisionId>,
    wakeups: usize,
    wakeup_deferral: Option<WakeupDeferral>,
    budget_deferral: Option<BudgetDeferral>,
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
