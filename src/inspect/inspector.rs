use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::plan::PlannedItem;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};

use super::{
    Snapshot,
    format::{clock_time, status_color, status_glyph, terminal_text},
    pipeline::PipelineRow,
    rail,
    timeline::{self, CorrelationKeys, TimelineEntry},
    tui::{RenderState, View},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InspectorMode {
    Detail,
    Rules,
    Arbitrate,
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &Snapshot,
    state: &RenderState<'_>,
) {
    let title = match state.inspector_mode {
        InspectorMode::Detail => " Inspector │ [Detail]  ? Rules  a Arbitrate ",
        InspectorMode::Rules => " Inspector │  Detail  [? Rules]  a Arbitrate ",
        InspectorMode::Arbitrate => " Inspector │  Detail   ? Rules  [a Arbitrate] ",
    };

    let lines = match state.inspector_mode {
        InspectorMode::Rules | InspectorMode::Arbitrate => {
            render_overlay_lines(state.inspector_mode, state.overlay_text)
        }
        InspectorMode::Detail => {
            if state.view == View::Queue {
                let items = rail::filtered_queue(snapshot, state.filter);
                items.get(state.selected).copied().map_or_else(
                    || empty_inspector_lines(snapshot, state.filter),
                    |item| queue_detail_lines(item, snapshot),
                )
            } else {
                let rows = rail::filtered_rows(snapshot, state.view, state.filter);
                rows.get(state.selected).copied().map_or_else(
                    || empty_inspector_lines(snapshot, state.filter),
                    |row| row_detail_lines(row, snapshot),
                )
            }
        }
    };

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((state.scroll, 0))
            .block(Block::bordered().title(title)),
        area,
    );
}

fn render_overlay_lines(mode: InspectorMode, overlay_text: Option<&str>) -> Vec<Line<'static>> {
    let hint = match mode {
        InspectorMode::Rules => "Esc/? return to Detail · PgUp/PgDn scroll",
        InspectorMode::Arbitrate => {
            "Enter join · i ignore · r relaunch · Esc return to Detail · PgUp/PgDn scroll"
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

fn empty_inspector_lines(snapshot: &Snapshot, filter: &str) -> Vec<Line<'static>> {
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

fn row_detail_lines(row: &PipelineRow, snapshot: &Snapshot) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let status_style = Style::default()
        .fg(status_color(&row.status))
        .add_modifier(Modifier::BOLD);
    lines.push(Line::from(vec![
        Span::styled("Status    ", Style::default().fg(Color::Cyan)),
        Span::styled(
            format!(
                "{} {}",
                status_glyph(&row.status),
                terminal_text(&row.status)
            ),
            status_style,
        ),
    ]));
    lines.push(kv_line("Source", &row.origin));
    push_value_lines(&mut lines, "Delivery", &row.delivery);
    if !row.links.is_empty() {
        for (idx, link) in row.links.iter().enumerate() {
            let label = if idx == 0 { "Link" } else { "" };
            lines.push(kv_line(label, link));
        }
    }
    append_degraded_notice(&mut lines, snapshot);
    lines.push(Line::raw(""));
    for detail_line in row.detail.lines() {
        lines.push(Line::raw(terminal_text(detail_line)));
    }
    let keys = CorrelationKeys::for_row(
        row,
        &snapshot.decisions,
        &snapshot.agents,
        snapshot.state.as_ref(),
    );
    let correlated = timeline::correlate(&snapshot.timeline, &keys);
    append_timeline_section(&mut lines, &correlated);
    lines
}

fn queue_detail_lines(item: &PlannedItem, snapshot: &Snapshot) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let status = if item.reason == Reason::Selected {
        "READY"
    } else {
        item.reason.as_str()
    };
    lines.push(Line::from(vec![
        Span::styled("Work      ", Style::default().fg(Color::Cyan)),
        Span::styled(
            terminal_text(&item.candidate.work_id),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Status    ", Style::default().fg(Color::Cyan)),
        Span::styled(
            format!(
                "{} {} ({:?} · {:?})",
                status_glyph(status),
                status,
                item.candidate.kind,
                item.candidate.priority
            ),
            Style::default()
                .fg(status_color(status))
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    push_value_lines(&mut lines, "Reason", &item.explanation);
    if let Some(repo) = &item.candidate.repository {
        lines.push(kv_line("Repo", repo.as_str()));
    }
    if let Some(profile) = &item.profile {
        lines.push(kv_line("Profile", &profile.to_string()));
    } else if let Some(pool) = &item.provider_pool {
        lines.push(kv_line("Pool", pool));
    }
    if let Some(next_retry) = &item.next_retry_at {
        lines.push(kv_line("Next retry", next_retry.as_str()));
    }
    for skipped in &item.skipped_profiles {
        lines.push(kv_line("Skipped", &skipped.to_string()));
    }
    append_degraded_notice(&mut lines, snapshot);
    let synthetic = PipelineRow {
        work_id: Some(item.candidate.work_id.clone()),
        decision_id: snapshot
            .decisions
            .iter()
            .find(|d| d.id == item.candidate.id)
            .map(|d| d.id.clone()),
        repository: item.candidate.repository.as_ref().map(ToString::to_string),
        ..PipelineRow::default()
    };
    let keys = CorrelationKeys::for_row(
        &synthetic,
        &snapshot.decisions,
        &snapshot.agents,
        snapshot.state.as_ref(),
    );
    let correlated = timeline::correlate(&snapshot.timeline, &keys);
    append_timeline_section(&mut lines, &correlated);
    lines
}

fn append_degraded_notice(lines: &mut Vec<Line<'static>>, snapshot: &Snapshot) {
    let degraded = snapshot
        .planned
        .items
        .iter()
        .any(|item| item.reason == Reason::Degraded);
    if degraded {
        lines.push(Line::styled(
            "Warning: saved planning inputs are degraded; refresh with f.",
            Style::default().fg(Color::Yellow),
        ));
    }
}

fn append_timeline_section(lines: &mut Vec<Line<'static>>, entries: &[&TimelineEntry]) {
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        format!("── Correlated timeline ({}) ──", entries.len()),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    if entries.is_empty() {
        lines.push(Line::styled(
            "No correlated events recorded for this item.",
            Style::default().fg(Color::DarkGray),
        ));
        return;
    }
    for entry in entries {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", clock_time(&entry.at)),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{:<8} ", entry.tag),
                Style::default()
                    .fg(entry.severity.color())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                terminal_text(&entry.summary),
                Style::default().fg(entry.severity.color()),
            ),
        ]));
    }
}

fn kv_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<10}"), Style::default().fg(Color::Cyan)),
        Span::raw(terminal_text(value)),
    ])
}

fn push_value_lines(lines: &mut Vec<Line<'static>>, label: &str, value: &str) {
    let clean = terminal_text(value);
    if clean.chars().count() > 54 {
        lines.push(Line::styled(
            format!("{label}:"),
            Style::default().fg(Color::Cyan),
        ));
        lines.push(Line::raw(clean));
    } else {
        lines.push(kv_line(label, &clean));
    }
}
