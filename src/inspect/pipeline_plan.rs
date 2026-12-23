use std::fmt::Write as _;

use agent_supervisor_runtime::plan::{Plan, PlannedItem};

pub(super) fn apply_to_pipeline(rows: &mut Vec<super::pipeline::PipelineRow>, plan: &Plan) {
    for item in &plan.items {
        let route_detail = route_detail_lines(item);
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.decision_id.as_deref() == Some(&item.candidate.id))
        {
            row.candidate_id = Some(item.candidate.id.clone());
            row.observation |= item.excluded();
            row.delivery.clone_from(&item.explanation);
            row.detail.push_str("\nPlanning      ");
            row.detail.push_str(&item.explanation);
            row.detail.push_str(&route_detail);
        } else {
            let mut detail = item.explanation.clone();
            detail.push_str(&route_detail);
            rows.push(super::pipeline::PipelineRow {
                title: format!("{:?} · {}", item.candidate.kind, item.candidate.work_id),
                origin: item
                    .candidate
                    .repository
                    .as_ref()
                    .map_or_else(|| "Unresolved repository".to_owned(), ToString::to_string),
                status: item.reason.as_str().to_owned(),
                delivery: item.explanation.clone(),
                detail,
                links: Vec::new(),
                decision_id: None,
                candidate_id: Some(item.candidate.id.clone()),
                terminal_id: None,
                observation: item.excluded(),
                webhook: false,
            });
        }
    }
}

fn route_detail_lines(item: &PlannedItem) -> String {
    let mut out = String::new();
    if let Some(profile) = &item.profile {
        let _ = write!(out, "\nProfile       {profile}");
    } else if let Some(pool) = &item.provider_pool {
        let _ = write!(out, "\nProvider pool {pool}");
    }
    if let Some(next_retry) = &item.next_retry_at {
        let _ = write!(out, "\nNext retry    {next_retry}");
    }
    for skipped in &item.skipped_profiles {
        let _ = write!(out, "\nSkipped       {skipped}");
    }
    out
}
