use agent_supervisor_runtime::{
    observations::SelfUpdateObservation,
    self_update::{SelfUpdateReport, SelfUpdateStatus},
};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use super::{pipeline::PipelineRow, terminal_text};

pub(super) fn event_line(update: &SelfUpdateObservation) -> String {
    format!(
        "{} self_update {} {}",
        update.at,
        update.report.status,
        summary(&update.report)
    )
}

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

pub(super) fn header_line(update: &SelfUpdateObservation) -> Option<Line<'static>> {
    let color = match update.report.status {
        SelfUpdateStatus::Failed => Color::Red,
        SelfUpdateStatus::Skipped => Color::Yellow,
        SelfUpdateStatus::UpToDate | SelfUpdateStatus::Updated => return None,
    };
    let text = format!(
        " Self-update {}: {} · keeping current binary",
        update.report.status,
        summary(&update.report)
    );
    Some(Line::from(Span::styled(
        terminal_text(&text),
        Style::default().fg(color),
    )))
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
        observation,
        webhook: false,
    })
}
