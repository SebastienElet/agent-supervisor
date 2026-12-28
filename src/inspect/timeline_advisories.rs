use agent_supervisor_runtime::{observations::Observations, self_update::SelfUpdateStatus};
use agent_supervisor_store::store::MachineState;

use super::{
    self_update,
    timeline::{EntryCategory, TimelineEntry, TimelineSeverity},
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
