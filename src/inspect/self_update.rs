use agent_supervisor_runtime::{
    observations::SelfUpdateObservation,
    self_update::{SelfUpdateReport, SelfUpdateStatus},
};

use super::pipeline::PipelineRow;

pub(super) fn summary(report: &SelfUpdateReport) -> String {
    match report.status {
        SelfUpdateStatus::UpToDate => "up_to_date".to_owned(),
        SelfUpdateStatus::Updated => "rebuilt release binary".to_owned(),
        SelfUpdateStatus::Skipped | SelfUpdateStatus::Failed => {
            let reason = report.reason.as_deref().unwrap_or("unknown");
            let detail = report.detail.as_deref().unwrap_or_default();
            if detail.is_empty() {
                reason.to_owned()
            } else {
                format!("{reason}: {detail}")
            }
        }
    }
}

pub(super) fn pipeline_row(update: &SelfUpdateObservation) -> Option<PipelineRow> {
    let report = &update.report;
    let (title, status, delivery, observation) = match report.status {
        SelfUpdateStatus::UpToDate => return None,
        SelfUpdateStatus::Updated => (
            "Self-update · rebuilt".to_owned(),
            "UPDATED".to_owned(),
            "Next pass runs rebuilt binary".to_owned(),
            true,
        ),
        SelfUpdateStatus::Skipped => (
            format!(
                "Self-update · {}",
                report.reason.as_deref().unwrap_or("skipped")
            ),
            "DEFERRED".to_owned(),
            "Keeping current binary".to_owned(),
            false,
        ),
        SelfUpdateStatus::Failed => (
            format!(
                "Self-update · {}",
                report.reason.as_deref().unwrap_or("failed")
            ),
            "ERROR".to_owned(),
            "Keeping current binary".to_owned(),
            false,
        ),
    };
    let origin = report
        .checkout
        .clone()
        .unwrap_or_else(|| "Supervisor · self-update".to_owned());
    let detail = format!(
        "Status        {}\nObserved at   {}\nBranch        {}\nLocal commit  {}\nOrigin main   {}\nReason        {}\nDetail        {}",
        report.status,
        update.at,
        report.branch.as_deref().unwrap_or("—"),
        report.from_commit.as_deref().unwrap_or("—"),
        report.to_commit.as_deref().unwrap_or("—"),
        report.reason.as_deref().unwrap_or("none"),
        report.detail.as_deref().unwrap_or("—")
    );
    Some(PipelineRow {
        title,
        origin,
        status,
        delivery,
        detail,
        links: Vec::new(),
        decision_id: None,
        candidate_id: None,
        terminal_id: None,
        work_id: None,
        repository: None,
        age_secs: None,
        priority_label: None,
        agent_label: None,
        badge_hint: Some(
            match report.status {
                SelfUpdateStatus::Failed => "ERR",
                SelfUpdateStatus::Skipped => "DEFER",
                SelfUpdateStatus::Updated => "UPD",
                SelfUpdateStatus::UpToDate => "OK",
            }
            .to_owned(),
        ),
        observation,
        webhook: false,
    })
}
