use agent_supervisor_domain::{EventId, elapsed_seconds};
use agent_supervisor_process::route::Agent;
use agent_supervisor_runtime::{
    observations::Observations, projection::DecisionRow, run::BlockedTrackerState,
};
use agent_supervisor_store::store::RunMode;

use super::super::{
    format::{clock_time, human_duration, humanize_summary_text, is_human_decision_id},
    pipeline_webhooks, timeline,
};
use super::{PipelineRow, agent_issue_link, agent_origin, event_title, links, source_label};

const STATUS_DELIVERY_LABELS: &[(&str, &str)] = &[
    ("sent", "Grok Bot · sent"),
    ("claimed", "Bot · claim acquired"),
    ("handled", "Bot · handled"),
    ("expired", "Claim expired · inspect"),
    ("obsolete", "Decision obsolete"),
];

fn decision_title_and_age(
    row: &DecisionRow,
    blocked: Option<&BlockedTrackerState>,
) -> (String, Option<u64>) {
    if row.kind == "declared_blocked" {
        let duration = blocked.and_then(|state| {
            state
                .works()
                .values()
                .find(|work| {
                    work.declared_decision_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == row.id)
                })
                .and_then(|work| elapsed_seconds(&work.last_progress_at, state.updated_at()))
        });
        let title = duration.map_or_else(
            || "No progress · declared blocked".to_owned(),
            |seconds| {
                format!(
                    "No progress · declared blocked ({})",
                    human_duration(seconds)
                )
            },
        );
        (title, duration)
    } else {
        let title = row
            .event_ids
            .first()
            .map_or_else(|| row.kind.clone(), event_title);
        (title, None)
    }
}

fn pending_delivery(row: &DecisionRow, observations: &Observations) -> String {
    if let Some(reason) = row.pending_blocker {
        return reason.to_owned();
    }
    let pass = observations.passes.last().filter(|pass| {
        pass.eligible_decisions
            .iter()
            .any(|id| id.as_str() == row.id)
    });
    if let Some(pass) = pass {
        if let Some(reason) = &pass.deferred_by {
            return format!("Deferred · {reason}");
        }
        if pass.delivery_skipped {
            return "Dispatcher skipped wake-up".to_owned();
        }
        if pass.recommended_agent == Some(Agent::None) {
            return "No eligible agent".to_owned();
        }
    }
    "Awaiting eligibility".to_owned()
}

struct DecisionOrigin {
    origin: String,
    links: Vec<String>,
    terminal_id: Option<String>,
    work_id: Option<String>,
    repository: Option<String>,
    agent_label: Option<String>,
}

fn resolve_decision_origin(row: &DecisionRow, observations: &Observations) -> DecisionOrigin {
    let mut source_links = links(&row.sources);
    let mut terminal_id = None;
    let mut work_id = row.sources.first().map(|s| s.reference.clone());
    let mut repository = row.sources.iter().find_map(|s| s.repository.clone());
    let mut agent_label = None;
    let origin = if let Some(EventId::Herdr {
        terminal_id: id,
        state_change_seq,
        ..
    }) = row.event_ids.first()
    {
        terminal_id = Some(id.to_string());
        if let Some(agent) = observations.agents.iter().find(|a| a.terminal_id() == id) {
            agent_label = agent.agent().map(|name| name.as_str().to_owned());
            if let Some(issue_key) = agent.issue_key() {
                work_id = Some(issue_key.to_string());
                if repository.is_none() {
                    repository = timeline::repo_from_work_id(issue_key.as_str());
                }
            }
        }
        source_links.extend(agent_issue_link(id, *state_change_seq, observations));
        agent_origin(id, *state_change_seq, observations)
    } else {
        row.sources
            .iter()
            .map(source_label)
            .collect::<Vec<_>>()
            .join(" · ")
    };
    DecisionOrigin {
        origin,
        links: source_links,
        terminal_id,
        work_id,
        repository,
        agent_label,
    }
}

fn decision_delivery(
    row: &DecisionRow,
    mode: RunMode,
    observations: &Observations,
    receipt: Option<&agent_supervisor_webhook::WebhookDelivery>,
) -> String {
    if row.status == "pending" {
        return pending_delivery(row, observations);
    }
    if mode == RunMode::DryRun && row.sent_count > 0 {
        return "Dry-run · simulated".to_owned();
    }
    if mode == RunMode::Live
        && row.status == "sent"
        && let Some(receipt) = receipt
    {
        return pipeline_webhooks::delivery_label(receipt);
    }
    if row.status == "awaiting_human" {
        return if row.reason.is_empty() {
            "Awaiting human input"
        } else {
            row.reason.as_str()
        }
        .to_owned();
    }
    STATUS_DELIVERY_LABELS
        .iter()
        .find_map(|&(status, label)| (status == row.status).then_some(label))
        .unwrap_or("Delivery unknown")
        .to_owned()
}

pub(super) fn decision_row(
    row: &DecisionRow,
    mode: RunMode,
    observations: &Observations,
    blocked: Option<&BlockedTrackerState>,
) -> PipelineRow {
    let (title, age_secs) = decision_title_and_age(row, blocked);
    let resolved = resolve_decision_origin(row, observations);
    let receipt = pipeline_webhooks::decision_receipt(row, observations);
    let delivery = decision_delivery(row, mode, observations, receipt);

    let mut detail_lines = Vec::new();
    let cause = humanize_summary_text(&row.summary);
    if row.reason == row.summary {
        detail_lines.push(format!("Cause         {cause}"));
    } else {
        detail_lines.push(format!("Cause         {cause} · {}", row.reason));
    }
    if is_human_decision_id(&row.id) {
        detail_lines.push(format!("Decision      {} ({})", row.id, row.kind));
    } else {
        detail_lines.push(format!("Kind          {}", row.kind));
    }
    if let Some(tid) = &resolved.terminal_id {
        let agent = resolved.agent_label.as_deref().unwrap_or("agent");
        detail_lines.push(format!("Session       herdr · {agent} ({tid})"));
    }
    if row.sent_count > 0 || row.next_retry_at.is_some() {
        let mut retry_parts = vec![format!("{} / {}", row.sent_count, row.retry_limit)];
        if let Some(last) = &row.last_sent {
            retry_parts.push(format!("last {}", clock_time(last.as_str())));
        }
        if let Some(next) = &row.next_retry_at {
            retry_parts.push(format!("next {}", clock_time(next.as_str())));
        }
        detail_lines.push(format!("Retries       {}", retry_parts.join(" · ")));
    }
    if let Some(receipt) = receipt {
        detail_lines.push(format!(
            "Receipt       {}",
            pipeline_webhooks::compact_receipt(receipt)
        ));
    }
    let badge_hint = if matches!(row.status.as_str(), "obsolete" | "handled") {
        None
    } else {
        age_secs
            .map(human_duration)
            .or_else(|| delivery.starts_with("Deferred").then(|| "DEFER".to_owned()))
    };
    let observation = row.observation_only && row.status == "pending";
    PipelineRow {
        title,
        short_title: None,
        origin: resolved.origin,
        status: if observation {
            "OBSERVED".to_owned()
        } else {
            row.status.to_uppercase()
        },
        delivery,
        detail: detail_lines.join("\n"),
        links: resolved.links,
        decision_id: Some(row.id.clone()),
        terminal_id: resolved.terminal_id,
        work_id: resolved.work_id,
        repository: resolved.repository,
        age_secs,
        agent_label: resolved.agent_label,
        badge_hint,
        timestamp: Some(row.updated_at.to_string()),
        observation,
        ..PipelineRow::default()
    }
}
