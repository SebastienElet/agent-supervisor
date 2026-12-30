use agent_supervisor_domain::EventId;
use agent_supervisor_runtime::{
    inspection::delivery_decision_ids,
    observations::{Observations, PassObservation},
    projection::event_source,
    self_update::SelfUpdateStatus,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::super::{
    format::{normalize_work_key, short_work_id},
    timeline::{EntryCategory, TimelineEntry, TimelineSeverity},
};
use super::{DecisionIndex, propagate_into};

fn format_compact_event(event: &EventId, source_ref: Option<&str>) -> String {
    match event {
        EventId::PullRequestHead { pr, .. } => {
            format!("{} PR head changed", short_work_id(&pr.to_string(), true))
        }
        EventId::CiRun { pr, conclusion, .. } => {
            format!("{} CI {conclusion}", short_work_id(&pr.to_string(), true))
        }
        EventId::Review { pr, decision, .. } => {
            format!("{} review {decision}", short_work_id(&pr.to_string(), true))
        }
        EventId::Comment { pr, .. } => {
            format!("{} PR comment", short_work_id(&pr.to_string(), true))
        }
        EventId::Task { pr, state, .. } => {
            format!("{} task {state}", short_work_id(&pr.to_string(), true))
        }
        EventId::Ticket {
            ticket_id, state, ..
        } => {
            let label =
                source_ref.map_or_else(|| ticket_id.to_string(), |r| short_work_id(r, true));
            format!("{label} {state}")
        }
        EventId::TicketComment { ticket_id, .. } => {
            let label =
                source_ref.map_or_else(|| ticket_id.to_string(), |r| short_work_id(r, true));
            format!("{label} comment")
        }
        EventId::Herdr {
            terminal_id,
            status,
            ..
        } => format!("herdr {terminal_id} {status}"),
    }
}

pub(super) fn collect_passes(
    state: Option<&MachineState>,
    observations: &Observations,
    index: &DecisionIndex,
    mode: RunMode,
    entries: &mut Vec<TimelineEntry>,
) {
    for pass in &observations.passes {
        let deliveries = pass.deliveries();
        if is_quiet_pass(pass) {
            let mut entry = TimelineEntry::new(
                pass.at.to_string(),
                EntryCategory::Pass,
                TimelineSeverity::Quiet,
                "PASS",
                format!("pass {}", pass.outcome),
            );
            entry.quiet_pass = true;
            entries.push(entry);
            continue;
        }
        collect_pass_deliveries(pass, &deliveries, index, mode, entries);
        collect_pass_status(pass, index, entries);
        collect_pass_events(pass, state, entries);
    }
}

fn is_quiet_pass(pass: &PassObservation) -> bool {
    !pass.is_failed()
        && !pass.is_partial()
        && pass.deferred_by.is_none()
        && pass.events.is_empty()
        && pass.sent_decisions.is_empty()
        && pass.deliveries().is_empty()
        && pass
            .self_update
            .as_ref()
            .is_none_or(|update| update.status == SelfUpdateStatus::UpToDate)
}

fn collect_pass_deliveries(
    pass: &PassObservation,
    deliveries: &[&agent_supervisor_webhook::WebhookDelivery],
    index: &DecisionIndex,
    mode: RunMode,
    entries: &mut Vec<TimelineEntry>,
) {
    for delivery in deliveries {
        let decision_ids = delivery_decision_ids(pass, delivery);
        let destination = delivery.destination.as_deref().unwrap_or("Grok Bot");
        let summary = if mode == RunMode::DryRun {
            format!("{destination} · simulated ({})", delivery.delivery_id)
        } else {
            format!(
                "{destination} · HTTP {} ({})",
                delivery.status_code, delivery.delivery_id
            )
        };
        let severity = if delivery.status_code >= 400 {
            TimelineSeverity::Error
        } else {
            TimelineSeverity::Success
        };
        let mut entry = TimelineEntry::new(
            pass.at.to_string(),
            EntryCategory::Webhook,
            severity,
            "WEBHOOK",
            summary,
        );
        propagate_into(&mut entry, decision_ids, index);
        entries.push(entry);
    }
}

fn collect_pass_status(
    pass: &PassObservation,
    index: &DecisionIndex,
    entries: &mut Vec<TimelineEntry>,
) {
    if !pass.is_failed() && !pass.is_partial() && pass.deferred_by.is_none() {
        return;
    }
    let decision_ids: Vec<String> = pass
        .eligible_decisions
        .iter()
        .chain(&pass.sent_decisions)
        .map(ToString::to_string)
        .collect();
    let (category, tag, severity, summary) = if pass.failed_wakeup {
        let status = pass
            .webhook_rejected_status
            .map_or_else(|| pass.errors.join(", "), |code| format!("HTTP {code}"));
        (
            EntryCategory::Webhook,
            "WEBHOOK",
            TimelineSeverity::Error,
            format!("wake-up failed: {status}"),
        )
    } else if pass.is_failed() {
        (
            EntryCategory::Pass,
            "PASS",
            TimelineSeverity::Error,
            format!("{} · errors: {}", pass.outcome, pass.errors.join(", ")),
        )
    } else if let Some(reason) = pass.deferred_by.as_deref() {
        (
            EntryCategory::Pass,
            "DEFER",
            TimelineSeverity::Warning,
            format!("deferred by {reason}"),
        )
    } else {
        (
            EntryCategory::Pass,
            "PARTIAL",
            TimelineSeverity::Warning,
            format!(
                "{} · partial: {}",
                pass.outcome,
                super::super::pipeline::summarize_error_counts(&pass.errors)
            ),
        )
    };
    let mut entry = TimelineEntry::new(pass.at.to_string(), category, severity, tag, summary);
    propagate_into(&mut entry, decision_ids, index);
    entries.push(entry);
}

fn collect_pass_events(
    pass: &PassObservation,
    state: Option<&MachineState>,
    entries: &mut Vec<TimelineEntry>,
) {
    for event in &pass.events {
        let reason = pass
            .event_reasons
            .get(event)
            .map_or_else(String::new, |r| format!(" ({r})"));
        let source = state.map(|state| event_source(event, state));
        let mut entry = TimelineEntry::new(
            pass.at.to_string(),
            EntryCategory::DetectedEvent,
            TimelineSeverity::Info,
            "EVENT",
            format!(
                "{}{reason}",
                format_compact_event(event, source.as_ref().map(|s| s.reference.as_str()))
            ),
        );
        if let Some(source) = source {
            entry.work_ids = vec![
                source.reference.clone(),
                normalize_work_key(&source.reference),
            ];
            entry.repository = source.repository;
        }
        if let EventId::Herdr {
            terminal_id: id, ..
        } = event
        {
            entry.terminal_id = Some(id.to_string());
        }
        entries.push(entry);
    }
}
