mod text;

use std::fmt::Write as _;

use agent_supervisor_planning::ProviderPoolStatus;
use ratatui::{
    style::{Color, Modifier, Style},
    symbols::merge::MergeStrategy,
    text::Line,
    widgets::{Block, BorderType, Padding},
};

pub(super) use text::{
    clock_time, human_duration, humanize_summary_text, short_clock, short_work_id, terminal_text,
    truncate, truncate_preserving_number,
};

pub(super) const MAX_HUMAN_DECISION_ID_LEN: usize = 16;

const STATUS_STYLES: &[(&str, Color, &str)] = &[
    ("EXPIRED", Color::Red, "▲"),
    ("ERROR", Color::Red, "▲"),
    ("BLOCKED", Color::Red, "▲"),
    ("AWAITING_HUMAN", Color::Red, "▲"),
    ("WORKFLOW_HUMAN", Color::Red, "▲"),
    ("PROVIDER_OUTAGE", Color::Red, "▲"),
    ("WATCHING", Color::Yellow, "▲"),
    ("ARBITRATION", Color::Magenta, "◆"),
    ("SUSPENDED", Color::Magenta, "◆"),
    ("PENDING", Color::Yellow, "◌"),
    ("DEFERRED", Color::Yellow, "◌"),
    ("PARTIAL", Color::Yellow, "◐"),
    ("NEEDS_TRIAGE", Color::Yellow, "◌"),
    ("DEGRADED", Color::Yellow, "◌"),
    ("PAUSED", Color::Yellow, "◌"),
    ("PROVIDER_CAPACITY", Color::Yellow, "◌"),
    ("SENT", Color::Green, "●"),
    ("CLAIMED", Color::Green, "●"),
    ("READY", Color::Green, "●"),
    ("SELECTED", Color::Green, "●"),
    ("UPDATED", Color::Green, "●"),
    ("ACTIVE_SESSION", Color::Green, "●"),
    ("CLEANUP", Color::Green, "✓"),
    ("HANDLED", Color::Green, "✓"),
];

const COMPACT_STATUS_LABELS: &[(&str, &str)] = &[
    ("ARBITRATION", "ARBIT"),
    ("AWAITING_HUMAN", "HUMAN"),
    ("WORKFLOW_HUMAN", "HUMAN"),
    ("DEFERRED", "DEFER"),
    ("PARTIAL", "PART"),
    ("WATCHING", "WATCH"),
    ("OBSERVED", "OBSRV"),
    ("NEEDS_TRIAGE", "TRIAGE"),
    ("SUSPENDED", "SUSP"),
    ("SELECTED", "READY"),
    ("PROVIDER_OUTAGE", "OUTAGE"),
    ("PROVIDER_CAPACITY", "POOL"),
    ("EXCLUDED", "EXCL"),
    ("ACTIVE_SESSION", "ACTIVE"),
    ("WAITING_FOR_CI", "WAIT_CI"),
    ("WORKFLOW_WAIT", "WAIT"),
    ("WAIT_DEPENDENCY", "WAIT_DEP"),
    ("DEPENDENCY_OPEN", "WAIT_DEP"),
    ("DEPENDENCY_CONFIRMATION", "DEP?"),
    ("RUNNING_DEPENDENCY_CONFLICT", "CONFL"),
    ("REPOSITORY_CAPACITY", "REPOCAP"),
    ("OPEN_TASK_CAPACITY", "OPENCAP"),
    ("ACTIVE_CAPACITY", "ACTCAP"),
    ("PASS_CAPACITY", "PASSCAP"),
    ("MANUAL_OVERFLOW", "MANUAL"),
    ("NOT_ASSIGNED", "UNASSGN"),
    ("NO_AGENT", "NOAGENT"),
    ("OBSOLETE", "OBSOL"),
    ("HANDLED", "HANDL"),
    ("CLEANUP", "CLEAN"),
];

const WORK_KEY_PREFIXES: &[&str] = &[
    "github:",
    "github_issues:",
    "bitbucket:",
    "gitlab:",
    "gitlab_issues:",
    "linear:",
];

pub(super) fn selection_style() -> Style {
    Style::default().bg(Color::Rgb(31, 51, 77)).fg(Color::White)
}

pub(super) fn panel_title(title: String) -> Line<'static> {
    Line::styled(
        title,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
}

pub(super) fn panel_block(title: Line<'static>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .padding(Padding::horizontal(1))
        .title(title)
}

pub(super) fn merged_panel_block(title: Line<'static>) -> Block<'static> {
    panel_block(title).merge_borders(MergeStrategy::Fuzzy)
}

pub(super) const fn provider_pool_circuit(pool: &ProviderPoolStatus) -> &str {
    if pool.probe_ready {
        "probe_ready"
    } else {
        pool.circuit.as_str()
    }
}

pub(super) fn provider_pool_usage(pool: &ProviderPoolStatus) -> String {
    pool.limit.map_or_else(
        || format!("{}/-", pool.used),
        |limit| format!("{}/{limit}", pool.used),
    )
}

pub(super) fn append_provider_pool_details(
    line: &mut String,
    pool: &ProviderPoolStatus,
    next_retry_prefix: &str,
    include_probe: bool,
) {
    if let Some(reason) = &pool.reason {
        let _ = write!(line, " reason={reason}");
    }
    if let Some(next_retry) = &pool.next_retry_at {
        let _ = write!(line, " {next_retry_prefix}{next_retry}");
    }
    if include_probe && let Some(probe) = &pool.probe_work_id {
        let _ = write!(line, " probe={probe}");
    }
}

pub(super) fn is_human_decision_id(id: &str) -> bool {
    id.chars().count() <= MAX_HUMAN_DECISION_ID_LEN
}

pub(super) fn capacity_bar(used: usize, limit: usize, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let filled = if limit == 0 {
        0
    } else {
        used.min(limit)
            .saturating_mul(width)
            .div_euclid(limit)
            .min(width)
    };
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

pub(super) fn status_color(status: &str) -> Color {
    STATUS_STYLES
        .iter()
        .find_map(|&(key, color, _)| (key == status).then_some(color))
        .unwrap_or(Color::Gray)
}

pub(super) fn status_glyph(status: &str) -> &'static str {
    STATUS_STYLES
        .iter()
        .find_map(|&(key, _, glyph)| (key == status).then_some(glyph))
        .unwrap_or("·")
}

pub(super) fn compact_status(status: &str) -> &str {
    COMPACT_STATUS_LABELS
        .iter()
        .find_map(|&(key, short)| (key == status).then_some(short))
        .unwrap_or(status)
}

pub(super) fn normalize_work_key(raw: &str) -> String {
    WORK_KEY_PREFIXES
        .iter()
        .find_map(|prefix| raw.strip_prefix(prefix))
        .unwrap_or(raw)
        .to_owned()
}
