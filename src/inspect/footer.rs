use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{Snapshot, format::terminal_text, header::WIDE_MIN_WIDTH, tui::RenderState};

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &Snapshot,
    state: &RenderState<'_>,
) {
    let narrow = area.width < WIDE_MIN_WIDTH;
    let line1 = if state.filter_editing {
        Line::from(vec![
            Span::styled(
                format!("Filter: /{}_", terminal_text(state.filter)),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  (Enter apply · Esc clear)",
                Style::default().fg(Color::Gray),
            ),
        ])
    } else if narrow {
        Line::raw(
            "j/k sel | PgUp/Dn | Enter join | ? exp | a arb | / filt | t act | m met | q quit",
        )
    } else {
        Line::raw(
            "j/k select | PgUp/PgDn scroll | Enter join | ? explain | a arbitrate | / filter | t activity | m metrics | 1-7 views | q quit",
        )
    };

    let target = state
        .view
        .target_filtered(snapshot, state.selected, state.filter);
    let writable = target.saved_writable(snapshot);
    let controls = match (writable, narrow) {
        (true, false) => {
            "p pause/resume | P priority | n start once | i ignore | r relaunch | f force pass"
        }
        (true, true) => "p pause | P prio | n start | i ign | r relaunch | f force",
        (false, false) => {
            "DISABLED: observe / unresolved · p pause/resume | P priority | n start | i ignore | r relaunch | f force"
        }
        (false, true) => "DISABLED: observe · p/P/n/i/r/f blocked",
    };

    let line2 = if !state.message.is_empty() && state.message != "Read-only snapshot" {
        Line::from(vec![
            Span::styled(
                terminal_text(state.message),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  │  "),
            Span::styled(
                controls,
                Style::default().fg(if writable { Color::Gray } else { Color::Yellow }),
            ),
        ])
    } else if !state.filter.trim().is_empty() && !state.filter_editing {
        Line::from(vec![
            Span::styled(
                format!("Filter: /{} (Esc clear)  │  ", terminal_text(state.filter)),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                controls,
                Style::default().fg(if writable { Color::Gray } else { Color::Yellow }),
            ),
        ])
    } else {
        Line::styled(
            controls,
            Style::default().fg(if writable { Color::Gray } else { Color::Yellow }),
        )
    };

    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}
