use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::plan::PlannedItem;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    symbols::merge::MergeStrategy,
    text::{Line, Span},
    widgets::{Block, BorderType, Padding, Paragraph, Wrap},
};

use super::{
    Snapshot,
    format::{
        clock_time, human_duration, normalize_work_key, status_color, status_glyph, terminal_text,
        truncate,
    },
    inspector_format::{
        kv_line, push_styled_detail_line, push_value_lines, related_loop_callout,
        related_overlap_callout,
    },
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
    let inner_width = usize::from(area.width.saturating_sub(4));
    let title = inspector_title(state.inspector_mode);

    let lines = match state.inspector_mode {
        InspectorMode::Rules | InspectorMode::Arbitrate => {
            render_overlay_lines(state.inspector_mode, state.overlay_text)
        }
        InspectorMode::Detail => {
            if state.view == View::Queue {
                let items = rail::filtered_queue(snapshot, state.filter);
                items.get(state.selected).copied().map_or_else(
                    || empty_inspector_lines(snapshot, state.filter),
                    |item| queue_detail_lines(item, snapshot, inner_width),
                )
            } else {
                let rows = rail::filtered_rows(snapshot, state.view, state.filter);
                rows.get(state.selected).copied().map_or_else(
                    || empty_inspector_lines(snapshot, state.filter),
                    |row| row_detail_lines(row, snapshot, inner_width),
                )
            }
        }
    };

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .merge_borders(MergeStrategy::Fuzzy)
        .padding(Padding::horizontal(1))
        .title(title);

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((state.scroll, 0))
            .block(block),
        area,
    );
}

fn inspector_title(mode: InspectorMode) -> Line<'static> {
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

fn pill(text: &str, color: Color) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::default()
            .fg(Color::Black)
            .bg(color)
            .add_modifier(Modifier::BOLD),
    )
}

fn item_heading(row: &PipelineRow) -> String {
    if let Some(work_id) = &row.work_id
        && row.short_title.is_none()
    {
        let normalized = normalize_work_key(work_id);
        let mut parts = vec![terminal_text(&normalized)];
        if let Some(agent) = &row.agent_label {
            if let Some(tid) = &row.terminal_id {
                parts.push(format!("{} ({})", terminal_text(agent), terminal_text(tid)));
            } else {
                parts.push(terminal_text(agent));
            }
        } else if !row.title.contains(&normalized) && !row.title.contains(work_id.as_str()) {
            parts.push(terminal_text(&row.title));
        }
        return parts.join(" · ");
    }
    terminal_text(&row.title)
}

fn badge_strip_for_row(row: &PipelineRow) -> Line<'static> {
    let mut spans = Vec::new();
    if rail::is_active_declared_blocked(row) {
        let blk = row.age_secs.map_or_else(
            || "BLOCKED".to_owned(),
            |secs| format!("BLOCKED {}", human_duration(secs)),
        );
        spans.push(pill(&blk, Color::Red));
        spans.push(Span::raw("  "));
    }
    spans.push(pill(&terminal_text(&row.status), status_color(&row.status)));
    if !row.delivery.is_empty() && row.delivery != row.status {
        spans.push(Span::raw("  "));
        let delivery_color = if row.delivery.starts_with("Deferred") {
            Color::Yellow
        } else {
            Color::Gray
        };
        spans.push(Span::styled(
            terminal_text(&row.delivery),
            Style::default().fg(delivery_color),
        ));
    }
    Line::from(spans)
}

fn divider_line(width: usize) -> Line<'static> {
    Line::styled(
        "─".repeat(width.max(12)),
        Style::default().fg(Color::DarkGray),
    )
}

fn row_detail_lines(row: &PipelineRow, snapshot: &Snapshot, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let heading = item_heading(row);
    lines.push(Line::styled(
        truncate(&heading, width),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ));
    lines.push(badge_strip_for_row(row));
    lines.push(divider_line(width));

    if !row.origin.is_empty() && row.origin != heading {
        lines.push(kv_line("Source", &row.origin));
    }
    if !row.links.is_empty() {
        for (idx, link) in row.links.iter().enumerate() {
            let label = if idx == 0 { "Link" } else { "" };
            lines.push(Line::from(vec![
                Span::styled(format!("{label:<10}"), Style::default().fg(Color::DarkGray)),
                Span::styled(terminal_text(link), Style::default().fg(Color::Cyan)),
            ]));
        }
    }
    if let Some(advisory) = related_overlap_callout(row, snapshot) {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<10}", "Advisory"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(advisory, Style::default().fg(Color::Yellow)),
        ]));
    }
    if let Some(loop_warn) = related_loop_callout(row, snapshot) {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<10}", "Loop"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(loop_warn, Style::default().fg(Color::Yellow)),
        ]));
    }
    append_degraded_notice(&mut lines, snapshot);

    for detail_line in row.detail.lines() {
        let trimmed = detail_line.trim();
        if !trimmed.is_empty() && trimmed != row.status {
            push_styled_detail_line(&mut lines, detail_line);
        }
    }

    let keys = CorrelationKeys::for_row(
        row,
        &snapshot.decisions,
        &snapshot.agents,
        snapshot.state.as_ref(),
    );
    let correlated = timeline::correlate(&snapshot.timeline, &keys);
    append_timeline_section(&mut lines, &correlated, width);
    lines
}

fn queue_detail_lines(item: &PlannedItem, snapshot: &Snapshot, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let status = if item.reason == Reason::Selected {
        "READY"
    } else {
        item.reason.as_str()
    };
    lines.push(Line::styled(
        truncate(&terminal_text(&item.candidate.work_id), width),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(vec![
        pill(status, status_color(status)),
        Span::raw("  "),
        Span::styled(
            format!(
                "{} {:?} · {:?}",
                status_glyph(status),
                item.candidate.priority,
                item.candidate.kind
            ),
            Style::default().fg(Color::Gray),
        ),
    ]));
    lines.push(divider_line(width));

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
        lines.push(kv_line("Next retry", &clock_time(next_retry.as_str())));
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
    append_timeline_section(&mut lines, &correlated, width);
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

fn append_timeline_section(
    lines: &mut Vec<Line<'static>>,
    entries: &[&TimelineEntry],
    width: usize,
) {
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("Correlated timeline ({})", entries.len()),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  newest first", Style::default().fg(Color::DarkGray)),
    ]));
    if entries.is_empty() {
        lines.push(Line::styled(
            "  No correlated events recorded for this item.",
            Style::default().fg(Color::DarkGray),
        ));
        return;
    }
    let summary_budget = width.saturating_sub(21).max(16);
    for entry in entries {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {}  ", clock_time(&entry.at)),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{:<8} ", entry.tag),
                Style::default()
                    .fg(entry.severity.color())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate(&entry.summary, summary_budget),
                Style::default().fg(entry.severity.color()),
            ),
        ]));
    }
}
