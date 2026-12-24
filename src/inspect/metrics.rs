use std::fmt::Write as _;

use agent_supervisor_store::{
    incidents::IncidentMetrics,
    outcome_metrics::{
        AutonomousOutcomeMetrics, OutcomeMetricsState, TaskOutcomeAggregate, TokenUsageStatus,
        TokenUsageSummary,
    },
};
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

pub(super) fn snapshot_metrics(snapshot: &Snapshot) -> AutonomousOutcomeMetrics {
    snapshot.state.as_ref().map_or_else(
        || OutcomeMetricsState::empty().aggregate(),
        |state| state.planning().outcome_metrics.aggregate(),
    )
}

pub(super) fn has_summary(snapshot: &Snapshot) -> bool {
    let m = snapshot_metrics(snapshot);
    m.enabled || m.sample_size.total_tasks > 0
}

pub(super) fn compact_header_line(snapshot: &Snapshot, narrow: bool) -> Option<Line<'static>> {
    let m = snapshot_metrics(snapshot);
    if !m.enabled && m.sample_size.total_tasks == 0 {
        return None;
    }
    let window = format_window_short(&m);
    let gaps = m.missing_coverage.gap_count();
    let tok = format_tokens_short(&m.overall.token_usage);
    let text = if narrow {
        format!(
            " Out n={} p={} auto={}/{} gap={} tok={tok}",
            m.sample_size.total_tasks,
            m.pending_work.count,
            m.overall.autonomous_merged_tasks,
            m.overall.resolved_tasks,
            gaps
        )
    } else {
        format!(
            " Outcomes [{window}] n={} res={} pend={} auto={}/{} ci1={}/{} mixed={} gaps={} tok={tok} (7:metrics)",
            m.sample_size.total_tasks,
            m.sample_size.resolved_tasks,
            m.pending_work.count,
            m.overall.autonomous_merged_tasks,
            m.overall.resolved_tasks,
            m.overall.first_ci_passed_tasks,
            m.overall.first_ci_observed_tasks,
            m.sample_size.mixed_profile_tasks,
            gaps
        )
    };
    Some(Line::styled(
        terminal_text(&text),
        Style::default().fg(Color::Cyan),
    ))
}

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, snapshot: &Snapshot, scroll: u16) {
    let m = snapshot_metrics(snapshot);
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

    lines.push(Line::styled(
        "Autonomous outcome metrics (observation-only)",
        heading,
    ));
    let state_label = if m.enabled {
        "enabled"
    } else {
        "opt-in disabled"
    };
    lines.push(Line::raw(terminal_text(&format!(
        "Status: {state_label}  ·  Window: {}  (span {}, limit {})",
        format_window_full(&m),
        human_duration(m.observation_window.observed_span_secs),
        human_duration(m.observation_window.window_secs),
    ))));
    lines.push(Line::raw(terminal_text(&format!(
        "Sample size: {} tasks ({} resolved: {} merged [{} autonomous, {} manual review], {} abandoned) · {} pending · {} attempts",
        m.sample_size.total_tasks,
        m.sample_size.resolved_tasks,
        m.sample_size.merged_tasks,
        m.overall.autonomous_merged_tasks,
        m.overall.manual_review_merged_tasks,
        m.sample_size.abandoned_tasks,
        m.pending_work.count,
        m.sample_size.total_attempts,
    ))));
    lines.push(Line::raw(terminal_text(&format!(
        "Attribution: {} single-profile · {} mixed-profile · {} unattributed  ·  Token usage: {}",
        m.sample_size.single_profile_tasks,
        m.sample_size.mixed_profile_tasks,
        m.sample_size.unattributed_tasks,
        format_tokens_full(&m.overall.token_usage),
    ))));

    render_pending_and_coverage(&mut lines, &m);
    render_incidents_summary(&mut lines, &incidents);
    render_comparable_workloads(&mut lines, &m, heading);
    render_workflow_steps(&mut lines, &m, heading);

    lines.push(Line::raw(""));
    lines.push(Line::styled("Denominators & comparison rules", heading));
    lines.push(Line::raw(terminal_text(&format!(
        "  autonomous_merge_rate = {}",
        m.denominators.autonomous_merge_rate
    ))));
    lines.push(Line::raw(terminal_text(&format!(
        "  first_ci_pass_rate    = {}",
        m.denominators.first_ci_pass_rate
    ))));
    lines.push(Line::raw(terminal_text(&format!(
        "  token_usage           = {}",
        m.denominators.token_usage
    ))));
    lines.push(Line::raw(terminal_text(&format!(
        "  incident_blocked_time = {} (consecutive blocked polls <= {}; gaps > {} tracked as unobserved_gap, separate from elapsed)",
        incidents.time_definition.basis,
        human_duration(incidents.time_definition.max_observation_gap_seconds),
        human_duration(incidents.time_definition.max_observation_gap_seconds),
    ))));
    lines.push(Line::raw(terminal_text(&format!(
        "  {}",
        m.comparison_guidance
    ))));

    let title = format!(
        " Metrics │ n={} resolved={} pending={} gaps={} (Esc back · PgUp/PgDn scroll) ",
        m.sample_size.total_tasks,
        m.sample_size.resolved_tasks,
        m.pending_work.count,
        m.missing_coverage.gap_count()
    );
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .block(Block::bordered().title(title)),
        area,
    );
}

fn render_pending_and_coverage(lines: &mut Vec<Line<'static>>, m: &AutonomousOutcomeMetrics) {
    if m.pending_work.count > 0 {
        let classes = m
            .pending_work
            .by_task_class
            .iter()
            .map(|(class, count)| format!("{class}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        let profiles = m
            .pending_work
            .by_profile
            .iter()
            .map(|(profile, count)| format!("{profile}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(Line::raw(terminal_text(&format!(
            "Pending work ({}): classes [{classes}] · profiles [{profiles}]",
            m.pending_work.count
        ))));
    } else {
        lines.push(Line::raw("Pending work: 0"));
    }

    let cov = &m.missing_coverage;
    lines.push(Line::raw(terminal_text(&format!(
        "Missing coverage: no-profile={} no-version={} mixed-ver={} no-class={} no-ci={} unknown-tok-tasks={} partial-tok-tasks={} unknown-tok-att={} partial-passes={} evicted={}",
        cov.tasks_without_profile,
        cov.tasks_without_version,
        cov.tasks_with_mixed_version,
        cov.tasks_without_task_class,
        cov.tasks_without_ci_observation,
        cov.tasks_without_token_usage,
        cov.tasks_with_partial_token_usage,
        cov.attempts_without_token_usage,
        cov.partial_read_passes,
        cov.evicted_tasks,
    ))));
    for note in &cov.notes {
        lines.push(Line::styled(
            terminal_text(&format!("  ! {note}")),
            Style::default().fg(Color::Yellow),
        ));
    }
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

fn render_comparable_workloads(
    lines: &mut Vec<Line<'static>>,
    m: &AutonomousOutcomeMetrics,
    heading: Style,
) {
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Comparable workloads (identical task_class & version only)",
        heading,
    ));
    if m.comparable_workloads.is_empty() {
        lines.push(Line::raw(
            "  No comparable workloads with known task_class and single supervisor version yet.",
        ));
        return;
    }
    for workload in &m.comparable_workloads {
        lines.push(Line::styled(
            terminal_text(&format!(
                "  Workload: class={} · version={} · pending={}",
                workload.task_class, workload.version, workload.pending_tasks
            )),
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::raw(
            "    PROFILE       N(RES)  AUTO-MERGE    1ST-CI        RETRIES  HUMAN  MEDIAN   TOKENS",
        ));
        for (profile, agg) in &workload.profiles {
            lines.push(Line::raw(terminal_text(&format_workload_row(profile, agg))));
        }
        if let Some(mixed) = &workload.mixed_profiles {
            lines.push(Line::styled(
                terminal_text(&format_workload_row("mixed", mixed)),
                Style::default().fg(Color::Yellow),
            ));
        }
    }
}

fn render_workflow_steps(
    lines: &mut Vec<Line<'static>>,
    m: &AutonomousOutcomeMetrics,
    heading: Style,
) {
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Workflow step attempts (separated from task outcomes)",
        heading,
    ));
    if m.by_workflow_step.is_empty() {
        lines.push(Line::raw("  No workflow step attempts recorded."));
        return;
    }
    lines.push(Line::raw(
        "  STEP               TASKS  ATTEMPTS  RETRIES  OK/FAIL  MEDIAN   TOKENS",
    ));
    for step in m.by_workflow_step.values() {
        let median = step
            .summary
            .elapsed_seconds
            .median_seconds
            .map_or_else(|| "-".to_owned(), human_duration);
        let tok = format_tokens_short(&step.summary.token_usage);
        lines.push(Line::raw(terminal_text(&format!(
            "  {:<18} {:<6} {:<9} {:<8} {:>2}/{:<5} {:<8} {tok}",
            step.workflow_step,
            step.distinct_tasks,
            step.summary.total_attempts,
            step.summary.retry_attempts,
            step.summary.succeeded_attempts,
            step.summary.failed_attempts,
            median,
        ))));
    }
}

pub(super) fn render_status_section(out: &mut String, snapshot: &Snapshot) {
    let m = snapshot_metrics(snapshot);
    if !m.enabled && m.sample_size.total_tasks == 0 {
        return;
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "Outcomes   window {} · sample n={} (resolved {} · merged {} [{} auto, {} manual] · abandoned {} · pending {}) · attempts {}",
        format_window_short(&m),
        m.sample_size.total_tasks,
        m.sample_size.resolved_tasks,
        m.sample_size.merged_tasks,
        m.overall.autonomous_merged_tasks,
        m.overall.manual_review_merged_tasks,
        m.sample_size.abandoned_tasks,
        m.pending_work.count,
        m.sample_size.total_attempts,
    );
    let _ = writeln!(
        out,
        "           profiles {} single · {} mixed · {} unattributed · tokens {} · coverage gaps {}",
        m.sample_size.single_profile_tasks,
        m.sample_size.mixed_profile_tasks,
        m.sample_size.unattributed_tasks,
        format_tokens_full(&m.overall.token_usage),
        m.missing_coverage.gap_count(),
    );
    for workload in &m.comparable_workloads {
        let mut parts = Vec::new();
        for (profile, agg) in &workload.profiles {
            parts.push(format!(
                "{profile} auto={}/{} ci1={}/{} tok={}",
                agg.autonomous_merged_tasks,
                agg.resolved_tasks,
                agg.first_ci_passed_tasks,
                agg.first_ci_observed_tasks,
                format_tokens_short(&agg.token_usage)
            ));
        }
        if let Some(mixed) = &workload.mixed_profiles {
            parts.push(format!(
                "mixed auto={}/{} ci1={}/{} tok={}",
                mixed.autonomous_merged_tasks,
                mixed.resolved_tasks,
                mixed.first_ci_passed_tasks,
                mixed.first_ci_observed_tasks,
                format_tokens_short(&mixed.token_usage)
            ));
        }
        let _ = writeln!(
            out,
            "           workload {}@{}: {}",
            workload.task_class,
            workload.version,
            parts.join(" | ")
        );
    }
}

fn format_workload_row(label: &str, agg: &TaskOutcomeAggregate) -> String {
    let auto = format_rate_fraction(
        agg.autonomous_merged_tasks,
        agg.resolved_tasks,
        agg.autonomous_merge_rate,
    );
    let ci = format_rate_fraction(
        agg.first_ci_passed_tasks,
        agg.first_ci_observed_tasks,
        agg.first_ci_pass_rate,
    );
    let median = agg
        .elapsed_seconds
        .median_seconds
        .map_or_else(|| "-".to_owned(), human_duration);
    let tok = format_tokens_short(&agg.token_usage);
    format!(
        "    {:<13} {:>2}({:<2})  {:<13} {:<13} {:<8} {:<6} {:<8} {tok}",
        label,
        agg.sample_size,
        agg.resolved_tasks,
        auto,
        ci,
        agg.total_retries,
        agg.tasks_with_human_intervention,
        median,
    )
}

fn format_rate_fraction(num: usize, den: usize, rate: Option<f64>) -> String {
    rate.map_or_else(
        || format!("{num}/{den} (n/a)"),
        |value| format!("{num}/{den} ({:.0}%)", value * 100.0),
    )
}

fn format_window_short(m: &AutonomousOutcomeMetrics) -> String {
    match (&m.observation_window.start, &m.observation_window.end) {
        (Some(start), Some(end)) => {
            let s: String = start.as_str().chars().take(10).collect();
            let e: String = end.as_str().chars().take(10).collect();
            format!("{s}..{e}")
        }
        _ => "empty".to_owned(),
    }
}

fn format_window_full(m: &AutonomousOutcomeMetrics) -> String {
    match (&m.observation_window.start, &m.observation_window.end) {
        (Some(start), Some(end)) => format!("{start} .. {end}"),
        _ => "no observations yet".to_owned(),
    }
}

fn format_tokens_short(usage: &TokenUsageSummary) -> String {
    match (usage.status, usage.total_tokens) {
        (TokenUsageStatus::Unknown, _) | (_, None) => "unknown".to_owned(),
        (TokenUsageStatus::Reported, Some(total)) => format_token_count(total),
        (TokenUsageStatus::Partial, Some(total)) => format!(
            "{} ({}/{} att)",
            format_token_count(total),
            usage.reported_attempts,
            usage
                .reported_attempts
                .saturating_add(usage.unknown_attempts)
        ),
    }
}

fn format_tokens_full(usage: &TokenUsageSummary) -> String {
    match (usage.status, usage.total_tokens) {
        (TokenUsageStatus::Unknown, _) | (_, None) => "unknown".to_owned(),
        (TokenUsageStatus::Reported, Some(total)) => {
            format!(
                "{} total ({} att reported)",
                format_token_count(total),
                usage.reported_attempts
            )
        }
        (TokenUsageStatus::Partial, Some(total)) => format!(
            "{} total ({} reported, {} unknown att)",
            format_token_count(total),
            usage.reported_attempts,
            usage.unknown_attempts
        ),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "human display formatting of token counts"
)]
fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}
