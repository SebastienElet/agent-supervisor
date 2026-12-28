use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{Snapshot, format::terminal_text, header::WIDE_MIN_WIDTH, tui::RenderState};

fn key_hint(spans: &mut Vec<Span<'static>>, key: &'static str, label: &'static str) {
    if !spans.is_empty() {
        spans.push(Span::raw("  "));
    }
    spans.push(Span::styled(
        key,
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    ));
    if !label.is_empty() {
        spans.push(Span::styled(
            format!(" {label}"),
            Style::default().fg(Color::Gray),
        ));
    }
}

fn render_input_prompt(
    frame: &mut Frame<'_>,
    area: Rect,
    prefix: &str,
    value: &str,
    hint: &'static str,
) {
    let line = Line::from(vec![
        Span::styled(
            format!("{prefix}{}_", terminal_text(value)),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(hint, Style::default().fg(Color::Gray)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &Snapshot,
    state: &RenderState<'_>,
) {
    let narrow = area.width < WIDE_MIN_WIDTH;
    if let Some(answer) = state.answer_input {
        render_input_prompt(
            frame,
            area,
            "Answer review: ",
            answer,
            "  (Enter submit · Esc cancel)",
        );
        return;
    }
    if state.filter_editing {
        render_input_prompt(
            frame,
            area,
            "Filter: /",
            state.filter,
            "  (Enter apply · Esc clear)",
        );
        return;
    }

    let target = state
        .view
        .target_filtered(snapshot, state.selected, state.filter);
    let observe_disabled = target.is_explicitly_observe(snapshot);

    let mut spans = Vec::new();
    if !state.message.is_empty() && state.message != "Read-only snapshot" {
        spans.push(Span::styled(
            terminal_text(state.message),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
    } else if !state.filter.trim().is_empty() {
        spans.push(Span::styled(
            format!("/{} (Esc)", terminal_text(state.filter)),
            Style::default().fg(Color::Cyan),
        ));
        spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
    }

    if observe_disabled {
        for (k, l) in [
            ("j/k", "nav"),
            ("Enter", "join"),
            ("?", "explain"),
            ("/", "filter"),
            ("t", "act"),
            ("q", "quit"),
        ] {
            key_hint(&mut spans, k, l);
        }
        spans.push(Span::styled("  │  ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            "DISABLED: observe",
            Style::default().fg(Color::Yellow),
        ));
    } else if narrow {
        for (k, l) in [
            ("j/k", "nav"),
            ("Enter", "join"),
            ("P", "prio"),
            ("a", "arb"),
            ("A", "ans"),
            ("r", "retry"),
            ("f", "force"),
            ("?", "rules"),
            ("/", "filt"),
            ("q", "quit"),
        ] {
            key_hint(&mut spans, k, l);
        }
    } else {
        for (k, l) in [
            ("j/k", "nav"),
            ("Enter", "join"),
            ("P", "prio"),
            ("n", "start"),
            ("a", "arb"),
            ("A", "ans"),
            ("r", "retry"),
            ("i", "ign"),
            ("p", "pause"),
            ("f", "force"),
            ("?", "explain"),
            ("/", "filter"),
            ("t", "act"),
            ("q", "quit"),
        ] {
            key_hint(&mut spans, k, l);
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
