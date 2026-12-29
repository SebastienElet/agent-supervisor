mod filter;

use std::collections::BTreeSet;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::Paragraph,
};

use super::{
    Snapshot,
    format::{merged_panel_block, panel_title, terminal_text},
    rail_format::{format_pipeline_line, format_queue_line},
    timeline,
    tui::View,
};

pub(super) use filter::{
    MAX_ATTENTION_RECENT, Section, classify_row, filtered_queue, filtered_rows,
    is_active_declared_blocked, is_closed_status,
};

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
    let block = merged_panel_block(panel_title(title));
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
    };
    if filter.trim().is_empty() {
        base
    } else {
        format!("{base}[/{}] ", terminal_text(filter.trim()))
    }
}

fn has_multiple_repos(repos: impl Iterator<Item = String>) -> bool {
    let mut seen = BTreeSet::new();
    for repo in repos {
        seen.insert(repo);
        if seen.len() > 1 {
            return true;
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
    let multi_repo = has_multiple_repos(rows.iter().filter_map(|row| {
        row.repository
            .clone()
            .or_else(|| row.work_id.as_deref().and_then(timeline::repo_from_work_id))
    }));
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
    let multi_repo = has_multiple_repos(items.iter().filter_map(|item| {
        item.candidate
            .repository
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| timeline::repo_from_work_id(&item.candidate.work_id))
    }));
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
