use agent_supervisor_collect::{
    bitbucket::BitbucketError, github::DigestError, linear::LinearError,
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, PartialError, RepositoryId, TicketKey, Timestamp,
    ValidationError,
};
use agent_supervisor_planning::{
    budget::{BudgetDeferral, BudgetError},
    wakeup::WakeupDeferral,
};
use agent_supervisor_process::{
    herdr::{AgentSnapshot, HerdrError, HerdrId, SnapshotCounters},
    route::RouteDecision,
};
use agent_supervisor_store::{
    outcome_metrics::AutonomousOutcomeMetrics,
    store::{DecisionId, RunMode, StoreError},
};
use agent_supervisor_webhook::WebhookDelivery;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use crate::{
    loop_detection::LoopDetectionReport, plan::Plan, worktree_overlaps::WorktreeOverlapReport,
};

#[derive(Debug)]
pub enum RunError {
    InvalidConfig {
        reason: &'static str,
    },
    Herdr(HerdrError),
    Digest(DigestError),
    Linear(LinearError),
    Bitbucket(BitbucketError),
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
    WebhookOriginUnresolved {
        decision_id: DecisionId,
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

impl RunError {
    #[must_use]
    pub(crate) const fn is_wakeup_failure(&self) -> bool {
        matches!(
            self,
            Self::WakeupDispatch { .. }
                | Self::WebhookOriginUnresolved { .. }
                | Self::WebhookRejected { .. }
        )
    }
}

#[derive(Debug)]
pub struct RunPassOutcome {
    pub result: Result<RunReport, RunError>,
    pub self_update: Option<crate::self_update::SelfUpdateReport>,
}

impl From<agent_supervisor_planning::PlanningError> for RunError {
    fn from(error: agent_supervisor_planning::PlanningError) -> Self {
        use agent_supervisor_planning::PlanningError;
        match error {
            PlanningError::InvalidConfig { reason } => Self::InvalidConfig { reason },
            PlanningError::ClockRegression { previous, current } => {
                Self::ClockRegression { previous, current }
            }
            PlanningError::Validation(error) => Self::Validation(error),
        }
    }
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
            Self::WebhookOriginUnresolved {
                decision_id,
                message,
            } => write!(
                f,
                "webhook routing blocked for decision `{decision_id}`: {message}"
            ),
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
            | Self::WebhookOriginUnresolved { .. }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedWebhookDelivery {
    pub decision_id: DecisionId,
    pub reason: String,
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
    pub plan: Option<Plan>,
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
    pub active_issue_sessions: Vec<TicketKey>,
    #[serde(skip)]
    pub(crate) observed_agents: Vec<AgentSnapshot>,
    #[serde(skip)]
    pub(crate) observed_adapters: Vec<AdapterResult>,
    #[serde(skip)]
    pub(crate) blocked_threshold_secs: Option<u64>,
    #[serde(skip)]
    pub(crate) scoped_repositories: Option<BTreeSet<RepositoryId>>,
    #[serde(skip)]
    pub(crate) scoped_terminals: BTreeSet<HerdrId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhook_deliveries: Vec<WebhookDelivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_webhooks: Vec<BlockedWebhookDelivery>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update: Option<crate::self_update::SelfUpdateReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_events: Option<super::SessionEventsPassReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_overlaps: Option<WorktreeOverlapReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_warnings: Option<LoopDetectionReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_metrics: Option<AutonomousOutcomeMetrics>,
}

#[must_use]
pub const fn locked_busy_report(mode: RunMode, now: Timestamp, state_path: String) -> RunReport {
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
        observed_adapters: Vec::new(),
        blocked_threshold_secs: None,
        scoped_repositories: None,
        scoped_terminals: BTreeSet::new(),
        webhook_deliveries: Vec::new(),
        blocked_webhooks: Vec::new(),
        eligible_decisions: Vec::new(),
        delivery_skipped: false,
        event_reasons: BTreeMap::new(),
        wakeup_deferral: None,
        budget_deferral: None,
        self_update: None,
        session_events: None,
        worktree_overlaps: None,
        loop_warnings: None,
        outcome_metrics: None,
    }
}
