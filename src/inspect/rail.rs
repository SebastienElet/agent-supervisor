use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::plan::PlannedItem;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};

use super::{
    Snapshot,
    format::{compact_status, status_color, status_glyph, terminal_text, truncate},
    pipeline::PipelineRow,
    tui::View,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Section {
    Attention,
    AgentsAndQueue,
    Recent,
}

impl Section {
    const fn title(self) -> &'static str {
        match self {
            Self::Attention => "Attention",
            Self::AgentsAndQueue => "Agents & Queue",
            Self::Recent => "Recent",
        }
    }
}

pub(super) fn classify_row(row: &PipelineRow) -> Section {
    if row.title.starts_with("No progress · declared blocked") {
        return Section::Attention;
    }
    if row.status == "PENDING" && row.delivery == "READY" {
        return Section::AgentsAndQueue;
    }
    match row.status.as_str() {
        "ERROR" | "EXPIRED" | "ARBITRATION" | "SUSPENDED" | "AWAITING_HUMAN" | "BLOCKED"
        | "NEEDS_TRIAGE" | "WARNING" | "OVERLAP" | "ADVISORY" | "WATCHING" | "DEFERRED"
        | "PENDING" | "PROVIDER_OUTAGE" => Section::Attention,
        "READY"
        | "SELECTED"
        | "SENT"
        | "CLAIMED"
        | "WAITING_FOR_CI"
        | "DEPENDENCY_OPEN"
        | "DEPENDENCY_CONFIRMATION"
        | "RUNNING_DEPENDENCY_CONFLICT"
        | "ACTIVE_SESSION"
        | "REPOSITORY_CAPACITY"
        | "OPEN_TASK_CAPACITY"
        | "ACTIVE_CAPACITY"
        | "PASS_CAPACITY"
        | "MANUAL_OVERFLOW"
        | "DEBOUNCE"
        | "HOURLY_CAP"
        | "OUTSIDE_WINDOW"
        | "QUOTA_EXCEEDED"
        | "QUOTA_UNKNOWN"
        | "COOLDOWN"
        | "RETRY"
        | "RESERVED"
        | "PAUSED"
        | "DEGRADED"
        | "REVIEW_NOT_REQUESTED"
        | "UNRESOLVED_WORKFLOW_STEP"
        | "PROVIDER_CAPACITY" => Section::AgentsAndQueue,
        _ if row.title.starts_with("Agent · ") => Section::AgentsAndQueue,
        _ => Section::Recent,
    }
}

pub(super) fn filtered_rows<'a>(
    snapshot: &'a Snapshot,
    view: View,
    filter: &str,
) -> Vec<&'a PipelineRow> {
    let query = filter.trim().to_ascii_lowercase();
    let mut rows = view.rows(snapshot);
    if !query.is_empty() {
        rows.retain(|row| row_matches(row, &query));
    }
    if matches!(view, View::Attention | View::All) {
        rows.sort_by_key(|row| {
            let section = classify_row(row);
            let managed_first = usize::from(row.candidate_id.is_none());
            (section, managed_first)
        });
    }
    rows
}

pub(super) fn filtered_queue<'a>(snapshot: &'a Snapshot, filter: &str) -> Vec<&'a PlannedItem> {
    let query = filter.trim().to_ascii_lowercase();
    snapshot
        .planned
        .items
        .iter()
        .filter(|item| query.is_empty() || planned_matches(item, &query))
        .collect()
}

fn row_matches(row: &PipelineRow, query: &str) -> bool {
    row.title.to_ascii_lowercase().contains(query)
        || row.origin.to_ascii_lowercase().contains(query)
        || row.status.to_ascii_lowercase().contains(query)
        || row.delivery.to_ascii_lowercase().contains(query)
        || row
            .work_id
            .as_deref()
            .is_some_and(|w| w.to_ascii_lowercase().contains(query))
        || row
            .repository
            .as_deref()
            .is_some_and(|r| r.to_ascii_lowercase().contains(query))
}

fn planned_matches(item: &PlannedItem, query: &str) -> bool {
    item.candidate.work_id.to_ascii_lowercase().contains(query)
        || item.explanation.to_ascii_lowercase().contains(query)
        || item.reason.as_str().to_ascii_lowercase().contains(query)
        || item
            .candidate
            .repository
            .as_ref()
            .is_some_and(|r| r.as_str().to_ascii_lowercase().contains(query))
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &Snapshot,
    view: View,
    selected: usize,
    filter: &str,
) {
    let inner_width = usize::from(area.width.saturating_sub(2));
    let inner_height = usize::from(area.height.saturating_sub(2));
    let (lines, selected_line) = if view == View::Queue {
        render_queue_lines(snapshot, selected, filter, inner_width)
    } else {
        render_pipeline_lines(snapshot, view, selected, filter, inner_width)
    };
    let scroll = if inner_height == 0 {
        0
    } else {
        let target = selected_line.unwrap_or(0);
        if target >= inner_height {
            u16::try_from(target + 1 - inner_height).unwrap_or(u16::MAX)
        } else {
            0
        }
    };
    let title = rail_title(snapshot, view, filter);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .block(Block::bordered().title(title)),
        area,
    );
}

fn rail_title(snapshot: &Snapshot, view: View, filter: &str) -> String {
    let base = match view {
        View::Attention => format!(
            " Work │ Attention ({}) ",
            View::Attention.rows(snapshot).len()
        ),
        View::Observations => format!(
            " Work │ Observations ({}) ",
            View::Observations.rows(snapshot).len()
        ),
        View::All => format!(
            " Work │ All ({}) · Attention ({}) ",
            View::All.rows(snapshot).len(),
            View::Attention.rows(snapshot).len()
        ),
        View::Queue => format!(" Queue ({}) ", snapshot.planned.items.len()),
        View::Webhooks => format!(" Webhooks ({}) ", View::Webhooks.rows(snapshot).len()),
        View::Log => " Activity ".to_owned(),
        View::Metrics => " Metrics ".to_owned(),
    };
    if filter.trim().is_empty() {
        base
    } else {
        format!("{base}[/{}] ", terminal_text(filter.trim()))
    }
}

fn render_pipeline_lines(
    snapshot: &Snapshot,
    view: View,
    selected: usize,
    filter: &str,
    width: usize,
) -> (Vec<Line<'static>>, Option<usize>) {
    let rows = filtered_rows(snapshot, view, filter);
    if rows.is_empty() {
        let message = if !filter.trim().is_empty() {
            format!(
                "No items match filter \"{}\".",
                terminal_text(filter.trim())
            )
        } else if snapshot
            .status
            .get("initialized")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        {
            "Uninitialized state · run a pass (f) to begin.".to_owned()
        } else {
            "No items in this view.".to_owned()
        };
        return (
            vec![Line::styled(message, Style::default().fg(Color::Gray))],
            None,
        );
    }

    let grouped = matches!(view, View::Attention | View::All);
    let mut lines = Vec::new();
    let mut selected_line = None;
    let mut current_section: Option<Section> = None;

    for (index, row) in rows.iter().enumerate() {
        if grouped {
            let section = classify_row(row);
            if current_section != Some(section) {
                let count = rows.iter().filter(|r| classify_row(r) == section).count();
                lines.push(Line::styled(
                    format!("{} ({count})", section.title()),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                current_section = Some(section);
            }
        }
        if index == selected {
            selected_line = Some(lines.len());
        }
        lines.push(format_pipeline_line(row, index == selected, width));
    }
    (lines, selected_line)
}

fn format_pipeline_line(row: &PipelineRow, is_selected: bool, width: usize) -> Line<'static> {
    let narrow = width < 52;
    let prefix = if is_selected { "› " } else { "  " };
    let glyph = status_glyph(&row.status);
    let state_word = if narrow {
        compact_status(&row.status)
    } else {
        row.status.as_str()
    };
    let right_badge = match (&row.badge_hint, narrow) {
        (Some(hint), false)
            if !row.title.contains(hint.as_str())
                && hint != state_word
                && hint != compact_status(&row.status)
                && !row.delivery.starts_with("Deferred")
                && !row.delivery.contains(hint.as_str()) =>
        {
            format!(" {glyph} {hint} {state_word}")
        }
        _ => format!(" {glyph} {state_word}"),
    };
    let right_len = right_badge.chars().count();
    let prefix_len = 2;
    let budget = width.saturating_sub(prefix_len + right_len);

    let label = build_row_label(row, budget);
    let label_trimmed = truncate(&label, budget);
    let label_len = label_trimmed.chars().count();
    let padding = width.saturating_sub(prefix_len + label_len + right_len);

    let status_style = Style::default().fg(status_color(&row.status));
    let mut base_style = Style::default();
    if is_selected {
        base_style = base_style.add_modifier(Modifier::REVERSED);
    }
    let badge_style = if is_selected {
        status_style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        status_style
    };

    Line::from(vec![
        Span::styled(prefix, base_style),
        Span::styled(
            label_trimmed,
            if is_selected {
                base_style.add_modifier(Modifier::BOLD)
            } else {
                base_style
            },
        ),
        Span::styled(" ".repeat(padding), base_style),
        Span::styled(right_badge, badge_style),
    ])
}

fn build_row_label(row: &PipelineRow, budget: usize) -> String {
    let mut label = terminal_text(&row.title);
    if row.webhook && !row.delivery.is_empty() && !label.contains(&row.delivery) {
        let candidate = format!("{label} · {}", terminal_text(&row.delivery));
        if candidate.chars().count() <= budget {
            return candidate;
        }
    }
    if row.delivery.starts_with("Deferred")
        || row.delivery.starts_with("EXCLUDED")
        || (row.observation && !row.delivery.is_empty())
    {
        let candidate = format!("{label} · {}", terminal_text(&row.delivery));
        if candidate.chars().count() <= budget {
            return candidate;
        }
    }
    if let Some(work_id) = &row.work_id
        && !label.contains(work_id.as_str())
    {
        let candidate = format!("{label} · {}", terminal_text(work_id));
        if candidate.chars().count() <= budget {
            label = candidate;
        }
    }
    label
}

fn render_queue_lines(
    snapshot: &Snapshot,
    selected: usize,
    filter: &str,
    width: usize,
) -> (Vec<Line<'static>>, Option<usize>) {
    if snapshot
        .status
        .get("planning_inputs_available")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return (
            vec![Line::styled(
                "Planning inputs unavailable; run a pass to capture them.",
                Style::default().fg(Color::Yellow),
            )],
            None,
        );
    }
    let items = filtered_queue(snapshot, filter);
    if items.is_empty() {
        let msg = if filter.trim().is_empty() {
            "No planned items in queue.".to_owned()
        } else {
            format!(
                "No queue items match filter \"{}\".",
                terminal_text(filter.trim())
            )
        };
        return (
            vec![Line::styled(msg, Style::default().fg(Color::Gray))],
            None,
        );
    }
    let mut lines = Vec::new();
    let mut selected_line = None;
    for (index, item) in items.iter().enumerate() {
        let is_selected = index == selected;
        if is_selected {
            selected_line = Some(lines.len());
        }
        let prefix = if is_selected { "› " } else { "  " };
        let status = if item.reason == Reason::Selected {
            "READY"
        } else {
            item.reason.as_str()
        };
        let glyph = status_glyph(status);
        let right = format!(" {glyph} {}", terminal_text(&item.explanation));
        let left_raw = format!(
            "{:?} {}",
            item.candidate.priority,
            terminal_text(&item.candidate.work_id)
        );
        let max_right = width.saturating_sub(2 + left_raw.chars().count().min(22));
        let right_trimmed = truncate(&right, max_right.max(12));
        let left_budget = width.saturating_sub(2 + right_trimmed.chars().count());
        let left = truncate(&left_raw, left_budget);
        let pad = width.saturating_sub(2 + left.chars().count() + right_trimmed.chars().count());

        let mut base = Style::default();
        if is_selected {
            base = base.add_modifier(Modifier::REVERSED);
        }
        let badge_style = Style::default().fg(status_color(status));
        let badge_style = if is_selected {
            badge_style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            badge_style
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, base),
            Span::styled(left, base),
            Span::styled(" ".repeat(pad), base),
            Span::styled(right_trimmed, badge_style),
        ]));
    }
    (lines, selected_line)
}
