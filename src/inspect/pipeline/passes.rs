use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, Timestamp, elapsed_seconds};
use agent_supervisor_runtime::{
    observations::{Observations, PassObservation},
    projection::event_source,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::super::{format::clock_time, pipeline_webhooks};
use super::{PipelineRow, event_title, source_label};

fn is_pass_failure(pass: &PassObservation) -> bool {
    !pass.errors.is_empty() || pass.failed_wakeup || pass.outcome == "failed"
}

fn pass_delivery(pass: &PassObservation, failing: bool) -> String {
    if !failing {
        return pass.deferred_by.as_deref().map_or_else(
            || "Pass-level information".to_owned(),
            |reason| format!("Deferred · {reason}"),
        );
    }
    let cause = pass.webhook_rejected_status.map_or_else(
        || {
            if pass.failed_wakeup {
                if pass.errors.is_empty() {
                    "Delivery uncertain".to_owned()
                } else {
                    format!("Delivery uncertain ({})", pass.errors.join(", "))
                }
            } else if pass.errors.is_empty() {
                "pass failed".to_owned()
            } else {
                pass.errors.join(", ")
            }
        },
        |status| format!("Grok Bot · HTTP {status}"),
    );
    format!("{} · {cause}", pass.at)
}

pub(super) fn append_pass_rows(
    result: &mut Vec<PipelineRow>,
    state: Option<&MachineState>,
    mode: RunMode,
    observations: &Observations,
    linked: &BTreeSet<&EventId>,
    now: &Timestamp,
) {
    let mut active_failure_streak = true;
    for (pass_idx, pass) in observations.passes.iter().rev().enumerate() {
        let failing = is_pass_failure(pass);
        if !failing {
            active_failure_streak = false;
        }
        if pass.counters.is_some_and(|counters| counters.wakeups > 0)
            || !pass.deliveries().is_empty()
        {
            result.extend(pipeline_webhooks::webhook_rows(pass, mode));
        }
        if failing || pass.deferred_by.is_some() {
            let description = pass
                .deferred_by
                .as_deref()
                .unwrap_or("Pass reported errors");
            result.push(PipelineRow {
                title: if pass.failed_wakeup {
                    "Wake-up / recovery failure".to_owned()
                } else if let Some(reason) = &pass.deferred_by {
                    format!("Supervisor pass · {reason}")
                } else {
                    "Supervisor pass".to_owned()
                },
                origin: clock_time(pass.at.as_str()),
                status: if failing { "ERROR" } else { "DEFERRED" }.to_owned(),
                delivery: pass_delivery(pass, failing),
                detail: format!(
                    "Outcome       {}\nReason        {description}{}",
                    pass.outcome,
                    if pass.errors.is_empty() {
                        String::new()
                    } else {
                        format!("\nErrors        {}", pass.errors.join(", "))
                    }
                ),
                age_secs: elapsed_seconds(&pass.at, now),
                badge_hint: Some(if failing { "ERR" } else { "DEFER" }.to_owned()),
                timestamp: Some(pass.at.to_string()),
                historical_pass: if failing {
                    !active_failure_streak
                } else {
                    pass_idx > 0
                },
                webhook: pass.failed_wakeup,
                ..PipelineRow::default()
            });
        }
        for event in pass.events.iter().filter(|event| !linked.contains(event)) {
            let source = state.map(|state| event_source(event, state));
            let reason = pass.event_reasons.get(event).map_or(
                "No retained decision references this event; reason not recorded",
                String::as_str,
            );
            result.push(PipelineRow {
                title: event_title(event),
                origin: source
                    .as_ref()
                    .map_or_else(|| event.to_string(), source_label),
                status: "OBSERVED".to_owned(),
                delivery: "No linked decision".to_owned(),
                detail: format!(
                    "Detected      {}\nEvaluation    {reason}",
                    clock_time(pass.at.as_str())
                ),
                links: source
                    .as_ref()
                    .and_then(|source| source.url.clone())
                    .into_iter()
                    .collect(),
                work_id: source.as_ref().map(|s| s.reference.clone()),
                repository: source.and_then(|s| s.repository),
                timestamp: Some(pass.at.to_string()),
                observation: true,
                ..PipelineRow::default()
            });
        }
    }
}
