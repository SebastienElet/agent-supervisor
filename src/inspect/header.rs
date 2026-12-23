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
    format::{clock_time, human_duration, short_clock, terminal_text},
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
    let spans = if narrow {
        narrow_spans(snapshot)
    } else {
        wide_spans(snapshot)
    };
    let mut sub_lines = provider_pool_lines(snapshot);
    if let Some(outcome_line) = super::metrics::compact_header_line(snapshot, narrow) {
        sub_lines.push(outcome_line);
    }
    if sub_lines.is_empty() || area.height <= 1 {
        let bar = Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::DarkGray));
        frame.render_widget(bar, area);
        return;
    }
    let [bar_area, sub_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::DarkGray)),
        bar_area,
    );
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
    errors: usize,
    warnings: usize,
    review_wait_secs: u64,
    last_pass: Option<String>,
    next_pass_in: String,
    self_update_alert: Option<(Color, String)>,
}

impl BarMetrics {
    fn from_snapshot(snapshot: &Snapshot) -> Self {
        let mode = snapshot
            .status
            .get("mode")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("live")
            .to_owned();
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
            .any(|item| item.reason == Reason::Degraded)
            || snapshot
                .observations
                .passes
                .last()
                .is_some_and(|pass| pass.outcome == "failed");
        let incidents = snapshot
            .status
            .pointer("/metrics/incidents/distinct_incidents")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
        let incident_blocked_secs = snapshot
            .status
            .pointer("/metrics/incidents/blocked_seconds")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
        let errors = snapshot
            .pipeline
            .iter()
            .filter(|row| {
                matches!(
                    row.status.as_str(),
                    "ERROR" | "EXPIRED" | "AWAITING_HUMAN" | "PROVIDER_OUTAGE"
                )
            })
            .count();
        let warnings = snapshot
            .pipeline
            .iter()
            .filter(|row| {
                matches!(
                    row.status.as_str(),
                    "WARNING" | "OVERLAP" | "ADVISORY" | "WATCHING"
                )
            })
            .count();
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
        let last_pass = snapshot
            .status
            .get("last_pass")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let next_pass_in = snapshot
            .status
            .get("next_pass_in")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("--:--")
            .to_owned();
        let self_update_alert = extract_self_update_alert(snapshot);

        Self {
            mode,
            paused,
            initialized,
            degraded,
            active_used: snapshot.planned.capacity.active.used,
            active_limit: snapshot.planned.capacity.active.limit,
            manual: snapshot.planned.capacity.manual,
            open_used: snapshot.planned.capacity.open.used,
            open_limit: snapshot.planned.capacity.open.limit,
            wakeups_used: snapshot.planned.capacity.wakeups.used,
            wakeups_limit: snapshot.planned.capacity.wakeups.limit,
            incidents,
            incident_blocked_secs,
            errors,
            warnings,
            review_wait_secs,
            last_pass,
            next_pass_in,
            self_update_alert,
        }
    }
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

fn mode_span(metrics: &BarMetrics, narrow: bool) -> Span<'static> {
    let is_dry = metrics.mode == "dry_run";
    let (label, color) = match (metrics.paused, is_dry, narrow) {
        (true, true, true) => ("DRY·PAUSED", Color::Red),
        (true, true, false) => (" DRY-RUN·PAUSED ", Color::Red),
        (true, false, true) => ("PAUSED", Color::Red),
        (true, false, false) => (" PAUSED ", Color::Red),
        (false, true, true) => ("DRY", Color::Yellow),
        (false, true, false) => (" DRY-RUN ", Color::Yellow),
        (false, false, true) => ("LIVE", Color::Green),
        (false, false, false) => (" LIVE ", Color::Green),
    };
    Span::styled(
        label,
        Style::default()
            .fg(Color::Black)
            .bg(color)
            .add_modifier(Modifier::BOLD),
    )
}

fn wide_spans(snapshot: &Snapshot) -> Vec<Span<'static>> {
    let m = BarMetrics::from_snapshot(snapshot);
    let mut spans = vec![mode_span(&m, false)];
    if !m.initialized {
        spans.push(Span::raw(" "));
        spans.push(Span::styled("UNINIT", Style::default().fg(Color::Yellow)));
    }
    if m.degraded {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            "DEGRADED",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(
        format!(
            "  ACTIVE {}/{}  MANUAL {}  OPEN {}/{}  WAKEUPS {}/{}",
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
        let label = if m.incident_blocked_secs > 0 {
            format!(
                "  INC {} ({})",
                m.incidents,
                human_duration(m.incident_blocked_secs)
            )
        } else {
            format!("  INC {}", m.incidents)
        };
        spans.push(Span::styled(
            label,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    if m.errors > 0 {
        spans.push(Span::styled(
            format!("  ERR {}", m.errors),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    if m.warnings > 0 {
        spans.push(Span::styled(
            format!("  WARN {}", m.warnings),
            Style::default().fg(Color::Yellow),
        ));
    }
    if m.review_wait_secs > 0 {
        spans.push(Span::styled(
            format!("  WAIT {}", human_duration(m.review_wait_secs)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if let Some((color, label)) = m.self_update_alert {
        spans.push(Span::styled(
            format!("  {label}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    let pass_clock = m
        .last_pass
        .as_deref()
        .map_or_else(|| "--:--:--".to_owned(), clock_time);
    spans.push(Span::styled(
        format!("  PASS {pass_clock}  NEXT {}", m.next_pass_in),
        Style::default().fg(Color::Cyan),
    ));
    spans
}

fn narrow_spans(snapshot: &Snapshot) -> Vec<Span<'static>> {
    let m = BarMetrics::from_snapshot(snapshot);
    let mut spans = vec![mode_span(&m, true)];
    if !m.initialized {
        spans.push(Span::styled(" UNINIT", Style::default().fg(Color::Yellow)));
    }
    if m.degraded {
        spans.push(Span::styled(" DEGR", Style::default().fg(Color::Yellow)));
    }
    spans.push(Span::styled(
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
        spans.push(Span::styled(
            format!(" I:{}", m.incidents),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    if m.errors > 0 {
        spans.push(Span::styled(
            format!(" E:{}", m.errors),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    if m.warnings > 0 {
        spans.push(Span::styled(
            format!(" !{}", m.warnings),
            Style::default().fg(Color::Yellow),
        ));
    }
    if m.review_wait_secs > 0 {
        spans.push(Span::styled(
            format!(" R:{}", human_duration(m.review_wait_secs)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if let Some((color, _)) = m.self_update_alert {
        spans.push(Span::styled(
            " UPD!",
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }
    let pass_clock = m
        .last_pass
        .as_deref()
        .map_or_else(|| "--:--".to_owned(), short_clock);
    spans.push(Span::styled(
        format!(" P:{pass_clock} N:{}", m.next_pass_in),
        Style::default().fg(Color::Cyan),
    ));
    spans
}
