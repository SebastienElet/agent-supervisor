mod record;

use std::{collections::BTreeMap, io};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{AdapterResult, EventId, PullRequestState, TicketKey, Timestamp};
use agent_supervisor_process::{herdr::AgentSnapshot, route::Agent};
use agent_supervisor_store::{
    cleanup::CleanupRecord,
    journal::PassJournalEntry,
    retention::StoreRetentionPolicy,
    store::{
        DecisionId, MachineState, PassCommit, RunLock, StatePaths, StateStore, StoreError,
        load_observations,
    },
};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::Plan,
    projection::{QueueRow, Source, decision_rows, queue_rows, sources},
    run::{BlockedWebhookDelivery, RunCounters, RunError, RunReport, RunStatus},
    self_update::SelfUpdateReport,
};
use record::{apply_report_observations, build_pass_journal_entry, build_pass_observation};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateObservation {
    pub at: Timestamp,
    #[serde(flatten)]
    pub report: SelfUpdateReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateFailureAlert {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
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
    pub last_self_update: Option<SelfUpdateObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_self_update_failure: Option<SelfUpdateFailureAlert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_lifecycle: Option<crate::lifecycle::GithubLifecycleObservationHistory>,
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

    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.failed_wakeup
            || self.outcome == "failed"
            || self
                .errors
                .iter()
                .any(|code| !agent_supervisor_domain::is_non_error_partial_code(code))
    }

    #[must_use]
    pub fn is_partial(&self) -> bool {
        !self.is_failed()
            && self
                .errors
                .iter()
                .any(|code| agent_supervisor_domain::is_deferred_read_code(code))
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
    let journal_intentions = if let Some(mut state) = store.load_state()? {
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
        PassJournalEntry::snapshot_intentions(state.lifecycles())
    } else {
        Vec::new()
    };
    let journal_entry = build_pass_journal_entry(
        lock.mode(),
        now,
        result,
        observations.state_updated_at.clone(),
        journal_intentions,
    );
    let commit = PassCommit::new()
        .with_observations(&observations)?
        .with_journal(journal_entry)
        .with_retention(StoreRetentionPolicy::default())
        .with_now(now.clone());
    let _ = lock.commit_pass(commit)?;
    Ok(())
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

#[cfg(test)]
mod tests;
