use std::collections::BTreeSet;

use agent_supervisor_runtime::{
    observations::Observations, self_update::SelfUpdateStatus, worktree_overlaps::OverlapSeverity,
};
use agent_supervisor_store::store::MachineState;

use super::{
    format::normalize_work_key,
    self_update,
    timeline::{EntryCategory, TimelineEntry, TimelineSeverity, repo_from_work_id},
};

pub(super) fn collect_cleanups(state: &MachineState, entries: &mut Vec<TimelineEntry>) {
    for record in state.cleanups() {
        let work_id = format!("{}#{}", record.repository, record.number);
        let github_work = format!("github:{work_id}");
        for event in &record.events {
            let mut entry = TimelineEntry::new(
                event.at.to_string(),
                EntryCategory::Cleanup,
                TimelineSeverity::Info,
                "CLEANUP",
                format!("cleanup {work_id} {}", event.outcome),
            );
            entry.work_ids = vec![work_id.clone(), github_work.clone()];
            entry.repository = Some(record.repository.to_string());
            entries.push(entry);
        }
    }
    for record in state.tab_closes() {
        for event in &record.events {
            let mut entry = TimelineEntry::new(
                event.at.to_string(),
                EntryCategory::Cleanup,
                TimelineSeverity::Info,
                "TAB_CLOSE",
                format!("tab_close {} {}", record.work_id, event.outcome),
            );
            entry.work_ids = vec![record.work_id.clone(), normalize_work_key(&record.work_id)];
            entry.repository = record.repository.as_ref().map(ToString::to_string);
            entry.terminal_id = Some(record.terminal_id.clone());
            entries.push(entry);
        }
    }
}

pub(super) fn collect_overlaps(observations: &Observations, entries: &mut Vec<TimelineEntry>) {
    let Some(report) = observations
        .worktree_overlaps
        .as_ref()
        .filter(|report| report.enabled)
    else {
        return;
    };
    let at = observations
        .passes
        .last()
        .map(|pass| pass.at.to_string())
        .or_else(|| {
            observations
                .state_updated_at
                .as_ref()
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "0000-00-00T00:00:00Z".to_owned());
    for advisory in &report.advisories {
        let mut work_ids = BTreeSet::new();
        for side in [&advisory.left, &advisory.right] {
            if let Some(key) = &side.issue_key {
                work_ids.insert(key.clone());
                work_ids.insert(normalize_work_key(key));
            }
            work_ids.insert(side.workspace_id.clone());
        }
        let left = advisory
            .left
            .issue_key
            .as_deref()
            .unwrap_or(&advisory.left.workspace_id);
        let right = advisory
            .right
            .issue_key
            .as_deref()
            .unwrap_or(&advisory.right.workspace_id);
        let severity = match advisory.severity {
            OverlapSeverity::OverlappingHunks => TimelineSeverity::Error,
            OverlapSeverity::NearbyHunks | OverlapSeverity::SharedPaths => {
                TimelineSeverity::Warning
            }
        };
        let mut entry = TimelineEntry::new(
            at.clone(),
            EntryCategory::Overlap,
            severity,
            "OVERLAP",
            format!(
                "{}: {left} <-> {right} ({} paths)",
                advisory.severity.label(),
                advisory.paths.len()
            ),
        );
        entry.work_ids = work_ids.into_iter().collect();
        entry.repository = Some(advisory.repository.clone());
        entries.push(entry);
    }
}

pub(super) fn collect_loop_warnings(observations: &Observations, entries: &mut Vec<TimelineEntry>) {
    let Some(report) = observations
        .loop_warnings
        .as_ref()
        .filter(|report| report.enabled)
    else {
        return;
    };
    for warning in &report.active_warnings {
        let target = warning
            .task
            .as_deref()
            .unwrap_or(warning.subject_key.as_str());
        let detail = warning.error_class.map_or_else(
            || format!("cycles={}/{}", warning.count, warning.threshold),
            |class| format!("{class} ({}/{})", warning.count, warning.threshold),
        );
        let linked = if warning.confirmed_incident.is_some() {
            " · Warning only · linked incident"
        } else {
            ""
        };
        let mut entry = TimelineEntry::new(
            warning.last_seen.to_string(),
            EntryCategory::LoopWarning,
            TimelineSeverity::Warning,
            "LOOP",
            format!("{} {target}: {detail}{linked}", warning.kind.label()),
        );
        if let Some(task) = &warning.task {
            entry.work_ids = vec![task.clone(), normalize_work_key(task)];
            entry.repository = repo_from_work_id(task);
        }
        entry.terminal_id = warning.terminal_id.as_ref().map(ToString::to_string);
        entry.session_id = warning.session.as_ref().map(ToString::to_string);
        entries.push(entry);
    }
}

pub(super) fn collect_self_update(observations: &Observations, entries: &mut Vec<TimelineEntry>) {
    let Some(update) = &observations.last_self_update else {
        return;
    };
    let severity = match update.report.status {
        SelfUpdateStatus::Failed => TimelineSeverity::Error,
        SelfUpdateStatus::Skipped => TimelineSeverity::Warning,
        SelfUpdateStatus::Updated => TimelineSeverity::Success,
        SelfUpdateStatus::UpToDate => TimelineSeverity::Quiet,
    };
    let mut entry = TimelineEntry::new(
        update.at.to_string(),
        EntryCategory::SelfUpdate,
        severity,
        "UPDATE",
        format!(
            "self-update {}: {}",
            update.report.status,
            self_update::summary(&update.report)
        ),
    );
    entry.quiet_pass = update.report.status == SelfUpdateStatus::UpToDate;
    entries.push(entry);
}
