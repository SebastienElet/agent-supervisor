use std::fmt::Write as _;

use agent_supervisor_planning::ProviderPoolStatus;
use ratatui::{
    style::{Color, Modifier, Style},
    symbols::merge::MergeStrategy,
    text::Line,
    widgets::{Block, BorderType, Padding},
};

pub(super) const MAX_HUMAN_DECISION_ID_LEN: usize = 16;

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

pub(super) fn terminal_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

pub(super) fn human_duration(seconds: u64) -> String {
    if seconds >= 86_400 {
        let days = seconds.div_euclid(86_400);
        let hours = seconds.rem_euclid(86_400).div_euclid(3600);
        if hours > 0 {
            format!("{days}d{hours:02}h")
        } else {
            format!("{days}d")
        }
    } else if seconds >= 3600 {
        let hours = seconds.div_euclid(3600);
        let minutes = seconds.rem_euclid(3600).div_euclid(60);
        if minutes > 0 {
            format!("{hours}h{minutes:02}m")
        } else {
            format!("{hours}h")
        }
    } else if seconds >= 60 {
        format!("{}m", seconds.div_euclid(60))
    } else {
        format!("{seconds}s")
    }
}

pub(super) fn humanize_summary_text(text: &str) -> String {
    let mut out = terminal_text(text);
    if let Some(start) = out.find("(threshold ")
        && let Some(end_rel) = out[start..].find("s)")
    {
        let num_str = &out[start + "(threshold ".len()..start + end_rel];
        if let Ok(secs) = num_str.parse::<u64>() {
            let replacement = format!("(threshold {})", human_duration(secs));
            out.replace_range(start..start + end_rel + 2, &replacement);
        }
    }
    if let Some(pos) = out.find("since ") {
        let rest = &out[pos + 6..];
        if rest.len() >= 20
            && rest.as_bytes().get(4) == Some(&b'-')
            && rest.as_bytes().get(10) == Some(&b'T')
            && rest.as_bytes().get(19) == Some(&b'Z')
        {
            let hhmm = &rest[11..16];
            out.replace_range(pos + 6..pos + 26, &format!("{hhmm} UTC"));
        }
    }
    out
}

pub(super) fn clock_time(timestamp: &str) -> String {
    let bytes = timestamp.as_bytes();
    if bytes.len() >= 19
        && bytes.get(10).copied() == Some(b'T')
        && let Some(slice) = timestamp.get(11..19)
    {
        return slice.to_owned();
    }
    terminal_text(timestamp)
}

pub(super) fn short_clock(timestamp: &str) -> String {
    clock_time(timestamp).chars().take(5).collect()
}

pub(super) fn truncate(text: &str, max_chars: usize) -> String {
    let clean = terminal_text(text);
    if max_chars == 0 {
        return String::new();
    }
    let count = clean.chars().count();
    if count <= max_chars {
        return clean;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = clean.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

pub(super) fn short_work_id(raw: &str, multi_repo: bool) -> String {
    let normalized = normalize_work_key(raw);
    if let Some((repo_part, num)) = normalized.rsplit_once('#')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        if multi_repo {
            let repo_name = repo_part
                .rsplit_once('/')
                .map_or(repo_part, |(_, name)| name);
            return format!("{repo_name}#{num}");
        }
        return format!("#{num}");
    }
    if let Some(terminal) = normalized.strip_prefix("herdr:") {
        if let Some((_, tid)) = terminal.rsplit_once("terminal=") {
            return tid.to_owned();
        }
        return terminal.to_owned();
    }
    normalized
}

pub(super) fn truncate_preserving_number(text: &str, max_chars: usize) -> String {
    let clean = terminal_text(text);
    if clean.chars().count() <= max_chars {
        return clean;
    }
    if let Some((prefix, num)) = clean.rsplit_once('#')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        let suffix = format!("#{num}");
        let suffix_len = suffix.chars().count();
        if max_chars > suffix_len + 1 {
            let keep = max_chars - suffix_len - 1;
            let head: String = prefix.chars().take(keep).collect();
            return format!("{head}…{suffix}");
        }
        return suffix;
    }
    truncate(&clean, max_chars)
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
    match status {
        "EXPIRED" | "ERROR" | "BLOCKED" | "AWAITING_HUMAN" | "WORKFLOW_HUMAN"
        | "PROVIDER_OUTAGE" => Color::Red,
        "ARBITRATION" | "SUSPENDED" => Color::Magenta,
        "WATCHING" | "PENDING" | "DEFERRED" | "NEEDS_TRIAGE" | "DEGRADED" | "PAUSED"
        | "PROVIDER_CAPACITY" => Color::Yellow,
        "SENT" | "CLAIMED" | "HANDLED" | "READY" | "SELECTED" | "UPDATED" | "CLEANUP"
        | "ACTIVE_SESSION" => Color::Green,
        _ => Color::Gray,
    }
}

pub(super) fn status_glyph(status: &str) -> &'static str {
    match status {
        "EXPIRED" | "ERROR" | "BLOCKED" | "AWAITING_HUMAN" | "WORKFLOW_HUMAN"
        | "PROVIDER_OUTAGE" | "WATCHING" => "▲",
        "ARBITRATION" | "SUSPENDED" => "◆",
        "PENDING" | "DEFERRED" | "NEEDS_TRIAGE" | "DEGRADED" | "PAUSED" | "PROVIDER_CAPACITY" => {
            "◌"
        }
        "SENT" | "CLAIMED" | "READY" | "SELECTED" | "UPDATED" | "ACTIVE_SESSION" => "●",
        "CLEANUP" | "HANDLED" => "✓",
        _ => "·",
    }
}

pub(super) fn compact_status(status: &str) -> &str {
    match status {
        "ARBITRATION" => "ARBIT",
        "AWAITING_HUMAN" | "WORKFLOW_HUMAN" => "HUMAN",
        "DEFERRED" => "DEFER",
        "WATCHING" => "WATCH",
        "OBSERVED" => "OBSRV",
        "NEEDS_TRIAGE" => "TRIAGE",
        "SUSPENDED" => "SUSP",
        "SELECTED" => "READY",
        "PROVIDER_OUTAGE" => "OUTAGE",
        "PROVIDER_CAPACITY" => "POOL",
        "EXCLUDED" => "EXCL",
        "ACTIVE_SESSION" => "ACTIVE",
        "WAITING_FOR_CI" => "WAIT_CI",
        "WORKFLOW_WAIT" => "WAIT",
        "WAIT_DEPENDENCY" | "DEPENDENCY_OPEN" => "WAIT_DEP",
        "DEPENDENCY_CONFIRMATION" => "DEP?",
        "RUNNING_DEPENDENCY_CONFLICT" => "CONFL",
        "REPOSITORY_CAPACITY" => "REPOCAP",
        "OPEN_TASK_CAPACITY" => "OPENCAP",
        "ACTIVE_CAPACITY" => "ACTCAP",
        "PASS_CAPACITY" => "PASSCAP",
        "MANUAL_OVERFLOW" => "MANUAL",
        "NOT_ASSIGNED" => "UNASSGN",
        "NO_AGENT" => "NOAGENT",
        "OBSOLETE" => "OBSOL",
        "HANDLED" => "HANDL",
        "CLEANUP" => "CLEAN",
        other => other,
    }
}

pub(super) fn normalize_work_key(raw: &str) -> String {
    let trimmed = raw
        .strip_prefix("github:")
        .or_else(|| raw.strip_prefix("github_issues:"))
        .or_else(|| raw.strip_prefix("bitbucket:"))
        .or_else(|| raw.strip_prefix("gitlab:"))
        .or_else(|| raw.strip_prefix("gitlab_issues:"))
        .or_else(|| raw.strip_prefix("linear:"))
        .unwrap_or(raw);
    trimmed.to_owned()
}
