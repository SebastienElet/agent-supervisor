use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{EventId, Timestamp, elapsed_seconds};
use agent_supervisor_runtime::{
    observations::{Observations, PassObservation},
    projection::event_source,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::super::{format::clock_time, pipeline_webhooks};
use super::{PipelineRow, event_title, source_label};

pub(in crate::inspect) fn summarize_error_counts(errors: &[String]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for error in errors {
        *counts.entry(error.as_str()).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(code, count)| {
            if count > 1 {
                format!("{count} {code}")
            } else {
                code.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn pass_delivery(pass: &PassObservation, failing: bool, partial: bool) -> String {
    if !failing {
        if let Some(reason) = pass.deferred_by.as_deref() {
            return format!("Deferred · {reason}");
        }
        if partial {
            return format!(
                "{} · Partial ({})",
                pass.at,
                summarize_error_counts(&pass.errors)
            );
        }
        return "Pass-level information".to_owned();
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
        let failing = pass.is_failed();
        let partial = pass.is_partial();
        if !failing {
            active_failure_streak = false;
        }
        if pass.counters.is_some_and(|counters| counters.wakeups > 0)
            || !pass.deliveries().is_empty()
        {
            result.extend(pipeline_webhooks::webhook_rows(pass, mode));
        }
        if failing || partial || pass.deferred_by.is_some() {
            let description = pass.deferred_by.as_deref().unwrap_or(if failing {
                "Pass reported errors"
            } else {
                "Pass evaluated with deferred reads"
            });
            let (status, badge_hint) = if failing {
                ("ERROR", "ERR")
            } else if pass.deferred_by.is_some() {
                ("DEFERRED", "DEFER")
            } else {
                ("PARTIAL", "PART")
            };
            result.push(PipelineRow {
                title: if pass.failed_wakeup {
                    "Wake-up / recovery failure".to_owned()
                } else if let Some(reason) = &pass.deferred_by {
                    format!("Supervisor pass · {reason}")
                } else {
                    "Supervisor pass".to_owned()
                },
                origin: clock_time(pass.at.as_str()),
                status: status.to_owned(),
                delivery: pass_delivery(pass, failing, partial),
                detail: format!(
                    "Outcome       {}\nReason        {description}{}",
                    pass.outcome,
                    if pass.errors.is_empty() {
                        String::new()
                    } else {
                        let label = if failing { "Errors" } else { "Deferred" };
                        format!("\n{label:<14}{}", summarize_error_counts(&pass.errors))
                    }
                ),
                age_secs: elapsed_seconds(&pass.at, now),
                badge_hint: Some(badge_hint.to_owned()),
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
