use std::collections::BTreeSet;

use agent_supervisor_runtime::plan::PlannedItem;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    symbols::merge::MergeStrategy,
    text::Line,
    widgets::{Block, BorderType, Padding, Paragraph},
};

use super::{
    Snapshot,
    format::terminal_text,
    pipeline::PipelineRow,
    rail_format::{format_pipeline_line, format_queue_line},
    timeline,
    tui::View,
};

pub(super) const MAX_ATTENTION_RECENT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Section {
    Attention,
    AgentsAndQueue,
    Recent,
}

impl Section {
    const fn title(self) -> &'static str {
        match self {
            Self::Attention => "ATTENTION",
            Self::AgentsAndQueue => "AGENTS & QUEUE",
            Self::Recent => "RECENT",
        }
    }
}

pub(super) fn is_closed_status(status: &str) -> bool {
    matches!(status, "OBSOLETE" | "HANDLED")
}

pub(super) fn is_active_declared_blocked(row: &PipelineRow) -> bool {
    !is_closed_status(&row.status) && row.title.starts_with("No progress · declared blocked")
}

pub(super) fn classify_row(row: &PipelineRow) -> Section {
    if is_closed_status(&row.status)
        || row.status == "CLEANUP"
        || row.observation
        || row.historical_pass
    {
        return Section::Recent;
    }
    if is_active_declared_blocked(row) {
        return Section::Attention;
    }
    if row.status == "PENDING" && row.delivery == "READY" {
        return Section::AgentsAndQueue;
    }
    match row.status.as_str() {
        "ERROR" | "EXPIRED" | "ARBITRATION" | "SUSPENDED" | "AWAITING_HUMAN" | "BLOCKED"
        | "NEEDS_TRIAGE" | "WARNING" | "OVERLAP" | "ADVISORY" | "DEFERRED" | "PENDING"
        | "PROVIDER_OUTAGE" => Section::Attention,
        "WATCHING"
        | "READY"
        | "SELECTED"
        | "SENT"
        | "CLAIMED"
        | "WAITING_FOR_CI"
        | "WAIT_DEPENDENCY"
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
        || row
            .short_title
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(query))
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
        || row
            .agent_label
            .as_deref()
            .is_some_and(|a| a.to_ascii_lowercase().contains(query))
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
    let inner_width = usize::from(area.width.saturating_sub(4));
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
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .merge_borders(MergeStrategy::Fuzzy)
        .padding(Padding::horizontal(1))
        .title(Line::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)).block(block), area);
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

fn has_multiple_repos_in_rows(rows: &[&PipelineRow]) -> bool {
    let mut repos = BTreeSet::new();
    for row in rows {
        if let Some(repo) = row
            .repository
            .clone()
            .or_else(|| row.work_id.as_deref().and_then(timeline::repo_from_work_id))
        {
            repos.insert(repo);
            if repos.len() > 1 {
                return true;
            }
        }
    }
    false
}

fn has_multiple_repos_in_queue(items: &[&PlannedItem]) -> bool {
    let mut repos = BTreeSet::new();
    for item in items {
        if let Some(repo) = item
            .candidate
            .repository
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| timeline::repo_from_work_id(&item.candidate.work_id))
        {
            repos.insert(repo);
            if repos.len() > 1 {
                return true;
            }
        }
    }
    false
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
    let multi_repo = has_multiple_repos_in_rows(&rows);
    let mut lines = Vec::new();
    let mut selected_line = None;
    let mut current_section: Option<Section> = None;

    for (index, row) in rows.iter().enumerate() {
        if grouped {
            let section = classify_row(row);
            if current_section != Some(section) {
                if current_section.is_some() {
                    lines.push(Line::raw(""));
                }
                let count = rows.iter().filter(|r| classify_row(r) == section).count();
                lines.push(Line::styled(
                    format!("{} ({count})", section.title()),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                ));
                current_section = Some(section);
            }
        }
        if index == selected {
            selected_line = Some(lines.len());
        }
        lines.push(format_pipeline_line(
            row,
            index == selected,
            multi_repo,
            width,
        ));
    }
    (lines, selected_line)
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
    let multi_repo = has_multiple_repos_in_queue(&items);
    let mut lines = Vec::new();
    let mut selected_line = None;
    for (index, item) in items.iter().enumerate() {
        let is_selected = index == selected;
        if is_selected {
            selected_line = Some(lines.len());
        }
        lines.push(format_queue_line(item, is_selected, multi_repo, width));
    }
    (lines, selected_line)
}
