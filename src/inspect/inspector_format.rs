use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use super::{
    Snapshot,
    format::{normalize_work_key, terminal_text},
    pipeline::PipelineRow,
};

pub(super) fn related_overlap_callout(row: &PipelineRow, snapshot: &Snapshot) -> Option<String> {
    if matches!(row.status.as_str(), "OVERLAP" | "ADVISORY") {
        return None;
    }
    let work_key = normalize_work_key(row.work_id.as_deref()?);
    let report = snapshot
        .observations
        .worktree_overlaps
        .as_ref()
        .filter(|r| r.enabled)?;
    let advisory = report.advisories.iter().find(|adv| {
        [&adv.left, &adv.right].iter().any(|side| {
            side.issue_key
                .as_deref()
                .is_some_and(|k| normalize_work_key(k) == work_key)
        })
    })?;
    let other = if advisory
        .left
        .issue_key
        .as_deref()
        .is_some_and(|k| normalize_work_key(k) == work_key)
    {
        &advisory.right
    } else {
        &advisory.left
    };
    let peer = other
        .issue_key
        .as_deref()
        .and_then(|k| k.rsplit_once('#').map(|(_, n)| format!("#{n}")))
        .unwrap_or_else(|| other.workspace_id.clone());
    let first_path = advisory
        .paths
        .first()
        .map(|p| p.path.as_str())
        .unwrap_or_default();
    if first_path.is_empty() {
        Some(format!("! {} with {peer}", advisory.severity.label()))
    } else {
        Some(format!(
            "! {} with {peer} ({first_path})",
            advisory.severity.label()
        ))
    }
}

pub(super) fn related_loop_callout(row: &PipelineRow, snapshot: &Snapshot) -> Option<String> {
    if row.status == "WARNING" {
        return None;
    }
    let work_key = normalize_work_key(row.work_id.as_deref()?);
    let report = snapshot
        .observations
        .loop_warnings
        .as_ref()
        .filter(|r| r.enabled)?;
    let warning = report.active_warnings.iter().find(|w| {
        w.task
            .as_deref()
            .is_some_and(|t| normalize_work_key(t) == work_key)
    })?;
    let linked = if warning.confirmed_incident.is_some() {
        " · Warning only · linked incident"
    } else {
        " · Warning only"
    };
    Some(format!(
        "! {} ({}/{}){linked}",
        warning.kind.label(),
        warning.count,
        warning.threshold
    ))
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
