mod sections;

use std::fmt::Write as _;

use agent_supervisor_domain::build_id_label;
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::self_update::SelfUpdateStatus;

use super::{
    Snapshot,
    format::{
        append_provider_pool_details, capacity_bar, human_duration, provider_pool_circuit,
        provider_pool_usage, terminal_text,
    },
    rail, self_update,
};

pub(super) fn render(snapshot: &Snapshot) -> String {
    let mut out = String::new();
    render_kpi(&mut out, snapshot);
    out.push('\n');
    sections::render_items_table(&mut out, snapshot);
    out.push('\n');
    sections::render_event_summary(&mut out, snapshot);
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
    render_status_build(out, &snapshot.status);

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

    render_activity(out, snapshot);
    render_provider_pools(out, snapshot);
}

fn render_activity(out: &mut String, snapshot: &Snapshot) {
    let passes = snapshot.observations.passes.len();
    let pass_errors = snapshot
        .observations
        .passes
        .iter()
        .filter(|pass| pass.is_failed())
        .count();
    let pass_partials = snapshot
        .observations
        .passes
        .iter()
        .filter(|pass| pass.is_partial())
        .count();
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

    let activity_passes = if pass_partials > 0 {
        format!("passes {passes} ({pass_errors} err, {pass_partials} partial)")
    } else {
        format!("passes {passes} ({pass_errors} err)")
    };
    let _ = writeln!(
        out,
        "Activity   {activity_passes} · webhooks {webhooks} ({failed_wakeups} fail) · cleanups {cleanups}"
    );
}

fn render_status_build(out: &mut String, status: &serde_json::Value) {
    let version = status
        .pointer("/build/version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(agent_supervisor_domain::PACKAGE_VERSION);
    let build_label = build_id_label(
        status
            .pointer("/build/build_id")
            .and_then(serde_json::Value::as_str),
    );
    let _ = writeln!(out, "Build      {version} (build {build_label})");
}

fn render_provider_pools(out: &mut String, snapshot: &Snapshot) {
    for (name, pool) in &snapshot.planned.capacity.provider_pools {
        let mut line = format!(
            "Pool       {name} {} {}",
            provider_pool_usage(pool),
            provider_pool_circuit(pool)
        );
        append_provider_pool_details(&mut line, pool, "next retry ", false);
        let _ = writeln!(out, "{line}");
    }
}

fn collect_alerts(snapshot: &Snapshot) -> Vec<String> {
    let mut alerts = Vec::new();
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
