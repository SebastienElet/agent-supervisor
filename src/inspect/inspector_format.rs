use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use super::format::terminal_text;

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
