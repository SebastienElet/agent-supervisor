use std::fmt::Write as _;

use super::{Snapshot, terminal_text};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

pub(super) fn status_color(status: &str) -> Color {
    match status {
        "EXPIRED" | "ERROR" => Color::Red,
        "WATCHING" | "PENDING" | "DEFERRED" | "OVERLAP" | "ADVISORY" | "WARNING" => Color::Yellow,
        "SENT" | "CLAIMED" | "HANDLED" => Color::Green,
        _ => Color::Gray,
    }
}

pub(super) fn render(frame: &mut Frame<'_>, header: Rect, snapshot: &Snapshot, message: &str) {
    let count = |status: &str| {
        snapshot
            .decisions
            .iter()
            .filter(|decision| decision.status == status)
            .count()
    };
    let watching = snapshot
        .pipeline
        .iter()
        .filter(|row| row.status == "WATCHING")
        .count();
    let cyan = Style::default().fg(Color::Cyan);
    frame.render_widget(
        Paragraph::new([vec![
            Line::from(vec![
                Span::styled(
                    " AGENT SUPERVISOR  /  Pipeline",
                    cyan.add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "   {}   paused={}   last pass={}",
                    snapshot
                        .status
                        .get("mode")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown"),
                    snapshot
                        .status
                        .get("paused")
                        .unwrap_or(&serde_json::Value::Null),
                    snapshot
                        .status
                        .get("last_pass")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                )),
            ]),
            Line::from(format!(
                " Watching {watching}    Pending {}    Sent {}    Claimed {}    Expired {}    Handled {}",
                count("pending"),
                count("sent"),
                count("claimed"),
                count("expired"),
                count("handled")
            )),
            Line::from(format!(" ACTIVE {}/{}   MANUAL {}   OPEN {}/{}   WAKEUPS {}/{}   NEXT {}",
                snapshot.planned.capacity.active.used, snapshot.planned.capacity.active.limit,
                snapshot.planned.capacity.manual,
                snapshot.planned.capacity.open.used, snapshot.planned.capacity.open.limit,
                snapshot.planned.capacity.wakeups.used, snapshot.planned.capacity.wakeups.limit,
                snapshot.status.get("next_pass_in").and_then(serde_json::Value::as_str).unwrap_or("--:--"))),
            Line::from(format!(" Review wait {}s   PRs reviewed then merged {}",
                snapshot.status.pointer("/metrics/review_wait").and_then(serde_json::Value::as_array).and_then(|waits| waits.iter().filter_map(|wait| wait.get("seconds").and_then(serde_json::Value::as_u64)).max()).unwrap_or_default(),
                snapshot.status.pointer("/metrics/reviewed_then_merged").and_then(serde_json::Value::as_u64).unwrap_or_default())),
            Line::from(format!(" {}", terminal_text(message))),
        ], provider_pool_lines(snapshot), incident_lines(snapshot), self_update_lines(snapshot)].concat()),
        header,
    );
}

fn provider_pool_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    snapshot
        .planned
        .capacity
        .provider_pools
        .iter()
        .take(3)
        .map(|(name, pool)| {
            let limit = pool
                .limit
                .map_or_else(|| "-".to_owned(), |value| value.to_string());
            let circuit = if pool.probe_ready {
                "probe_ready"
            } else {
                pool.circuit.as_str()
            };
            let mut text = format!(" Pool {name} {}/{limit} {circuit}", pool.used);
            if let Some(reason) = &pool.reason {
                let _ = write!(text, " reason={reason}");
            }
            if let Some(next_retry) = &pool.next_retry_at {
                let _ = write!(text, " next retry {next_retry}");
            }
            if let Some(probe) = &pool.probe_work_id {
                let _ = write!(text, " probe={probe}");
            }
            Line::from(text)
        })
        .collect()
}

fn self_update_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    snapshot
        .self_update
        .as_ref()
        .and_then(super::self_update::header_line)
        .into_iter()
        .collect()
}

fn incident_lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    let metrics = snapshot
        .status
        .pointer("/metrics/incidents")
        .unwrap_or(&serde_json::Value::Null);
    let mut lines = vec![Line::from(format!(
        " Incidents {}   Occurrences {}   Blocked {}s   Recurrences {}",
        metrics["distinct_incidents"].as_u64().unwrap_or_default(),
        metrics["occurrences"].as_u64().unwrap_or_default(),
        metrics["blocked_seconds"].as_u64().unwrap_or_default(),
        metrics["post_deployment_recurrences"]
            .as_u64()
            .unwrap_or_default()
    ))];
    if let Some(versions) = metrics["by_version"].as_object() {
        lines.extend(versions.iter().rev().take(3).map(|(version, stats)| {
            let rate = stats["incidents_per_100_tasks"]
                .as_f64()
                .map_or_else(|| "unknown".into(), |rate| format!("{rate:.2}"));
            Line::from(format!(
                " {version}: {rate}/100 tasks ({} tasks)",
                stats["tasks"].as_u64().unwrap_or_default()
            ))
        }));
    }
    lines
}

pub(super) fn height(snapshot: &Snapshot) -> u16 {
    let self_update_height = u16::from(
        snapshot
            .self_update
            .as_ref()
            .and_then(super::self_update::header_line)
            .is_some(),
    );
    let pool_height =
        u16::try_from(snapshot.planned.capacity.provider_pools.len().min(3)).unwrap_or(3);
    6 + self_update_height
        + pool_height
        + snapshot
            .status
            .pointer("/metrics/incidents/by_version")
            .and_then(serde_json::Value::as_object)
            .map_or(0, |versions| {
                u16::try_from(versions.len().min(3)).unwrap_or(3)
            })
}
