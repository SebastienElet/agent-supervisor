use std::fmt::Write as _;

use agent_supervisor_runtime::{
    run::{RunReport, RunStatus},
    self_update::{SelfUpdateReport, SelfUpdateStatus},
};

pub(super) fn format_human_summary(report: &RunReport) -> String {
    if report.status == RunStatus::LockedBusy {
        return format!(
            "run [{}] locked_busy: another pass is already active",
            report.mode
        );
    }
    let route_agent = report
        .route
        .as_ref()
        .map_or("none", |decision| decision.agent.as_str());
    let label = if report.preview {
        "tick --dry-run"
    } else {
        "run"
    };
    let herdr_agents = report.herdr.map_or(0, |counters| counters.agents);
    let (supervisor_agents, manual_agents) = report.plan.as_ref().map_or((0, 0), |plan| {
        (plan.capacity.active.used, plan.capacity.manual)
    });
    let mut summary = format!(
        "{label} [{} {}]: events_detected={} decisions_needed={} (created={}, obsoleted={}, deferred={}) wakeups={} route={} herdr_agents={herdr_agents} supervisor_agents={supervisor_agents} manual_agents={manual_agents}",
        report.mode,
        report.status,
        report.counters.events_detected,
        report.counters.decisions_needed,
        report.counters.decisions_created,
        report.counters.decisions_obsoleted,
        report.counters.decisions_deferred,
        report.counters.wakeups,
        route_agent,
    );
    if let Some(plan) = &report.plan {
        let _ = write!(
            summary,
            " new_starts_per_pass={} ({})",
            plan.new_starts_per_pass.value, plan.new_starts_per_pass.origin,
        );
    }
    if let Some(session_events) = &report.session_events {
        let _ = write!(
            summary,
            " session_events(ingested={}, duplicate={}, late={}, stale_attempt={}, malformed={})",
            session_events.ingested,
            session_events.duplicate,
            session_events.late,
            session_events.stale_attempt,
            session_events.malformed,
        );
    }
    if let Some(plan) = &report.plan {
        for item in &plan.items {
            if item.profile.is_some() || !item.skipped_profiles.is_empty() {
                let selected = item
                    .profile
                    .as_ref()
                    .map_or_else(|| "no agent available".to_owned(), ToString::to_string);
                let _ = write!(
                    summary,
                    "\n{}: {} · {}",
                    item.candidate.work_id,
                    selected,
                    item.reason.as_str()
                );
                if !item.skipped_profiles.is_empty() {
                    let skipped = item
                        .skipped_profiles
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = write!(summary, " · skipped {skipped}");
                }
            }
        }
    }
    append_webhook_summary(&mut summary, report);
    if let Some(update) = &report.self_update {
        let _ = write!(summary, "\nself_update: {}", format_self_update(update));
    }
    append_worktree_overlaps(&mut summary, report);
    append_loop_warnings(&mut summary, report);
    summary
}

fn append_webhook_summary(summary: &mut String, report: &RunReport) {
    for delivery in &report.webhook_deliveries {
        let _ = write!(
            summary,
            "\nwebhook: destination={}",
            delivery.destination_label()
        );
        if let Some(context) = &delivery.context {
            let _ = write!(summary, " context={context}");
        }
        let _ = write!(
            summary,
            " status={} delivery_id={} decisions={}",
            delivery.status_code,
            delivery.delivery_id,
            delivery.decisions.len()
        );
    }
    for blocked in &report.blocked_webhooks {
        let _ = write!(
            summary,
            "\nwebhook_blocked: decision={} reason={}",
            blocked.decision_id, blocked.reason
        );
    }
}

fn append_worktree_overlaps(summary: &mut String, report: &RunReport) {
    if let Some(overlaps) = report.worktree_overlaps.as_ref().filter(|overlaps| {
        overlaps.enabled && (!overlaps.advisories.is_empty() || !overlaps.complete_coverage)
    }) {
        let coverage = if overlaps.complete_coverage {
            "complete"
        } else {
            "incomplete"
        };
        let _ = write!(
            summary,
            "\nworktree_overlaps: pairs={} coverage={coverage} gaps={}",
            overlaps.advisories.len(),
            overlaps.coverage_gaps.len()
        );
    }
}

fn append_loop_warnings(summary: &mut String, report: &RunReport) {
    if let Some(loops) = report
        .loop_warnings
        .as_ref()
        .filter(|loops| loops.enabled && !loops.active_warnings.is_empty())
    {
        let _ = write!(
            summary,
            "\nloop_warnings: active={} episodes={}",
            loops.active_warnings.len(),
            loops.counters.episodes_emitted
        );
    }
}

pub(super) fn format_self_update(update: &SelfUpdateReport) -> String {
    match update.status {
        SelfUpdateStatus::UpToDate => {
            let commit = update.from_commit.as_deref().map(short_commit);
            commit.map_or_else(
                || "up_to_date".to_owned(),
                |sha| format!("up_to_date ({sha})"),
            )
        }
        SelfUpdateStatus::Updated => {
            let range = match (update.from_commit.as_deref(), update.to_commit.as_deref()) {
                (Some(from), Some(to)) => format!(" {}..{}", short_commit(from), short_commit(to)),
                _ => String::new(),
            };
            format!("updated{range} (next pass runs rebuilt binary)")
        }
        SelfUpdateStatus::Skipped | SelfUpdateStatus::Failed => {
            let reason = update.reason.as_deref().unwrap_or("unknown");
            let detail = update.detail.as_deref().unwrap_or_default();
            if detail.is_empty() {
                format!("{} ({reason}); keeping current binary", update.status)
            } else {
                format!(
                    "{} ({reason}): {detail}; keeping current binary",
                    update.status
                )
            }
        }
    }
}

fn short_commit(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}
