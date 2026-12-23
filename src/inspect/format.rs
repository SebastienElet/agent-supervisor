use ratatui::style::Color;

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
    format!("[{}{}]", "#".repeat(filled), ".".repeat(empty))
}

pub(super) fn status_color(status: &str) -> Color {
    match status {
        "EXPIRED" | "ERROR" | "ARBITRATION" | "SUSPENDED" | "BLOCKED" | "AWAITING_HUMAN"
        | "PROVIDER_OUTAGE" => Color::Red,
        "WATCHING" | "PENDING" | "DEFERRED" | "OVERLAP" | "ADVISORY" | "WARNING"
        | "NEEDS_TRIAGE" | "DEGRADED" | "PAUSED" | "PROVIDER_CAPACITY" => Color::Yellow,
        "SENT" | "CLAIMED" | "HANDLED" | "READY" | "SELECTED" | "UPDATED" => Color::Green,
        _ => Color::Gray,
    }
}

pub(super) fn status_glyph(status: &str) -> &'static str {
    match status {
        "EXPIRED" | "ERROR" | "ARBITRATION" | "SUSPENDED" | "BLOCKED" | "AWAITING_HUMAN"
        | "PROVIDER_OUTAGE" => "!",
        "WATCHING" | "PENDING" | "DEFERRED" | "OVERLAP" | "ADVISORY" | "WARNING"
        | "NEEDS_TRIAGE" | "DEGRADED" | "PAUSED" | "PROVIDER_CAPACITY" => "▲",
        "SENT" | "CLAIMED" | "HANDLED" | "READY" | "SELECTED" | "UPDATED" => "●",
        _ => "○",
    }
}

pub(super) fn compact_status(status: &str) -> &str {
    match status {
        "ARBITRATION" => "ARBITR",
        "AWAITING_HUMAN" => "HUMAN",
        "DEFERRED" => "DEFER",
        "WATCHING" => "WATCH",
        "OBSERVED" => "OBSRV",
        "NEEDS_TRIAGE" => "TRIAGE",
        "SUSPENDED" => "SUSP",
        "ADVISORY" => "ADVIS",
        "OVERLAP" => "OVRLP",
        "WARNING" => "WARN",
        "SELECTED" => "READY",
        "PROVIDER_OUTAGE" => "OUTAGE",
        "PROVIDER_CAPACITY" => "POOL",
        "EXCLUDED" => "EXCL",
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
