use std::fmt::Write as _;

use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::self_update::SelfUpdateStatus;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{
    Snapshot,
    format::{human_duration, short_clock, terminal_text},
    rail,
};

pub(super) const WIDE_MIN_WIDTH: u16 = 100;

pub(super) fn height(snapshot: &Snapshot) -> u16 {
    let pool_lines =
        u16::try_from(snapshot.planned.capacity.provider_pools.len().min(3)).unwrap_or(3);
    let outcome_lines = u16::from(super::metrics::has_summary(snapshot));
    1 + pool_lines + outcome_lines
}

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, snapshot: &Snapshot) {
    let narrow = area.width < WIDE_MIN_WIDTH;
    let line = if narrow {
        narrow_line(snapshot, usize::from(area.width))
    } else {
        wide_line(snapshot, usize::from(area.width))
    };
    let mut sub_lines = provider_pool_lines(snapshot);
    if let Some(outcome_line) = super::metrics::compact_header_line(snapshot, narrow) {
        sub_lines.push(outcome_line);
    }
    if sub_lines.is_empty() || area.height <= 1 {
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    let [bar_area, sub_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    frame.render_widget(Paragraph::new(line), bar_area);
    frame.render_widget(Paragraph::new(sub_lines), sub_area);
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
            let color = match circuit {
                "open" => Color::Red,
                "half_open" | "probe_ready" => Color::Yellow,
                _ => Color::Cyan,
            };
            Line::styled(terminal_text(&text), Style::default().fg(color))
        })
        .collect()
}

struct BarMetrics {
    mode: String,
    paused: bool,
    initialized: bool,
    degraded: bool,
    active_used: usize,
    active_limit: usize,
    manual: usize,
    open_used: usize,
    open_limit: usize,
    wakeups_used: usize,
    wakeups_limit: usize,
    incidents: u64,
    incident_blocked_secs: u64,
    incident_unobserved_gap_secs: u64,
    errors: usize,
    warnings: usize,
    review_wait_secs: u64,
    last_pass: Option<String>,
    next_pass_in: String,
    self_update_alert: Option<(Color, String)>,
}

impl BarMetrics {
    fn from_snapshot(snapshot: &Snapshot) -> Self {
        let degraded = snapshot
            .planned
            .items
            .iter()
            .any(|item| item.reason == Reason::Degraded)
            || snapshot
                .observations
                .passes
                .last()
                .is_some_and(|pass| pass.outcome == "failed");
        let errors = count_pipeline_statuses(
            snapshot,
            &["ERROR", "EXPIRED", "AWAITING_HUMAN", "PROVIDER_OUTAGE"],
        );
        let warnings =
            count_pipeline_statuses(snapshot, &["WARNING", "OVERLAP", "ADVISORY", "WATCHING"]);
        let review_wait_secs = snapshot
            .status
            .pointer("/metrics/review_wait")
            .and_then(serde_json::Value::as_array)
            .and_then(|waits| {
                waits
                    .iter()
                    .filter_map(|wait| wait.get("seconds").and_then(serde_json::Value::as_u64))
                    .max()
            })
            .unwrap_or_default();

        Self {
            mode: snapshot
                .status
                .get("mode")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("live")
                .to_owned(),
            paused: snapshot
                .status
                .get("paused")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            initialized: snapshot
                .status
                .get("initialized")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            degraded,
            active_used: snapshot.planned.capacity.active.used,
            active_limit: snapshot.planned.capacity.active.limit,
            manual: snapshot.planned.capacity.manual,
            open_used: snapshot.planned.capacity.open.used,
            open_limit: snapshot.planned.capacity.open.limit,
            wakeups_used: snapshot.planned.capacity.wakeups.used,
            wakeups_limit: snapshot.planned.capacity.wakeups.limit,
            incidents: snapshot
                .status
                .pointer("/metrics/incidents/distinct_incidents")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            incident_blocked_secs: snapshot
                .status
                .pointer("/metrics/incidents/blocked_seconds")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            incident_unobserved_gap_secs: snapshot
                .status
                .pointer("/metrics/incidents/unobserved_gap_seconds")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            errors,
            warnings,
            review_wait_secs,
            last_pass: snapshot
                .status
                .get("last_pass")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            next_pass_in: snapshot
                .status
                .get("next_pass_in")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("--:--")
                .to_owned(),
            self_update_alert: extract_self_update_alert(snapshot),
        }
    }
}

fn count_pipeline_statuses(snapshot: &Snapshot, statuses: &[&str]) -> usize {
    snapshot
        .pipeline
        .iter()
        .filter(|row| {
            !row.historical_pass
                && !rail::is_closed_status(&row.status)
                && statuses.contains(&row.status.as_str())
        })
        .count()
}

fn extract_self_update_alert(snapshot: &Snapshot) -> Option<(Color, String)> {
    let update = snapshot.self_update.as_ref()?;
    let (color, fallback) = match update.report.status {
        SelfUpdateStatus::Failed => (Color::Red, "failed"),
        SelfUpdateStatus::Skipped => (Color::Yellow, "skipped"),
        SelfUpdateStatus::UpToDate | SelfUpdateStatus::Updated => return None,
    };
    let reason = update.report.reason.as_deref().unwrap_or(fallback);
    Some((color, format!("UPD:{reason}")))
}

fn mode_spans(metrics: &BarMetrics, narrow: bool) -> Vec<Span<'static>> {
    let is_dry = metrics.mode == "dry_run";
    let (label, color) = match (metrics.paused, is_dry, narrow) {
        (true, true, true) => ("DRY·PAUSED", Color::Red),
        (true, true, false) => ("DRY-RUN·PAUSED", Color::Red),
        (true, false, _) => ("PAUSED", Color::Red),
        (false, true, true) => ("DRY", Color::Yellow),
        (false, true, false) => ("DRY-RUN", Color::Yellow),
        (false, false, _) => ("LIVE", Color::Green),
    };
    let badge = if narrow { " SUP " } else { " SUPERVISOR " };
    vec![
        Span::styled(
            badge,
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("● {label}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]
}

fn metric_pair(spans: &mut Vec<Span<'static>>, label: &str, value: String, value_color: Color) {
    spans.push(Span::styled(
        format!("  {label} "),
        Style::default().fg(Color::DarkGray),
    ));
    spans.push(Span::styled(
        value,
        Style::default()
            .fg(value_color)
            .add_modifier(Modifier::BOLD),
    ));
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}

fn combine_left_right(
    mut left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let used = spans_width(&left) + spans_width(&right);
    let gap = width.saturating_sub(used).max(1);
    left.push(Span::raw(" ".repeat(gap)));
    left.extend(right);
    Line::from(left)
}

fn wide_line(snapshot: &Snapshot, width: usize) -> Line<'static> {
    let m = BarMetrics::from_snapshot(snapshot);
    let mut left = mode_spans(&m, false);
    if !m.initialized {
        left.push(Span::styled("  UNINIT", Style::default().fg(Color::Yellow)));
    }
    if m.degraded {
        left.push(Span::styled(
            "  DEGRADED",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    metric_pair(
        &mut left,
        "ACTIVE",
        format!("{}/{}", m.active_used, m.active_limit),
        Color::White,
    );
    metric_pair(&mut left, "MANUAL", m.manual.to_string(), Color::White);
    metric_pair(
        &mut left,
        "OPEN",
        format!("{}/{}", m.open_used, m.open_limit),
        Color::White,
    );
    metric_pair(
        &mut left,
        "WAKEUPS",
        format!("{}/{}", m.wakeups_used, m.wakeups_limit),
        if m.wakeups_used > 0 {
            Color::Yellow
        } else {
            Color::White
        },
    );
    if m.review_wait_secs > 0 {
        metric_pair(
            &mut left,
            "WAIT",
            human_duration(m.review_wait_secs),
            Color::Yellow,
        );
    }
    if m.incidents > 0 {
        let value = match (m.incident_blocked_secs, m.incident_unobserved_gap_secs) {
            (0, 0) => m.incidents.to_string(),
            (obs, 0) => format!("{} ({} obs)", m.incidents, human_duration(obs)),
            (obs, gap) => format!(
                "{} ({} obs + {} gap)",
                m.incidents,
                human_duration(obs),
                human_duration(gap)
            ),
        };
        metric_pair(&mut left, "INC", value, Color::Magenta);
    }
    if m.errors > 0 {
        metric_pair(&mut left, "ERR", m.errors.to_string(), Color::Red);
    }
    if m.warnings > 0 {
        metric_pair(&mut left, "WARN", m.warnings.to_string(), Color::Yellow);
    }
    if let Some((color, label)) = m.self_update_alert {
        left.push(Span::styled(
            format!("  {label}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }

    let pass_clock = m
        .last_pass
        .as_deref()
        .map_or_else(|| "--:--".to_owned(), short_clock);
    let right = vec![
        Span::styled(
            format!("pass {pass_clock}"),
            Style::default().fg(Color::Gray),
        ),
        Span::raw("  "),
        Span::styled(
            format!("NEXT {}", m.next_pass_in),
            Style::default().fg(Color::Cyan),
        ),
    ];
    combine_left_right(left, right, width)
}

fn narrow_line(snapshot: &Snapshot, width: usize) -> Line<'static> {
    let m = BarMetrics::from_snapshot(snapshot);
    let mut left = mode_spans(&m, true);
    if !m.initialized {
        left.push(Span::styled(" UNINIT", Style::default().fg(Color::Yellow)));
    }
    if m.degraded {
        left.push(Span::styled(" DEGR", Style::default().fg(Color::Yellow)));
    }
    left.push(Span::styled(
        format!(
            " A:{}/{} M:{} O:{}/{} W:{}/{}",
            m.active_used,
            m.active_limit,
            m.manual,
            m.open_used,
            m.open_limit,
            m.wakeups_used,
            m.wakeups_limit
        ),
        Style::default().fg(Color::White),
    ));
    if m.incidents > 0 {
        left.push(Span::styled(
            format!(" I:{}", m.incidents),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if m.errors > 0 {
        left.push(Span::styled(
            format!(" E:{}", m.errors),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    if m.warnings > 0 {
        left.push(Span::styled(
            format!(" !{}", m.warnings),
            Style::default().fg(Color::Yellow),
        ));
    }
    if m.review_wait_secs > 0 {
        left.push(Span::styled(
            format!(" R:{}", human_duration(m.review_wait_secs)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if let Some((color, _)) = m.self_update_alert {
        left.push(Span::styled(
            " UPD!",
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    let pass_clock = m
        .last_pass
        .as_deref()
        .map_or_else(|| "--:--".to_owned(), short_clock);
    let right = vec![
        Span::styled(format!("P:{pass_clock} "), Style::default().fg(Color::Gray)),
        Span::styled(
            format!("N:{}", m.next_pass_in),
            Style::default().fg(Color::Cyan),
        ),
    ];
    combine_left_right(left, right, width)
}
