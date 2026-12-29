use std::collections::BTreeMap;

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_domain::{PartialError, Timestamp};
use agent_supervisor_store::{
    journal::{PassJournalEntry, PassJournalIntention},
    retention::StoreCompactionStats,
    store::RunMode,
};

use crate::{
    run::{RunError, RunReport, RunStatus},
    self_update::SelfUpdateReport,
};

use super::{Observations, PassObservation, SelfUpdateObservation};

pub(super) fn build_pass_journal_entry(
    mode: RunMode,
    now: &Timestamp,
    result: &Result<RunReport, RunError>,
    state_updated_at: Option<Timestamp>,
    intentions: Vec<PassJournalIntention>,
) -> PassJournalEntry {
    match result {
        Ok(report) => PassJournalEntry {
            pass_seq: None,
            pass_id: format!("pass:{mode}:{}", now.as_str()),
            mode,
            recorded_at: now.clone(),
            status: report.status.to_string(),
            state_updated_at,
            decisions_created: report.counters.decisions_created,
            decisions_obsoleted: report.counters.decisions_obsoleted,
            intentions_in_flight: intentions.len(),
            intentions,
            errors: report
                .partial_errors
                .iter()
                .map(partial_error_code)
                .collect(),
            compaction: StoreCompactionStats::default(),
        },
        Err(error) => PassJournalEntry {
            pass_seq: None,
            pass_id: format!("pass:{mode}:{}", now.as_str()),
            mode,
            recorded_at: now.clone(),
            status: "failed".to_owned(),
            state_updated_at,
            decisions_created: 0,
            decisions_obsoleted: 0,
            intentions_in_flight: intentions.len(),
            intentions,
            errors: vec![error_code(error)],
            compaction: StoreCompactionStats::default(),
        },
    }
}

pub(super) fn build_pass_observation(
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

pub(super) fn apply_report_observations(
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
        crate::lifecycle::record_observation_history(
            &mut observations.github_lifecycle,
            now,
            report.github_lifecycle_shadow.as_ref(),
            report.github_lifecycle_pilot.as_ref(),
        );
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
