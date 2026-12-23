use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::{
    observations::{Observations, PassObservation},
    projection::DecisionRow,
};
use agent_supervisor_store::store::RunMode;
use agent_supervisor_webhook::WebhookDelivery;

use super::pipeline::PipelineRow;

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

pub(super) fn receipt_detail(receipt: &WebhookDelivery) -> String {
    let destination = receipt
        .destination
        .as_deref()
        .unwrap_or("Grok Bot (default)");
    let context = receipt
        .context
        .as_deref()
        .map_or_else(String::new, |ctx| format!("\nContext       {ctx}"));
    format!(
        "\nDestination   {destination}{context}\nHTTP status   {}\nDelivery ID   {}",
        receipt.status_code, receipt.delivery_id
    )
}

pub(super) fn webhook_rows(pass: &PassObservation, mode: RunMode) -> Vec<PipelineRow> {
    let deliveries = pass.deliveries();
    if deliveries.is_empty() {
        return vec![legacy_webhook_row(pass, mode)];
    }
    deliveries
        .into_iter()
        .map(|receipt| {
            let decisions = if !receipt.decisions.is_empty() {
                receipt
                    .decisions
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" · ")
            } else if !pass.sent_decisions.is_empty() {
                pass.sent_decisions
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" · ")
            } else {
                "Unavailable in older observations".to_owned()
            };
            let title = receipt.destination.as_deref().map_or_else(
                || "Grouped wake-up".to_owned(),
                |destination| format!("Grouped wake-up · {destination}"),
            );
            let origin = receipt.context.as_deref().map_or_else(
                || format!("Supervisor · {}", pass.at),
                |context| format!("Context {context} · {}", pass.at),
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
                    "Pass          {}\nAgent         {}\nDecisions     {decisions}{}\nOutcome       {}",
                    pass.at,
                    pass.recommended_agent.map_or("Unknown", Agent::as_str),
                    receipt_detail(receipt),
                    pass.outcome
                ),
                links: Vec::new(),
                decision_id: receipt
                    .decisions
                    .first()
                    .cloned()
                    .or_else(|| pass.sent_decisions.first().map(ToString::to_string)),
                candidate_id: None,
                terminal_id: None,
                work_id: None,
                repository: None,
                age_secs: None,
                priority_label: None,
                agent_label: pass.recommended_agent.map(|a| a.as_str().to_owned()),
                badge_hint: Some(format!("HTTP {}", receipt.status_code)),
                observation: false,
                webhook: true,
            }
        })
        .collect()
}

fn legacy_webhook_row(pass: &PassObservation, mode: RunMode) -> PipelineRow {
    let decisions = if pass.sent_decisions.is_empty() {
        "Unavailable in older observations".to_owned()
    } else {
        pass.sent_decisions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" · ")
    };
    PipelineRow {
        title: "Grouped wake-up".to_owned(),
        origin: format!("Supervisor · {}", pass.at),
        status: "SENT".to_owned(),
        delivery: if mode == RunMode::DryRun {
            "Dry-run · simulated".to_owned()
        } else {
            "Grok Bot · sent".to_owned()
        },
        detail: format!(
            "Pass          {}\nAgent         {}\nDecisions     {decisions}\nHTTP status   Not recorded\nOutcome       {}",
            pass.at,
            pass.recommended_agent.map_or("Unknown", Agent::as_str),
            pass.outcome
        ),
        links: Vec::new(),
        decision_id: pass.sent_decisions.first().map(ToString::to_string),
        candidate_id: None,
        terminal_id: None,
        work_id: None,
        repository: None,
        age_secs: None,
        priority_label: None,
        agent_label: pass.recommended_agent.map(|a| a.as_str().to_owned()),
        badge_hint: Some("SENT".to_owned()),
        observation: false,
        webhook: true,
    }
}
