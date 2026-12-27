use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::{
    inspection::{RecordedBlockedWebhook, RecordedDelivery},
    observations::{Observations, PassObservation},
    projection::DecisionRow,
};
use agent_supervisor_store::store::RunMode;
use agent_supervisor_webhook::WebhookDelivery;

use super::{
    format::{clock_time, is_human_decision_id, terminal_text},
    pipeline::PipelineRow,
};

pub(super) fn decision_receipt<'a>(
    row: &DecisionRow,
    observations: &'a Observations,
) -> Option<&'a WebhookDelivery> {
    let pass = observations.passes.iter().rev().find(|pass| {
        row.last_sent.as_ref() == Some(&pass.at)
            && pass.sent_decisions.iter().any(|id| id.as_str() == row.id)
    })?;
    let deliveries = pass.deliveries();
    deliveries
        .iter()
        .copied()
        .find(|delivery| delivery.decisions.iter().any(|id| id.as_str() == row.id))
        .or_else(|| {
            deliveries
                .iter()
                .copied()
                .find(|delivery| delivery.decisions.is_empty())
        })
}

pub(super) fn delivery_label(receipt: &WebhookDelivery) -> String {
    receipt.destination.as_deref().map_or_else(
        || format!("Grok Bot · HTTP {}", receipt.status_code),
        |destination| format!("{destination} · HTTP {}", receipt.status_code),
    )
}

pub(super) fn compact_receipt(receipt: &WebhookDelivery) -> String {
    let destination = receipt.destination.as_deref().unwrap_or("Grok Bot");
    let context = receipt
        .context
        .as_deref()
        .map_or_else(String::new, |ctx| format!(" · {ctx}"));
    format!(
        "{destination}{context} · HTTP {} · id={}",
        receipt.status_code, receipt.delivery_id
    )
}

pub(super) fn status_delivery_summary(deliveries: &[RecordedDelivery]) -> String {
    let entries: Vec<String> = deliveries
        .iter()
        .map(|delivery| {
            let destination = terminal_text(delivery.destination.as_deref().unwrap_or("default"));
            let context = delivery
                .context
                .as_deref()
                .map_or_else(String::new, |ctx| format!(" [{}]", terminal_text(ctx)));
            format!(
                "{destination}{context} HTTP {} id={}",
                delivery.status_code,
                terminal_text(&delivery.delivery_id)
            )
        })
        .collect();
    format!("{} delivered ({})", deliveries.len(), entries.join(", "))
}

pub(super) fn status_blocked_alert(
    blocked: &[RecordedBlockedWebhook],
    decisions: &[DecisionRow],
) -> Option<String> {
    let active_blocked: std::collections::BTreeSet<&str> = blocked
        .iter()
        .filter(|entry| {
            decisions
                .iter()
                .find(|decision| decision.id == entry.decision_id)
                .is_none_or(|decision| !matches!(decision.status.as_str(), "handled" | "obsolete"))
        })
        .map(|entry| entry.decision_id.as_str())
        .collect();
    (!active_blocked.is_empty()).then(|| format!("{} blocked webhook(s)", active_blocked.len()))
}

pub(super) fn status_blocked_summary(blocked: &[RecordedBlockedWebhook]) -> String {
    let entries: Vec<String> = blocked
        .iter()
        .map(|entry| {
            format!(
                "{} ({})",
                terminal_text(&entry.decision_id),
                terminal_text(&entry.reason)
            )
        })
        .collect();
    format!("{} webhook(s) ({})", blocked.len(), entries.join(", "))
}

fn summarize_decision_ids<S: AsRef<str>>(ids: &[S]) -> String {
    if ids.is_empty() {
        return "Unavailable in older observations".to_owned();
    }
    let human: Vec<&str> = ids
        .iter()
        .map(AsRef::as_ref)
        .filter(|id| is_human_decision_id(id))
        .collect();
    if human.len() == ids.len() {
        human.join(" · ")
    } else if ids.len() == 1 {
        "1 decision".to_owned()
    } else {
        format!("{} decisions", ids.len())
    }
}

pub(super) fn webhook_rows(pass: &PassObservation, mode: RunMode) -> Vec<PipelineRow> {
    let deliveries = pass.deliveries();
    if deliveries.is_empty() {
        return vec![legacy_webhook_row(pass, mode)];
    }
    let pass_clock = clock_time(pass.at.as_str());
    deliveries
        .into_iter()
        .map(|receipt| {
            let decisions = if receipt.decisions.is_empty() {
                let sent: Vec<&str> = pass
                    .sent_decisions
                    .iter()
                    .map(agent_supervisor_store::store::DecisionId::as_str)
                    .collect();
                summarize_decision_ids(&sent)
            } else {
                summarize_decision_ids(&receipt.decisions)
            };
            let title = receipt.destination.as_deref().map_or_else(
                || "Grouped wake-up".to_owned(),
                |destination| format!("Grouped wake-up · {destination}"),
            );
            let origin = receipt.context.as_deref().map_or_else(
                || format!("Supervisor · {pass_clock}"),
                |context| format!("Context {context} · {pass_clock}"),
            );
            let delivery = if mode == RunMode::DryRun {
                "Dry-run · simulated".to_owned()
            } else {
                delivery_label(receipt)
            };
            PipelineRow {
                title,
                origin,
                status: "SENT".to_owned(),
                delivery,
                detail: format!(
                    "Pass          {pass_clock}\nAgent         {}\nDecisions     {decisions}\nReceipt       {}\nOutcome       {}",
                    pass.recommended_agent.map_or("Unknown", Agent::as_str),
                    compact_receipt(receipt),
                    pass.outcome
                ),
                links: Vec::new(),
                decision_id: receipt
                    .decisions
                    .first()
                    .cloned()
                    .or_else(|| pass.sent_decisions.first().map(ToString::to_string)),
                agent_label: pass.recommended_agent.map(|a| a.as_str().to_owned()),
                badge_hint: Some(pass_clock.chars().take(5).collect()),
                timestamp: Some(pass.at.to_string()),
                webhook: true,
                ..PipelineRow::default()
            }
        })
        .collect()
}

fn legacy_webhook_row(pass: &PassObservation, mode: RunMode) -> PipelineRow {
    let sent: Vec<&str> = pass
        .sent_decisions
        .iter()
        .map(agent_supervisor_store::store::DecisionId::as_str)
        .collect();
    let decisions = summarize_decision_ids(&sent);
    let pass_clock = clock_time(pass.at.as_str());
    PipelineRow {
        title: "Grouped wake-up".to_owned(),
        origin: format!("Supervisor · {pass_clock}"),
        status: "SENT".to_owned(),
        delivery: if mode == RunMode::DryRun {
            "Dry-run · simulated".to_owned()
        } else {
            "Grok Bot · sent".to_owned()
        },
        detail: format!(
            "Pass          {pass_clock}\nAgent         {}\nDecisions     {decisions}\nHTTP status   Not recorded\nOutcome       {}",
            pass.recommended_agent.map_or("Unknown", Agent::as_str),
            pass.outcome
        ),
        decision_id: pass.sent_decisions.first().map(ToString::to_string),
        agent_label: pass.recommended_agent.map(|a| a.as_str().to_owned()),
        badge_hint: Some("SENT".to_owned()),
        timestamp: Some(pass.at.to_string()),
        webhook: true,
        ..PipelineRow::default()
    }
}
