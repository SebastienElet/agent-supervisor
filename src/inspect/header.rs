use super::{Snapshot, terminal_text};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

pub(super) fn render(frame: &mut Frame<'_>, header: Rect, snapshot: &Snapshot, message: &str) {
    let count = |status: &str| {
        snapshot
            .decisions
            .iter()
            .filter(|decision| decision.status == status)
            .count()
    };
    let watching = snapshot
        .pipeline
        .iter()
        .filter(|row| row.status == "WATCHING")
        .count();
    let cyan = Style::default().fg(Color::Cyan);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    " AGENT SUPERVISOR  /  Pipeline",
                    cyan.add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "   {}   paused={}   last pass={}",
                    snapshot
                        .status
                        .get("mode")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown"),
                    snapshot
                        .status
                        .get("paused")
                        .unwrap_or(&serde_json::Value::Null),
                    snapshot
                        .status
                        .get("last_pass")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                )),
            ]),
            Line::from(format!(
                " Watching {watching}    Pending {}    Sent {}    Claimed {}    Expired {}    Handled {}",
                count("pending"),
                count("sent"),
                count("claimed"),
                count("expired"),
                count("handled")
            )),
            Line::from(format!(" ACTIVE {}/{}   OPEN {}/{}   WAKEUPS {}/{}   NEXT {}",
                snapshot.planned.capacity.active.used, snapshot.planned.capacity.active.limit,
                snapshot.planned.capacity.open.used, snapshot.planned.capacity.open.limit,
                snapshot.planned.capacity.wakeups.used, snapshot.planned.capacity.wakeups.limit,
                snapshot.status.get("next_pass_in").and_then(serde_json::Value::as_str).unwrap_or("--:--"))),
            Line::from(format!(" Review wait {}s   PRs reviewed then merged {}",
                snapshot.status.pointer("/metrics/review_wait").and_then(serde_json::Value::as_array).and_then(|waits| waits.iter().filter_map(|wait| wait.get("seconds").and_then(serde_json::Value::as_u64)).max()).unwrap_or_default(),
                snapshot.status.pointer("/metrics/reviewed_then_merged").and_then(serde_json::Value::as_u64).unwrap_or_default())),
            Line::from(format!(" {}", terminal_text(message))),
        ]),
        header,
    );
}
