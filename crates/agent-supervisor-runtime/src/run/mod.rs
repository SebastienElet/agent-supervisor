mod model;
pub use model::{
    BlockedWebhookDelivery, RunCounters, RunError, RunPassOutcome, RunReport, RunStatus,
    locked_busy_report,
};
mod api;
pub use api::{
    RunPolicies, execute_run_pass, run_pass, run_pass_with_planning, run_pass_with_sources,
};
mod human;
pub(crate) use human::{REVIEW_REQUESTED, redact_question, review_withdrawal_verified, same_actor};
mod inputs;
use inputs::collect_inputs;
mod pass;
pub use pass::{execute_run_pass_with_lifecycle, execute_run_pass_with_self_update_runner};
mod reconcile;
use reconcile::{
    build_derived_decision, classify_pending_decisions, has_linear_ticket_event,
    hashed_decision_id, mark_decisions_obsolete, obsolete_unjustified_decisions,
    pending_decision_ids, prepare_pass, queue_new_decisions, should_reevaluate_decision,
};
mod delivery;
use delivery::{delivery_gate, verify_dispatch};

mod blocked;
mod debounce;
pub mod dispatch;
mod evaluate;
mod personal;
mod planning;
mod ports;
mod pr_links;
mod preview;
mod provider_circuits;
pub mod sources;
pub use preview::preview_pass;

use std::collections::BTreeMap;

use agent_supervisor_domain::{AdapterId, AdapterResult, EventId, Timestamp};
use agent_supervisor_planning::{
    budget::{BudgetDeferral, BudgetPolicy},
    wakeup::{WakeupDeferral, WakeupPolicy},
};
use agent_supervisor_process::{
    herdr::{ActiveWorktree, HerdrSnapshot},
    route::{CodexbarRunner, RouteDecision},
};
use agent_supervisor_store::store::{DecisionId, RunMode};
use agent_supervisor_webhook::WebhookDelivery;

pub use blocked::{
    BlockedConfig, BlockedEvaluation, BlockedScope, BlockedTracker, BlockedTrackerState,
    BlockedTrackerStateInput, CiProgress, DEFAULT_BLOCKED_THRESHOLD,
    DEFAULT_BLOCKED_THRESHOLD_SECS, HerdrProgress, KIND_DECLARED_BLOCKED, PrProgress,
    ProgressSnapshot, ReviewProgress, TrackedWork, WorkKey, WorkObservation, read_blocked_state,
};
pub(crate) use blocked::{parse_work_repository, resolve_agent_repository};
pub use debounce::{
    DEFAULT_POLL_INTERVAL, DEFAULT_POLL_INTERVAL_SECS, evaluate_state_wakeup_gate,
    evaluate_wakeup_gate, extract_wakeup_timestamps, is_within_weekday_window,
};
pub(crate) use evaluate::KIND_CI_INTERVENTION;
pub use evaluate::{
    DegradedScopes, KIND_CI_FAILURE, KIND_CI_PASSED, KIND_FINISHED_WITHOUT_PR,
    KIND_POST_MERGE_VALIDATION, KIND_PR_APPROVED, KIND_PR_COMMENT, KIND_PR_TASK,
    KIND_REVIEW_CHANGES_REQUESTED, KIND_TICKET_COMMENT, KIND_TICKET_UPDATE, ReevaluationOutcome,
    evaluate_pending_decision, evaluate_pending_decision_with_herdr,
};
pub(crate) use personal::{
    has_active_session, is_personal, may_dispatch, retire_absorbed_ticket_decisions,
};
pub(crate) use planning::{
    collect_ignored_tickets, finished_without_pr_matches_current_tickets,
    record_state_handled_guards, source_reference_ticket_key, status_str_handled_guard,
};

pub(crate) fn planning_work_id_for_decision(
    decision: &agent_supervisor_store::store::DecisionRecord,
    state: &agent_supervisor_store::store::MachineState,
    herdr: &HerdrSnapshot,
) -> Option<String> {
    planning::decision_work_id(decision, state, herdr)
}
pub use ports::{
    AdapterSource, BitbucketAdapterSource, CiInterventionAction, CleanupMergedPullRequest,
    DisabledWakeupDispatcher, FinishedWithoutPrAction, GithubAdapterSource, HerdrSource,
    LinearAdapterSource, WakeupBatch, WakeupDispatcher, WakeupOutcome,
};

#[derive(Clone, Copy)]
pub struct RunPassOptions<'a> {
    pub planning: &'a crate::plan::PlanPolicy,
    pub cleanup: Option<&'a crate::cleanup::CleanupConfig>,
    pub self_update: Option<&'a crate::self_update::SelfUpdateRunConfig>,
    pub policy: &'a WakeupPolicy,
    pub blocked_config: BlockedConfig,
    pub blocked_scope: Option<&'a BlockedScope>,
    pub budget_policy: Option<&'a BudgetPolicy>,
}

struct PreparedPass {
    blocked_state: BlockedTrackerState,
    new_events: Vec<EventId>,
    obsoleted_decisions: Vec<DecisionId>,
    created_decisions: Vec<DecisionId>,
    event_reasons: BTreeMap<EventId, String>,
    applied_controls: Vec<DecisionId>,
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
    webhook_deliveries: Vec<WebhookDelivery>,
    blocked_webhooks: Vec<BlockedWebhookDelivery>,
    partial_errors: Vec<agent_supervisor_domain::PartialError>,
    sent_decisions: Vec<DecisionId>,
    obsoleted_decisions: Vec<DecisionId>,
    wakeups: usize,
    wakeup_deferral: Option<WakeupDeferral>,
    budget_deferral: Option<BudgetDeferral>,
}

struct PassInputs {
    mode: RunMode,
    now: Timestamp,
    state_path: String,
    herdr_snapshot: HerdrSnapshot,
    active_worktrees: Vec<ActiveWorktree>,
    adapter_results: Vec<AdapterResult>,
    github_scope: Option<crate::lifecycle::GithubAdapterScope>,
    degraded: BTreeMap<AdapterId, DegradedScopes>,
    route_decision: RouteDecision,
    blocked_config: BlockedConfig,
    blocked_scope: BlockedScope,
}
