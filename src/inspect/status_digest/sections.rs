use std::{collections::BTreeMap, fmt::Write as _};

use super::super::{
    Snapshot,
    format::{
        compact_status, human_duration, normalize_work_key, short_work_id, terminal_text, truncate,
        truncate_preserving_number,
    },
    pipeline::PipelineRow,
    pipeline_plan, pipeline_webhooks,
    rail::{self, Section},
};

const PRIORITY_RANKS: &[(&str, u8)] = &[("!", 0), ("P0", 1), ("P1", 2), ("P2", 3), ("P3", 4)];

fn priority_rank(label: Option<&str>) -> u8 {
    label
        .and_then(|value| {
            PRIORITY_RANKS
                .iter()
                .find_map(|&(key, rank)| (key == value).then_some(rank))
        })
        .unwrap_or(5)
}

pub(super) fn render_items_table(out: &mut String, snapshot: &Snapshot) {
    let mut rows: Vec<&PipelineRow> = snapshot
        .pipeline
        .iter()
        .filter(|row| {
            !row.observation
                && (!row.webhook || row.status == "ERROR")
                && !rail::is_closed_status(&row.status)
                && !pipeline_plan::is_closed_ticket_row(
                    row,
                    snapshot.state.as_ref(),
                    &snapshot.planned,
                )
                && row.status != "CLEANUP"
                && !row.historical_pass
        })
        .collect();
    rows.sort_by_key(|row| {
        let urgency = match rail::classify_row(row) {
            Section::Attention => 0u8,
            Section::AgentsAndQueue => 1,
            Section::Recent => 2,
        };
        (urgency, priority_rank(row.priority_label.as_deref()))
    });

    if rows.is_empty() {
        if snapshot
            .status
            .get("initialized")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        {
            let _ = writeln!(
                out,
                "Work       State uninitialized; run a pass to collect work."
            );
        } else {
            let _ = writeln!(out, "Work       No active work items or alerts.");
        }
        return;
    }

    let _ = writeln!(
        out,
        "{:<5} {:<9} {:<32} {:<8} {:<7} NEXT / BLOCKER",
        "PRIO", "STATE", "WORK", "AGENT", "AGE"
    );
    let _ = writeln!(out, "{}", "─".repeat(96));
    for row in rows {
        let prio = row.priority_label.as_deref().unwrap_or_else(|| {
            if matches!(
                row.status.as_str(),
                "ERROR" | "EXPIRED" | "ARBITRATION" | "SUSPENDED" | "AWAITING_HUMAN"
            ) || rail::is_active_declared_blocked(row)
            {
                "!"
            } else {
                "-"
            }
        });
        let state = compact_status(&row.status);
        let work_normalized = row.work_id.as_deref().map(normalize_work_key);
        let work_display = match work_normalized.as_deref() {
            Some(norm) if norm.chars().count() <= 32 => norm.to_owned(),
            Some(norm) => truncate_preserving_number(&short_work_id(norm, true), 32),
            None => truncate(row.short_title.as_deref().unwrap_or(&row.title), 32),
        };
        let agent = row
            .agent_label
            .as_deref()
            .map_or_else(|| "-".to_owned(), |a| truncate(a, 8));
        let age = row.age_secs.map_or_else(|| "-".to_owned(), human_duration);
        let next_blocker = compact_next_blocker(row, work_normalized.as_deref());
        let _ = writeln!(
            out,
            "{prio:<5} {state:<9} {work_display:<32} {agent:<8} {age:<7} {next_blocker}"
        );
    }
    let _ = writeln!(out, "{}", "─".repeat(96));
}

fn compact_next_blocker(row: &PipelineRow, work_normalized: Option<&str>) -> String {
    let delivery = terminal_text(&row.delivery);
    let title = terminal_text(&row.title);
    if let Some(work) = work_normalized
        && (title.contains(work) || title == work)
    {
        return delivery;
    }
    if row.work_id.is_some() && !title.is_empty() && !delivery.contains(&title) {
        format!("{title} · {delivery}")
    } else {
        delivery
    }
}

pub(super) fn render_event_summary(out: &mut String, snapshot: &Snapshot) {
    let mut sections: Vec<(String, String)> = Vec::new();
    append_pass_and_session_sections(&mut sections, snapshot);
    append_delivery_and_advisory_sections(&mut sections, snapshot);
    let _ = writeln!(out, "Events");
    if sections.is_empty() {
        let _ = writeln!(out, "  No recent events recorded.");
    } else {
        for (label, summary) in sections {
            let _ = writeln!(out, "  {label:<10} {summary}");
        }
    }
}

fn append_pass_and_session_sections(sections: &mut Vec<(String, String)>, snapshot: &Snapshot) {
    if !snapshot.observations.passes.is_empty() {
        let total = snapshot.observations.passes.len();
        let failed = snapshot
            .observations
            .passes
            .iter()
            .filter(|p| p.is_failed())
            .count();
        let partial = snapshot
            .observations
            .passes
            .iter()
            .filter(|p| p.is_partial())
            .count();
        let deferred = snapshot
            .observations
            .passes
            .iter()
            .filter(|p| p.deferred_by.is_some())
            .count();
        let mut parts = vec![format!("{total} recorded")];
        if failed > 0 {
            parts.push(format!("{failed} failed/errors"));
        }
        if partial > 0 {
            parts.push(format!("{partial} partial"));
        }
        if deferred > 0 {
            parts.push(format!("{deferred} deferred"));
        }
        sections.push(("Passes".to_owned(), parts.join(", ")));
    }

    if !snapshot.decisions.is_empty() {
        let mut by_status: BTreeMap<&str, usize> = BTreeMap::new();
        for decision in &snapshot.decisions {
            *by_status.entry(decision.status.as_str()).or_default() += 1;
        }
        let detail = by_status
            .into_iter()
            .map(|(status, count)| format!("{count} {status}"))
            .collect::<Vec<_>>()
            .join(", ");
        sections.push(("Decisions".to_owned(), detail));
    }
}

fn append_delivery_and_advisory_sections(
    sections: &mut Vec<(String, String)>,
    snapshot: &Snapshot,
) {
    if !snapshot.deliveries.is_empty() {
        sections.push((
            "Webhooks".to_owned(),
            pipeline_webhooks::status_delivery_summary(&snapshot.deliveries),
        ));
    }

    if !snapshot.blocked_webhooks.is_empty() {
        sections.push((
            "Blocked".to_owned(),
            pipeline_webhooks::status_blocked_summary(&snapshot.blocked_webhooks),
        ));
    }

    if let Some(state) = &snapshot.state {
        let mut by_outcome: BTreeMap<String, usize> = BTreeMap::new();
        for record in state.cleanups() {
            for event in &record.events {
                *by_outcome.entry(event.outcome.clone()).or_default() += 1;
            }
        }
        for record in state.planning().session_cleanups.values() {
            if let Some(event) = record.events.last() {
                *by_outcome.entry(event.outcome.clone()).or_default() += 1;
            }
        }
        if !by_outcome.is_empty() {
            let detail = by_outcome
                .into_iter()
                .map(|(outcome, count)| format!("{count} {outcome}"))
                .collect::<Vec<_>>()
                .join(", ");
            sections.push(("Cleanups".to_owned(), detail));
        }
    }
}
