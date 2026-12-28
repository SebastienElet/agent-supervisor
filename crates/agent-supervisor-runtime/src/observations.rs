use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

use serde::{Deserialize, Serialize};

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_domain::{
    AdapterResult, EventId, PartialError, PullRequestState, RepositoryId, TicketKey, Timestamp,
};
use agent_supervisor_process::{
    herdr::{AgentSnapshot, HerdrId},
    route::Agent,
};
use agent_supervisor_store::{
    cleanup::CleanupRecord,
    store::{
        DecisionId, MachineState, RunLock, StatePaths, StateStore, StoreError, load_observations,
    },
};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    loop_detection::LoopDetectionReport,
    plan::Plan,
    projection::{QueueRow, Source, decision_rows, queue_rows, sources},
    run::{BlockedWebhookDelivery, RunCounters, RunError, RunReport, RunStatus},
    self_update::SelfUpdateReport,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateObservation {
    pub at: Timestamp,
    #[serde(flatten)]
    pub report: SelfUpdateReport,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SupervisorFailureStreak {
    count: u32,
    attempted: bool,
}

impl SupervisorFailureStreak {
    fn record(&mut self, failed: bool) -> bool {
        if !failed {
            *self = Self::default();
            return false;
        }
        self.count = self.count.saturating_add(1);
        if self.count < 3 || self.attempted {
            return false;
        }
        self.attempted = true;
        true
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Observations {
    #[serde(default)]
    pub supervisor_failures: SupervisorFailureStreak,
    #[serde(default)]
    pub reviewed_pull_requests: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub reviewed_then_merged: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub plan: Option<Plan>,
    pub passes: Vec<PassObservation>,
    pub state_updated_at: Option<Timestamp>,
    pub queue: Vec<QueueRow>,
    pub sources: BTreeMap<String, Vec<Source>>,
    #[serde(default)]
    pub active_issue_sessions: Vec<TicketKey>,
    #[serde(default)]
    pub agents: Vec<AgentSnapshot>,
    #[serde(default)]
    pub adapters: Vec<AdapterResult>,
    #[serde(default)]
    pub blocked_threshold_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_repositories: Option<BTreeSet<RepositoryId>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub scoped_terminals: BTreeSet<HerdrId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_self_update: Option<SelfUpdateObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_warnings: Option<LoopDetectionReport>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PassObservation {
    pub at: Timestamp,
    pub outcome: String,
    pub errors: Vec<String>,
    pub failed_wakeup: bool,
    pub counters: Option<RunCounters>,
    pub deferred_by: Option<String>,
    #[serde(default)]
    pub events: Vec<EventId>,
    #[serde(default)]
    pub sent_decisions: Vec<DecisionId>,
    #[serde(default)]
    pub recommended_agent: Option<Agent>,
    #[serde(default)]
    pub webhook_delivery: Option<WebhookDelivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhook_deliveries: Vec<WebhookDelivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_webhooks: Vec<BlockedWebhookDelivery>,
    #[serde(default)]
    pub webhook_rejected_status: Option<u16>,
    #[serde(default)]
    pub eligible_decisions: Vec<DecisionId>,
    #[serde(default)]
    pub delivery_skipped: bool,
    #[serde(default)]
    pub event_reasons: BTreeMap<EventId, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_update: Option<SelfUpdateReport>,
}

impl PassObservation {
    #[must_use]
    pub fn deliveries(&self) -> Vec<&WebhookDelivery> {
        if self.webhook_deliveries.is_empty() {
            self.webhook_delivery.iter().collect()
        } else {
            self.webhook_deliveries.iter().collect()
        }
    }
}

impl Observations {
    /// Loads persisted pass observations from `observations.json`, returning defaults when absent.
    ///
    /// # Errors
    /// Returns an I/O or JSON error when the file exists but cannot be read or parsed.
    pub fn load(paths: &StatePaths) -> Result<Self, io::Error> {
        match load_observations(paths) {
            Ok(Some(observations)) => Ok(observations),
            Ok(None) => Ok(Self::default()),
            Err(StoreError::Io { source, .. }) => Err(source),
            Err(StoreError::InvalidJson { source, .. }) => Err(io::Error::other(source)),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

/// Persists durable pass observations and derived queue/source projections under the active run lock.
///
/// # Errors
/// Returns an error on observation load, state load, projection, or atomic save failure.
pub fn record_pass(
    lock: &RunLock,
    store: &StateStore,
    now: &Timestamp,
    result: &Result<RunReport, RunError>,
    dispatcher: &dyn crate::run::WakeupDispatcher,
) -> Result<(), Box<dyn std::error::Error>> {
    let self_update = result
        .as_ref()
        .ok()
        .and_then(|report| report.self_update.as_ref());
    record_pass_with_self_update(lock, store, now, result, self_update, false, dispatcher)
}

pub(crate) fn record_pass_with_self_update(
    lock: &RunLock,
    store: &StateStore,
    now: &Timestamp,
    result: &Result<RunReport, RunError>,
    self_update: Option<&SelfUpdateReport>,
    preserve_last_self_update: bool,
    dispatcher: &dyn crate::run::WakeupDispatcher,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut observations = Observations::load(store.paths())?;
    observations
        .passes
        .push(build_pass_observation(now, result, self_update));
    match result {
        Ok(report) => {
            apply_report_observations(&mut observations, report, now, preserve_last_self_update);
        }
        Err(_) => {
            if let Some(update) = self_update {
                observations.last_self_update = Some(SelfUpdateObservation {
                    at: now.clone(),
                    report: update.clone(),
                });
            }
        }
    }
    if observations.passes.len() > 20 {
        observations.passes.remove(0);
    }
    if lock.mode() == agent_supervisor_store::store::RunMode::Live
        && !matches!(result, Ok(report) if report.status == RunStatus::Paused)
    {
        let failed = result.is_err();
        let alert = observations.supervisor_failures.record(failed);
        if failed {
            lock.save_observations(&observations)?;
        }
        if alert {
            let receipt = dispatcher.dispatch_supervisor_failure(now)?;
            if let Some(pass) = observations.passes.last_mut()
                && let Some(receipt) = receipt
            {
                pass.webhook_deliveries.push(receipt);
            }
            lock.save_observations(&observations)?;
        }
    }
    if let Some(mut state) = store.load_state()? {
        if !observations.adapters.is_empty() {
            state.set_live_adapters(&observations.adapters);
        }
        record_merges(&mut observations, &state);
        for decision in state.decisions().iter().chain(state.history()) {
            let source = sources(decision, &state);
            if source.iter().all(|source| source.url.is_some())
                || !observations.sources.contains_key(decision.id().as_str())
            {
                observations
                    .sources
                    .insert(decision.id().to_string(), source);
            }
        }
        observations.queue = queue_rows(&state, &decision_rows(&state, store, now, &observations)?);
        observations.state_updated_at = Some(state.updated_at().clone());
    }
    lock.save_observations(&observations)?;
    Ok(())
}

fn build_pass_observation(
    now: &Timestamp,
    result: &Result<RunReport, RunError>,
    self_update: Option<&SelfUpdateReport>,
) -> PassObservation {
    match result {
        Ok(report) => PassObservation {
            at: now.clone(),
            outcome: report.status.to_string(),
            errors: report
                .partial_errors
                .iter()
                .map(partial_error_code)
                .collect(),
            failed_wakeup: false,
            counters: Some(report.counters),
            events: report.new_events.clone(),
            sent_decisions: report.sent_decisions.clone(),
            recommended_agent: report.route.as_ref().map(|route| route.agent),
            webhook_delivery: report.webhook_deliveries.first().cloned(),
            webhook_deliveries: report.webhook_deliveries.clone(),
            blocked_webhooks: report.blocked_webhooks.clone(),
            webhook_rejected_status: None,
            eligible_decisions: report.eligible_decisions.clone(),
            delivery_skipped: report.delivery_skipped,
            event_reasons: report.event_reasons.clone(),
            self_update: report.self_update.clone(),
            deferred_by: report
                .wakeup_deferral
                .as_ref()
                .map(|deferral| deferral.reason.to_string())
                .or_else(|| {
                    report
                        .budget_deferral
                        .as_ref()
                        .map(|deferral| deferral.reason.to_string())
                }),
        },
        Err(error) => PassObservation {
            at: now.clone(),
            outcome: "failed".to_owned(),
            errors: vec![error_code(error)],
            failed_wakeup: error.is_wakeup_failure(),
            counters: None,
            deferred_by: None,
            events: Vec::new(),
            sent_decisions: Vec::new(),
            recommended_agent: None,
            webhook_delivery: None,
            webhook_deliveries: Vec::new(),
            blocked_webhooks: Vec::new(),
            eligible_decisions: Vec::new(),
            delivery_skipped: false,
            event_reasons: BTreeMap::new(),
            self_update: self_update.cloned(),
            webhook_rejected_status: if let RunError::WebhookRejected { status_code } = error {
                Some(*status_code)
            } else {
                None
            },
        },
    }
}

fn apply_report_observations(
    observations: &mut Observations,
    report: &RunReport,
    now: &Timestamp,
    preserve_last_self_update: bool,
) {
    if report.plan.is_some() {
        observations.plan.clone_from(&report.plan);
    }
    if report.blocked_threshold_secs.is_some() {
        observations.agents.clone_from(&report.observed_agents);
        observations.adapters.clone_from(&report.observed_adapters);
        observations.blocked_threshold_secs = report.blocked_threshold_secs;
        observations
            .scoped_repositories
            .clone_from(&report.scoped_repositories);
        observations
            .scoped_terminals
            .clone_from(&report.scoped_terminals);
    }
    observations
        .active_issue_sessions
        .clone_from(&report.active_issue_sessions);
    if report.self_update.is_some() || !preserve_last_self_update {
        observations.last_self_update =
            report
                .self_update
                .as_ref()
                .map(|update| SelfUpdateObservation {
                    at: now.clone(),
                    report: update.clone(),
                });
    }
    if matches!(
        report.status,
        RunStatus::BaselineInitialized | RunStatus::Evaluated
    ) {
        observations.loop_warnings.clone_from(&report.loop_warnings);
    }
}

#[must_use]
pub fn partial_error_code(error: &PartialError) -> String {
    error
        .code()
        .map_or_else(|| "partial_adapter_error".to_owned(), ToString::to_string)
}

fn error_code(error: &RunError) -> String {
    match error {
        RunError::Digest(DigestError::HttpStatus { status, .. }) => format!("http_{status}"),
        RunError::Digest(DigestError::Timeout { .. }) => "network_timeout".to_owned(),
        RunError::Digest(_) => "github_adapter_failed".to_owned(),
        RunError::Linear(_) => "linear_adapter_failed".to_owned(),
        RunError::Bitbucket(_) => "bitbucket_adapter_failed".to_owned(),
        RunError::Herdr(_) => "session_snapshot_failed".to_owned(),
        RunError::WakeupDispatch { .. } => "wakeup_delivery_failed".to_owned(),
        RunError::WebhookOriginUnresolved { .. } => "webhook_origin_unresolved".to_owned(),
        RunError::WebhookRejected { status_code } => format!("webhook_http_{status_code}"),
        RunError::Store(_) => "state_store_failed".to_owned(),
        RunError::Budget(_) => "budget_check_failed".to_owned(),
        RunError::ClockRegression { .. } => "clock_regression".to_owned(),
        RunError::Validation(_) | RunError::AdapterMismatch { .. } => {
            "state_validation_failed".to_owned()
        }
        RunError::InvalidConfig { .. } | RunError::SourceConfig { .. } => {
            "configuration_failed".to_owned()
        }
        RunError::InvalidJson { .. } => "serialization_failed".to_owned(),
    }
}

fn record_merges(observations: &mut Observations, state: &MachineState) {
    for key in state
        .cleanups()
        .iter()
        .filter_map(CleanupRecord::confirmed_merge)
    {
        let key = key.to_string();
        if observations.reviewed_pull_requests.contains(&key) {
            observations.reviewed_then_merged.insert(key);
        }
    }
    for key in state
        .planning()
        .session_cleanups
        .values()
        .filter(|record| record.closed)
        .filter_map(|record| record.request.as_ref()?.merged_pull_request.as_ref())
    {
        let key = key.to_string();
        if observations.reviewed_pull_requests.contains(&key) {
            observations.reviewed_then_merged.insert(key);
        }
    }
    for pr in state
        .adapters()
        .values()
        .flat_map(AdapterResult::pull_requests)
    {
        let key = pr.key().to_string();
        if pr.state() == PullRequestState::Merged
            && observations.reviewed_pull_requests.contains(&key)
        {
            observations.reviewed_then_merged.insert(key);
        } else if pr.state() == PullRequestState::Open
            && pr
                .reviews()
                .iter()
                .any(|review| review.submitted_at().is_some())
        {
            observations.reviewed_pull_requests.insert(key);
        }
    }
}

#[test]
fn observations_round_trip_unrestricted_and_weekday_wakeup_policies()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::plan::{PlanPolicy, PlanSnapshot, plan};
    use agent_supervisor_planning::wakeup::{WakeupPolicy, WindowTimezone};
    use agent_supervisor_store::planning::PlanState;

    let at = Timestamp::parse("2026-12-21T21:23:35Z")?;
    let snapshot = PlanSnapshot {
        profile_routes: std::collections::BTreeMap::new(),
        unresolved_workflow_events: std::collections::BTreeMap::new(),
        non_launching_steps: std::collections::BTreeMap::new(),
        candidates: Vec::new(),
        workload: Vec::new(),
        quota_used_percent: Some(20.0),
        default_provider_pool: None,
    };
    for wakeup in [
        WakeupPolicy::default(),
        WakeupPolicy::default()
            .with_weekday_hours(9, 17)?
            .with_timezone(WindowTimezone::EuropeParis),
    ] {
        let policy = PlanPolicy {
            wakeup,
            ..PlanPolicy::default()
        };
        let observations = Observations {
            plan: Some(plan(&snapshot, &policy, &PlanState::default(), &at)?),
            state_updated_at: Some(at.clone()),
            ..Observations::default()
        };
        let bytes = serde_json::to_vec_pretty(&observations)?;
        let restored: Observations = serde_json::from_slice(&bytes)?;
        assert_eq!(restored.plan, observations.plan);
        assert_eq!(restored.state_updated_at, observations.state_updated_at);
    }
    Ok(())
}

#[test]
fn legacy_profile_route_payload_deserializes_without_fallback_fields()
-> Result<(), Box<dyn std::error::Error>> {
    let legacy = r#"{
        "profile": {
            "name": "codex",
            "origin": "global.workflow",
            "definition": {"harness": "codex", "model": "gpt-5", "provider_pool": "codex"}
        },
        "quota_used_percent": 12.5
    }"#;
    let route: crate::plan::ProfileRoute = serde_json::from_str(legacy)?;
    assert_eq!(
        route.profile.as_ref().map(|profile| profile.name.as_str()),
        Some("codex")
    );
    assert_eq!(route.selected_name, None);
    assert_eq!(route.quota_used_percent, Some(12.5));
    assert!(route.skipped.is_empty());
    let legacy_snapshot: crate::plan::PlanSnapshot =
        serde_json::from_str(r#"{"candidates":[],"workload":[],"quota_used_percent":10.0}"#)?;
    assert!(legacy_snapshot.non_launching_steps.is_empty());
    Ok(())
}

#[test]
fn legacy_observations_with_worktree_overlaps_deserialize_and_discard_field()
-> Result<(), Box<dyn std::error::Error>> {
    let legacy = r#"{"passes":[],"state_updated_at":"2026-12-23T10:15:00Z","queue":[],"sources":{},"worktree_overlaps":{"enabled":true,"inspected_worktrees":2,"complete_coverage":true,"advisories":[]}}"#;
    let observations: Observations = serde_json::from_str(legacy)?;
    assert_eq!(
        observations
            .state_updated_at
            .as_ref()
            .map(Timestamp::as_str),
        Some("2026-12-23T10:15:00Z")
    );
    assert!(!serde_json::to_string(&observations)?.contains("worktree_overlaps"));
    Ok(())
}
