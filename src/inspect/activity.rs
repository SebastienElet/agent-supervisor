use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{
    Snapshot,
    format::{panel_block, panel_title, terminal_text, truncate},
    timeline::{self, ActivityFilter},
};

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &Snapshot,
    scroll: u16,
    filter: ActivityFilter,
    query: &str,
) {
    let inner_width = usize::from(area.width.saturating_sub(4));
    let pills: String = ActivityFilter::ALL
        .iter()
        .map(|candidate| {
            if *candidate == filter {
                format!("[{}]", candidate.label())
            } else {
                candidate.label().to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let query_suffix = if query.trim().is_empty() {
        String::new()
    } else {
        format!(" │ /{}", terminal_text(query.trim()))
    };
    let title = format!(" Global Activity │ {pills}{query_suffix} │ c/Tab filter · t back ");

    let entries = timeline::global_activity(&snapshot.timeline, filter, query);
    let lines: Vec<Line<'static>> = if entries.is_empty() {
        let message = if query.trim().is_empty() {
            "No activity events recorded yet.".to_owned()
        } else {
            format!(
                "No activity events match filter \"{}\".",
                terminal_text(query.trim())
            )
        };
        vec![Line::styled(message, Style::default().fg(Color::Gray))]
    } else {
        entries
            .into_iter()
            .map(|item| {
                let clock = format!("{:<18} ", item.clock);
                let tag = format!("{:<8} ", item.tag);
                let budget = inner_width
                    .saturating_sub(clock.chars().count() + tag.chars().count())
                    .max(16);
                Line::from(vec![
                    Span::styled(clock, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        tag,
                        Style::default()
                            .fg(item.severity.color())
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        truncate(&item.summary, budget),
                        Style::default().fg(item.severity.color()),
                    ),
                ])
            })
            .collect()
    };

    let block = panel_block(panel_title(title));

    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)).block(block), area);
}
