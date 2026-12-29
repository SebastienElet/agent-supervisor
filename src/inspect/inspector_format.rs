use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::{
    Snapshot,
    format::terminal_text,
    inspector::{InspectorMode, append_degraded_notice},
};

pub(super) fn inspector_title(mode: InspectorMode) -> Line<'static> {
    let active = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(Color::DarkGray);
    let (d, r, a) = match mode {
        InspectorMode::Detail => (
            Span::styled("[Detail]", active),
            Span::styled("  ? Rules  ", muted),
            Span::styled("a Arbitrate ", muted),
        ),
        InspectorMode::Rules => (
            Span::styled("Detail  ", muted),
            Span::styled("[? Rules]", active),
            Span::styled("  a Arbitrate ", muted),
        ),
        InspectorMode::Arbitrate => (
            Span::styled("Detail   ", muted),
            Span::styled("? Rules  ", muted),
            Span::styled("[a Arbitrate] ", active),
        ),
    };
    Line::from(vec![
        Span::styled(
            " Inspector │ ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        d,
        r,
        a,
    ])
}

pub(super) fn render_overlay_lines(
    mode: InspectorMode,
    overlay_text: Option<&str>,
) -> Vec<Line<'static>> {
    let hint = match mode {
        InspectorMode::Rules => "Esc/? return to Detail · PgUp/PgDn scroll",
        InspectorMode::Arbitrate => {
            "Enter join · i ignore · r relaunch · A answer review · Esc return to Detail · PgUp/PgDn scroll"
        }
        InspectorMode::Detail => "",
    };
    let mut lines = vec![
        Line::styled(hint, Style::default().fg(Color::Cyan)),
        Line::raw(""),
    ];
    let body = overlay_text.unwrap_or("Select a work item to inspect rules or arbitration.");
    for line in body.lines() {
        let style = if line.starts_with("Arbitration:") {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else if line.contains(" <- ") {
            Style::default().fg(Color::Green)
        } else {
            Style::default()
        };
        lines.push(Line::styled(terminal_text(line), style));
    }
    lines
}

pub(super) fn empty_inspector_lines(snapshot: &Snapshot, filter: &str) -> Vec<Line<'static>> {
    let initialized = snapshot
        .status
        .get("initialized")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let mut lines = Vec::new();
    if !filter.trim().is_empty() {
        lines.push(Line::styled(
            format!(
                "No items match filter \"{}\".",
                terminal_text(filter.trim())
            ),
            Style::default().fg(Color::Yellow),
        ));
        lines.push(Line::styled(
            "Press Esc to clear the active filter.",
            Style::default().fg(Color::Gray),
        ));
    } else if !initialized {
        lines.push(Line::styled(
            "State is not initialized yet.",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(
            "Run a pass (`agent-supervisor run` or press `f`) to collect sources and populate the console.",
        ));
    } else {
        lines.push(Line::styled(
            "No matching items in this view.",
            Style::default().fg(Color::Gray),
        ));
        lines.push(Line::styled(
            "Press 3 for All, 4 for Queue, or t for Global Activity.",
            Style::default().fg(Color::DarkGray),
        ));
    }
    append_degraded_notice(&mut lines, snapshot);
    lines
}

pub(super) fn pill(text: &str, color: Color) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::default()
            .fg(Color::Black)
            .bg(color)
            .add_modifier(Modifier::BOLD),
    )
}

pub(super) fn divider_line(width: usize) -> Line<'static> {
    Line::styled(
        "─".repeat(width.max(12)),
        Style::default().fg(Color::DarkGray),
    )
}

pub(super) fn push_styled_detail_line(lines: &mut Vec<Line<'static>>, raw: &str) {
    let clean = terminal_text(raw);
    if clean.len() > 14 {
        let (prefix, rest) = clean.split_at(14);
        let trimmed_key = prefix.trim_end();
        if !trimmed_key.is_empty()
            && !trimmed_key.starts_with(' ')
            && prefix.ends_with("  ")
            && !rest.trim().is_empty()
        {
            let value = rest.trim_start();
            if let Some((head, skipped)) = value.split_once("; skipped ") {
                lines.push(kv_line(trimmed_key, head));
                for entry in skipped.trim_end_matches(')').split(", ") {
                    lines.push(kv_line("", &format!("skipped {entry}")));
                }
                return;
            }
            lines.push(kv_line(trimmed_key, value));
            return;
        }
    }
    lines.push(Line::raw(clean));
}

pub(super) fn kv_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<10}"), Style::default().fg(Color::DarkGray)),
        Span::raw(terminal_text(value)),
    ])
}

pub(super) fn push_value_lines(lines: &mut Vec<Line<'static>>, label: &str, value: &str) {
    let clean = terminal_text(value);
    if let Some((head, skipped)) = clean.split_once("; skipped ") {
        lines.push(kv_line(label, head));
        for entry in skipped.trim_end_matches(')').split(", ") {
            lines.push(kv_line("", &format!("skipped {entry}")));
        }
    } else if clean.chars().count() > 54 {
        lines.push(Line::styled(
            format!("{label}:"),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::raw(clean));
    } else {
        lines.push(kv_line(label, &clean));
    }
}
