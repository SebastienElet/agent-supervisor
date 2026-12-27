use std::{collections::BTreeMap, fmt::Write as _};

use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::self_update::SelfUpdateStatus;

use super::{
    Snapshot,
    format::{
        capacity_bar, compact_status, human_duration, normalize_work_key, short_work_id,
        terminal_text, truncate, truncate_preserving_number,
    },
    pipeline::PipelineRow,
    rail::{self, Section},
    self_update,
};

pub(super) fn render(snapshot: &Snapshot) -> String {
    let mut out = String::new();
    render_kpi(&mut out, snapshot);
    out.push('\n');
    render_items_table(&mut out, snapshot);
    out.push('\n');
    render_event_summary(&mut out, snapshot);
    super::metrics::render_status_section(&mut out, snapshot);
    out.trim_end().to_owned()
}

fn render_kpi(out: &mut String, snapshot: &Snapshot) {
    let mode = snapshot
        .status
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("live");
    let paused = snapshot
        .status
        .get("paused")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let initialized = snapshot
        .status
        .get("initialized")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let degraded = snapshot
        .planned
        .items
        .iter()
        .any(|item| item.reason == Reason::Degraded);
    let last_pass = snapshot
        .status
        .get("last_pass")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("never");
    let next_pass = snapshot
        .status
        .get("next_pass_in")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("--:--");

    let mut flags = vec![if mode == "dry_run" { "DRY-RUN" } else { "LIVE" }];
    if paused {
        flags.push("PAUSED");
    }
    if !initialized {
        flags.push("UNINITIALIZED");
    }
    if degraded {
        flags.push("DEGRADED");
    }

    let _ = writeln!(
        out,
        "AGENT SUPERVISOR [{}]  last pass: {}  next: {}",
        flags.join(" · "),
        terminal_text(last_pass),
        terminal_text(next_pass)
    );
    super::incidents::render_status_build(out, &snapshot.status);

    let cap = &snapshot.planned.capacity;
    let _ = writeln!(
        out,
        "Capacity   active {} {}/{}   manual {}   open {} {}/{}   wakeups {} {}/{}",
        capacity_bar(cap.active.used, cap.active.limit, 5),
        cap.active.used,
        cap.active.limit,
        cap.manual,
        capacity_bar(cap.open.used, cap.open.limit, 6),
        cap.open.used,
        cap.open.limit,
        capacity_bar(cap.wakeups.used, cap.wakeups.limit, 4),
        cap.wakeups.used,
        cap.wakeups.limit
    );

    let alerts = collect_alerts(snapshot);
    if alerts.is_empty() {
        let _ = writeln!(out, "Alerts     none");
    } else {
        let _ = writeln!(out, "Alerts     {}", alerts.join(" · "));
    }

    let passes = snapshot.observations.passes.len();
    let pass_errors = snapshot
        .observations
        .passes
        .iter()
        .filter(|pass| !pass.errors.is_empty() || pass.failed_wakeup || pass.outcome == "failed")
        .count();
    let hooks = snapshot
        .state
        .as_ref()
        .map_or(0, |s| s.planning().session_events.recent_events.len());
    let webhooks = snapshot.deliveries.len();
    let failed_wakeups = snapshot
        .observations
        .passes
        .iter()
        .filter(|pass| pass.failed_wakeup)
        .count();
    let cleanups = snapshot
        .state
        .as_ref()
        .map_or(0, |s| s.cleanups().iter().map(|c| c.events.len()).sum());

    let _ = writeln!(
        out,
        "Activity   passes {passes} ({pass_errors} err) · hooks {hooks} · webhooks {webhooks} ({failed_wakeups} fail) · cleanups {cleanups}"
    );
    if let Some(state) = &snapshot.state {
        super::incidents::render_status_builds(out, &state.planning().incidents.metrics());
    }
    render_provider_pools(out, snapshot);
}

fn render_provider_pools(out: &mut String, snapshot: &Snapshot) {
    for (name, pool) in &snapshot.planned.capacity.provider_pools {
        let limit = pool
            .limit
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let circuit = if pool.probe_ready {
            "probe_ready"
        } else {
            pool.circuit.as_str()
        };
        let mut line = format!("Pool       {name} {}/{limit} {circuit}", pool.used);
        if let Some(reason) = &pool.reason {
            let _ = write!(line, " reason={reason}");
        }
        if let Some(next_retry) = &pool.next_retry_at {
            let _ = write!(line, " next retry {next_retry}");
        }
        let _ = writeln!(out, "{line}");
    }
}

fn collect_alerts(snapshot: &Snapshot) -> Vec<String> {
    let mut alerts = Vec::new();
    let incidents = snapshot
        .status
        .pointer("/metrics/incidents/distinct_incidents")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default();
    let incident_blocked = snapshot
        .status
        .pointer("/metrics/incidents/blocked_seconds")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default();
    let incident_gap = snapshot
        .status
        .pointer("/metrics/incidents/unobserved_gap_seconds")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default();
    if incidents > 0 {
        match (incident_blocked, incident_gap) {
            (0, 0) => alerts.push(format!("{incidents} incident(s)")),
            (obs, 0) => alerts.push(format!(
                "{incidents} incident(s) ({} obs blocked)",
                human_duration(obs)
            )),
            (obs, gap) => alerts.push(format!(
                "{incidents} incident(s) ({} obs blocked, {} unobserved gap)",
                human_duration(obs),
                human_duration(gap)
            )),
        }
    }
    let blocked_agents = snapshot
        .pipeline
        .iter()
        .filter(|row| {
            !rail::is_closed_status(&row.status)
                && (row.status == "WATCHING" || rail::is_active_declared_blocked(row))
        })
        .count();
    if blocked_agents > 0 {
        alerts.push(format!("{blocked_agents} blocked agent(s)"));
    }
    let errors = snapshot
        .pipeline
        .iter()
        .filter(|row| {
            !row.historical_pass
                && matches!(row.status.as_str(), "ERROR" | "EXPIRED" | "AWAITING_HUMAN")
        })
        .count();
    if errors > 0 {
        alerts.push(format!("{errors} error(s)"));
    }
    let loop_warnings = snapshot
        .observations
        .loop_warnings
        .as_ref()
        .filter(|report| report.enabled)
        .map_or(0, |report| report.active_warnings.len());
    if loop_warnings > 0 {
        alerts.push(format!("{loop_warnings} loop warning(s)"));
    }
    let overlaps = snapshot
        .observations
        .worktree_overlaps
        .as_ref()
        .filter(|report| report.enabled)
        .map_or(0, |report| report.advisories.len());
    if overlaps > 0 {
        alerts.push(format!("{overlaps} worktree overlap(s)"));
    }
    append_advisory_alerts(&mut alerts, snapshot);
    alerts
}

fn append_advisory_alerts(alerts: &mut Vec<String>, snapshot: &Snapshot) {
    let review_wait = snapshot
        .status
        .pointer("/metrics/review_wait")
        .and_then(serde_json::Value::as_array)
        .and_then(|waits| {
            waits
                .iter()
                .filter_map(|w| w.get("seconds").and_then(serde_json::Value::as_u64))
                .max()
        })
        .unwrap_or_default();
    if review_wait > 0 {
        alerts.push(format!("review wait {}", human_duration(review_wait)));
    }
    alerts.extend(super::pipeline_webhooks::status_blocked_alert(
        &snapshot.blocked_webhooks,
        &snapshot.decisions,
    ));
    if let Some(update) = &snapshot.self_update
        && matches!(
            update.report.status,
            SelfUpdateStatus::Failed | SelfUpdateStatus::Skipped
        )
    {
        alerts.push(format!(
            "self-update {}: {}",
            update.report.status,
            self_update::summary(&update.report)
        ));
    }
}

fn render_items_table(out: &mut String, snapshot: &Snapshot) {
    let mut rows: Vec<&PipelineRow> = snapshot
        .pipeline
        .iter()
        .filter(|row| {
            !row.observation
                && (!row.webhook || row.status == "ERROR")
                && !rail::is_closed_status(&row.status)
                && row.status != "CLEANUP"
                && !row.historical_pass
        })
        .collect();
    rows.sort_by_key(|row| {
        let section = rail::classify_row(row);
        let urgency = match section {
            Section::Attention => 0u8,
            Section::AgentsAndQueue => 1,
            Section::Recent => 2,
        };
        let prio_rank = match row.priority_label.as_deref() {
            Some("!") => 0u8,
            Some("P0") => 1,
            Some("P1") => 2,
            Some("P2") => 3,
            Some("P3") => 4,
            _ => 5,
        };
        (urgency, prio_rank)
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

fn render_event_summary(out: &mut String, snapshot: &Snapshot) {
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
            .filter(|p| p.outcome == "failed" || !p.errors.is_empty() || p.failed_wakeup)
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
        if deferred > 0 {
            parts.push(format!("{deferred} deferred"));
        }
        sections.push(("Passes".to_owned(), parts.join(", ")));
    }

    if let Some(state) = &snapshot.state {
        let recent = &state.planning().session_events.recent_events;
        if !recent.is_empty() {
            let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
            for event in recent {
                *by_kind.entry(event.kind.as_str().to_owned()).or_default() += 1;
            }
            let detail = by_kind
                .into_iter()
                .map(|(kind, count)| format!("{count} {kind}"))
                .collect::<Vec<_>>()
                .join(", ");
            sections.push((
                "Session".to_owned(),
                format!("{} event(s) ({detail})", recent.len()),
            ));
        }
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
            super::pipeline_webhooks::status_delivery_summary(&snapshot.deliveries),
        ));
    }

    if !snapshot.blocked_webhooks.is_empty() {
        sections.push((
            "Blocked".to_owned(),
            super::pipeline_webhooks::status_blocked_summary(&snapshot.blocked_webhooks),
        ));
    }

    if let Some(report) = snapshot
        .observations
        .worktree_overlaps
        .as_ref()
        .filter(|r| r.enabled && (!r.advisories.is_empty() || !r.coverage_gaps.is_empty()))
    {
        let mut parts = Vec::new();
        if !report.advisories.is_empty() {
            parts.push(format!("{} pair advisory(ies)", report.advisories.len()));
        }
        if !report.coverage_gaps.is_empty() {
            parts.push(format!("{} coverage gap(s)", report.coverage_gaps.len()));
        }
        sections.push(("Overlaps".to_owned(), parts.join(", ")));
    }

    if let Some(report) = snapshot
        .observations
        .loop_warnings
        .as_ref()
        .filter(|r| r.enabled && !r.active_warnings.is_empty())
    {
        sections.push((
            "Loops".to_owned(),
            format!("{} active warning(s)", report.active_warnings.len()),
        ));
    }

    if let Some(state) = &snapshot.state {
        let mut by_outcome: BTreeMap<String, usize> = BTreeMap::new();
        for record in state.cleanups() {
            for event in &record.events {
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
