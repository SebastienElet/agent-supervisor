use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};

use super::{
    Snapshot,
    format::terminal_text,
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
                Line::from(vec![
                    Span::styled(
                        format!("{}  ", item.clock),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(
                        format!("{:<8} ", item.tag),
                        Style::default()
                            .fg(item.severity.color())
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        terminal_text(&item.summary),
                        Style::default().fg(item.severity.color()),
                    ),
                ])
            })
            .collect()
    };

    frame.render_widget(
        Paragraph::new(lines)
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(title)),
        area,
    );
}
