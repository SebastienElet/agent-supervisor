use std::fmt::Write as _;

use agent_supervisor_store::incidents::IncidentMetrics;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Paragraph, Wrap},
};

use super::{
    Snapshot,
    format::{human_duration, terminal_text},
};

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, snapshot: &Snapshot, scroll: u16) {
    let incidents = snapshot
        .state
        .as_ref()
        .map_or_else(IncidentMetrics::default, |state| {
            state.planning().incidents.metrics()
        });
    let mut lines: Vec<Line<'static>> = Vec::new();
    let heading = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    lines.push(Line::styled("Incident metrics", heading));
    render_incidents_summary(&mut lines, &incidents);

    lines.push(Line::raw(""));
    lines.push(Line::styled("Denominators & time definition", heading));
    lines.push(Line::raw(terminal_text(&format!(
        "  incident_blocked_time = {} (consecutive blocked polls <= {}; gaps > {} tracked as unobserved_gap, separate from elapsed)",
        incidents.time_definition.basis,
        human_duration(incidents.time_definition.max_observation_gap_seconds),
        human_duration(incidents.time_definition.max_observation_gap_seconds),
    ))));

    let title = format!(
        " Metrics │ incidents={} occurrences={} (Esc back · PgUp/PgDn scroll) ",
        incidents.distinct_incidents, incidents.occurrences
    );
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(Block::bordered().title(title)),
        area,
    );
}

fn render_incidents_summary(lines: &mut Vec<Line<'static>>, incidents: &IncidentMetrics) {
    let mut line = format!(
        "Incidents (#93): distinct={} occurrences={} obs_blocked={} unobserved_gap={} ({}g) elapsed={} recurrences={}",
        incidents.distinct_incidents,
        incidents.occurrences,
        human_duration(incidents.blocked_seconds),
        human_duration(incidents.unobserved_gap_seconds),
        incidents.unobserved_gaps,
        human_duration(incidents.elapsed_seconds),
        incidents.post_deployment_recurrences
    );
    if !incidents.by_version.is_empty() {
        let versions = incidents
            .by_version
            .iter()
            .take(3)
            .map(|(ver, vm)| {
                let rate = vm
                    .incidents_per_100_tasks
                    .map_or_else(|| "n/a".to_owned(), |r| format!("{r:.1}/100"));
                format!("{ver}:{}t/{rate}", vm.tasks)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(line, " · versions [{versions}]");
    }
    lines.push(Line::raw(terminal_text(&line)));
    if !incidents.by_build.is_empty() {
        let builds = incidents
            .by_build
            .iter()
            .take(4)
            .map(|entry| {
                let build = agent_supervisor_domain::build_id_label(entry.build_id.as_deref());
                let rate = entry
                    .incidents_per_100_tasks
                    .map_or_else(|| "n/a".to_owned(), |r| format!("{r:.1}/100"));
                format!("{}+{build}:{}t/{rate}", entry.version, entry.tasks)
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(Line::raw(terminal_text(&format!(
            "  Incident builds: [{builds}]"
        ))));
    }
}
