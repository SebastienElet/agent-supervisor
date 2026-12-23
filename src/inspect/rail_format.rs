use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::plan::PlannedItem;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::{
    format::{
        compact_status, selection_style, short_work_id, status_color, status_glyph, terminal_text,
        truncate, truncate_preserving_number,
    },
    pipeline::PipelineRow,
    rail::{is_active_declared_blocked, is_closed_status},
};

fn row_glyph_and_color(row: &PipelineRow) -> (&'static str, Color) {
    if is_active_declared_blocked(row) {
        return ("▲", Color::Red);
    }
    (status_glyph(&row.status), status_color(&row.status))
}

fn right_indicator(row: &PipelineRow) -> String {
    if is_closed_status(&row.status) {
        return compact_status(&row.status).to_owned();
    }
    if let Some(hint) = &row.badge_hint
        && !hint.is_empty()
    {
        return terminal_text(hint);
    }
    compact_status(&row.status).to_owned()
}

pub(super) fn format_pipeline_line(
    row: &PipelineRow,
    is_selected: bool,
    multi_repo: bool,
    width: usize,
) -> Line<'static> {
    let prefix = if is_selected { "› " } else { "  " };
    let (glyph, glyph_color) = row_glyph_and_color(row);
    let right = right_indicator(row);
    let right_display = format!(" {right}");
    let right_len = right_display.chars().count();
    let left_chrome = 2 + glyph.chars().count() + 1;
    let budget = width.saturating_sub(left_chrome + right_len);

    let label = build_row_label(row, multi_repo, budget);
    let label_len = label.chars().count();
    let padding = width.saturating_sub(left_chrome + label_len + right_len);

    let base_style = if is_selected {
        selection_style()
    } else {
        Style::default()
    };
    let glyph_style = if is_selected {
        selection_style()
            .fg(glyph_color)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(glyph_color)
    };
    let label_style = if is_selected {
        selection_style().add_modifier(Modifier::BOLD)
    } else if is_closed_status(&row.status) {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default()
    };
    let right_style = if is_selected {
        selection_style().fg(glyph_color)
    } else {
        Style::default().fg(
            if row.badge_hint.is_some() && !is_closed_status(&row.status) {
                Color::Gray
            } else {
                glyph_color
            },
        )
    };

    Line::from(vec![
        Span::styled(prefix, base_style),
        Span::styled(glyph, glyph_style),
        Span::styled(" ", base_style),
        Span::styled(label, label_style),
        Span::styled(" ".repeat(padding), base_style),
        Span::styled(right_display, right_style),
    ])
}

fn short_descriptor(row: &PipelineRow) -> String {
    if let Some(short) = &row.short_title {
        return terminal_text(short);
    }
    if row.title.starts_with("No progress · declared blocked") {
        return "blocked".to_owned();
    }
    if let Some(rest) = row.title.strip_prefix("Agent · ") {
        let base = rest.split(" (").next().unwrap_or(rest);
        return terminal_text(base);
    }
    if let Some(rest) = row.title.strip_prefix("Worktree cleanup · ") {
        return format!("cleanup {}", terminal_text(rest));
    }
    if let Some((_, after)) = row.title.split_once(" · ") {
        if row.title.starts_with("PR #") {
            return terminal_text(after);
        }
        if row.title.starts_with("Ticket · ") {
            return "Ticket".to_owned();
        }
        if let Some(work_id) = &row.work_id
            && after == work_id.as_str()
        {
            let kind = row.title.split(" · ").next().unwrap_or(&row.title);
            return terminal_text(kind);
        }
    }
    terminal_text(&row.title)
}

fn build_row_label(row: &PipelineRow, multi_repo: bool, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    if let Some(short) = &row.short_title {
        return truncate(short, budget);
    }
    if row.webhook {
        let label = if row.delivery.is_empty() {
            terminal_text(&row.title)
        } else if row.title.starts_with("Grouped wake-up") {
            format!("Wake-up · {}", terminal_text(&row.delivery))
        } else {
            format!(
                "{} · {}",
                terminal_text(&row.title),
                terminal_text(&row.delivery)
            )
        };
        return truncate(&label, budget);
    }

    let primary_id = row
        .work_id
        .as_deref()
        .map(|w| short_work_id(w, multi_repo))
        .or_else(|| row.terminal_id.clone());

    let Some(id_raw) = primary_id else {
        return truncate(&row.title, budget);
    };

    let desc = short_descriptor(row);
    let mut suffix_parts = Vec::new();
    if let Some(agent) = &row.agent_label
        && !desc.contains(agent.as_str())
    {
        suffix_parts.push(terminal_text(agent));
    }
    if !desc.is_empty() && desc != id_raw {
        suffix_parts.push(format!("· {desc}"));
    }
    if row.delivery.starts_with("EXCLUDED") {
        suffix_parts.push(format!("({})", terminal_text(&row.delivery)));
    } else if row.observation && !row.delivery.is_empty() && row.delivery != "No recorded decision"
    {
        suffix_parts.push(format!("· {}", terminal_text(&row.delivery)));
    }
    let suffix = if suffix_parts.is_empty() {
        String::new()
    } else {
        format!(" {}", suffix_parts.join(" "))
    };

    let full = format!("{id_raw}{suffix}");
    if full.chars().count() <= budget {
        return full;
    }

    let min_suffix = if suffix.is_empty() { 0 } else { 8 };
    let max_id_budget = budget.saturating_sub(min_suffix).max(budget.min(12));
    let id_fitted = truncate_preserving_number(&id_raw, max_id_budget);
    let id_len = id_fitted.chars().count();
    if id_len >= budget || suffix.is_empty() {
        return truncate_preserving_number(&id_raw, budget);
    }
    let remaining = budget.saturating_sub(id_len);
    if remaining <= 2 {
        return id_fitted;
    }
    format!("{id_fitted}{}", truncate(&suffix, remaining))
}

pub(super) fn format_queue_line(
    item: &PlannedItem,
    is_selected: bool,
    multi_repo: bool,
    width: usize,
) -> Line<'static> {
    let prefix = if is_selected { "› " } else { "  " };
    let status = if item.reason == Reason::Selected {
        "READY"
    } else {
        item.reason.as_str()
    };
    let glyph = status_glyph(status);
    let glyph_color = status_color(status);

    let prio = format!("{:?}", item.candidate.priority);
    let short_id = short_work_id(&item.candidate.work_id, multi_repo);
    let left_chrome = 2 + glyph.chars().count() + 1;
    let max_id_len = width.saturating_sub(left_chrome + prio.len() + 14).max(8);
    let fitted_id = truncate_preserving_number(&short_id, max_id_len);
    let left = format!("{prio} {fitted_id}");

    let right_raw = format!(" {}", terminal_text(&item.explanation));
    let right_budget = width.saturating_sub(left_chrome + left.chars().count());
    let right_trimmed = truncate(&right_raw, right_budget);
    let pad =
        width.saturating_sub(left_chrome + left.chars().count() + right_trimmed.chars().count());

    let base = if is_selected {
        selection_style()
    } else {
        Style::default()
    };
    let glyph_style = if is_selected {
        selection_style()
            .fg(glyph_color)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(glyph_color)
    };
    let left_style = if is_selected {
        selection_style().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let right_style = if is_selected {
        selection_style().fg(glyph_color)
    } else {
        Style::default().fg(glyph_color)
    };
    Line::from(vec![
        Span::styled(prefix, base),
        Span::styled(glyph, glyph_style),
        Span::styled(" ", base),
        Span::styled(left, left_style),
        Span::styled(" ".repeat(pad), base),
        Span::styled(right_trimmed, right_style),
    ])
}
