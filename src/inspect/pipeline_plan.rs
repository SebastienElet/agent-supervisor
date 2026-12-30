use std::fmt::Write as _;

use agent_supervisor_domain::{DegradedScopes, EventId, find_ticket};
use agent_supervisor_planning::Reason;
use agent_supervisor_runtime::plan::{Plan, PlannedItem};
use agent_supervisor_store::store::MachineState;

use super::{format::normalize_work_key, pipeline::PipelineRow, rail};

pub(super) fn apply_to_pipeline(rows: &mut Vec<PipelineRow>, plan: &Plan) {
    for item in &plan.items {
        let route_detail = route_detail_lines(item);
        let priority_label = Some(format!("{:?}", item.candidate.priority));
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.decision_id.as_deref() == Some(&item.candidate.id))
        {
            row.candidate_id = Some(item.candidate.id.clone());
            row.work_id = Some(item.candidate.work_id.clone());
            if row.repository.is_none() {
                row.repository = item.candidate.repository.as_ref().map(ToString::to_string);
            }
            row.priority_label = priority_label;
            if row.status == "PENDING"
                && matches!(
                    item.reason,
                    Reason::WaitDependency
                        | Reason::DependencyConfirmation
                        | Reason::RunningDependencyConflict
                )
            {
                item.reason.as_str().clone_into(&mut row.status);
            }
            row.observation |= item.excluded();
            row.delivery.clone_from(&item.explanation);
            row.detail.push_str("\nPlanning      ");
            row.detail.push_str(&item.explanation);
            row.detail.push_str(&route_detail);
        } else if !is_duplicate_degraded_issue(rows, item) {
            let mut detail = item.explanation.clone();
            detail.push_str(&route_detail);
            rows.push(PipelineRow {
                title: format!("{:?} · {}", item.candidate.kind, item.candidate.work_id),
                origin: item
                    .candidate
                    .repository
                    .as_ref()
                    .map_or_else(|| "Unresolved repository".to_owned(), ToString::to_string),
                status: item.reason.as_str().to_owned(),
                delivery: item.explanation.clone(),
                detail,
                candidate_id: Some(item.candidate.id.clone()),
                work_id: Some(item.candidate.work_id.clone()),
                repository: item.candidate.repository.as_ref().map(ToString::to_string),
                priority_label,
                observation: item.excluded(),
                ..PipelineRow::default()
            });
        }
    }
}

pub(super) fn is_closed_ticket_row(
    row: &PipelineRow,
    state: Option<&MachineState>,
    planned: &Plan,
) -> bool {
    let Some(decision_id) = row.decision_id.as_deref() else {
        return false;
    };
    if let Some(work_id) = row.work_id.as_deref() {
        let normalized = normalize_work_key(work_id);
        if planned.items.iter().any(|item| {
            normalize_work_key(&item.candidate.work_id) == normalized
                && (item.reason == Reason::Closed || (item.candidate.issue && !item.candidate.open))
        }) {
            return true;
        }
    }
    let Some(state) = state else {
        return false;
    };
    let Some(decision) = state
        .decisions()
        .iter()
        .find(|decision| decision.id().as_str() == decision_id)
    else {
        return false;
    };
    decision.event_ids().iter().any(|event| {
        let (EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        }) = event
        else {
            return false;
        };
        state.adapters().values().any(|adapter| {
            if !adapter.adapter().supports_tracker(*tracker) {
                return false;
            }
            let degraded = DegradedScopes::from_adapter_result(adapter);
            let current = find_ticket(state.adapters(), *tracker, ticket_id);
            if degraded.covers_ticket(*tracker, ticket_id, current) {
                return false;
            }
            current.is_none_or(|ticket| {
                matches!(
                    ticket.state().as_str(),
                    "closed" | "done" | "canceled" | "cancelled" | "completed"
                )
            })
        })
    })
}

fn is_duplicate_degraded_issue(rows: &[PipelineRow], item: &PlannedItem) -> bool {
    if item.reason != Reason::Degraded || !item.candidate.is_ticket_start() {
        return false;
    }
    let candidate_work = normalize_work_key(&item.candidate.work_id);
    rows.iter().any(|row| {
        row.decision_id.is_some()
            && row.title.starts_with("Ticket · ")
            && !row.observation
            && !rail::is_closed_status(&row.status)
            && row
                .work_id
                .as_deref()
                .is_some_and(|work_id| normalize_work_key(work_id) == candidate_work)
    })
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

#[cfg(test)]
mod tests {
    use std::error::Error;

    use agent_supervisor_domain::{RepositoryId, Timestamp};
    use agent_supervisor_planning::{
        Candidate, CandidateKind, CapacityCounters, Priority, Readiness, Reason, StepTrigger,
    };
    use agent_supervisor_runtime::plan::{Plan, PlannedItem, ResolvedCap};

    use super::apply_to_pipeline;
    use crate::inspect::pipeline::PipelineRow;

    fn degraded_issue_item(work_id: &str) -> Result<PlannedItem, Box<dyn Error>> {
        let repo = work_id
            .rsplit_once('#')
            .map(|(repo, _)| RepositoryId::parse(repo))
            .transpose()?;
        Ok(PlannedItem {
            candidate: Candidate {
                id: format!("issue:{work_id}"),
                work_id: work_id.to_owned(),
                repository: repo,
                human_request: None,
                trigger: StepTrigger::Automatic,
                readiness: Readiness::Ready,
                step_score: None,
                kind: CandidateKind::Issue,
                issue: true,
                resume_authorized: false,
                priority: Priority::P2,
                queued_at: Timestamp::parse("2026-12-15T14:00:00Z")?,
                author: Some("alice".into()),
                assignees: vec!["alice".into()],
                labels: Vec::new(),
                open: true,
                linked_pr: false,
                active_session: false,
                metadata_complete: true,
                dependencies: Vec::new(),
                available: false,
            },
            reason: Reason::Degraded,
            handled_guard: None,
            explanation: "WAIT DEGRADED".to_owned(),
            next_retry_at: None,
            provider_pool: None,
            profile: None,
            skipped_profiles: Vec::new(),
        })
    }

    #[test]
    fn skips_duplicate_degraded_issue_when_active_ticket_row_exists() -> Result<(), Box<dyn Error>>
    {
        let mut rows = vec![PipelineRow {
            title: "Ticket · open".to_owned(),
            origin: "github_issues:acme/service#42".to_owned(),
            status: "SENT".to_owned(),
            delivery: "Grok Bot · sent".to_owned(),
            decision_id: Some("dec-42".to_owned()),
            work_id: Some("github_issues:acme/service#42".to_owned()),
            repository: Some("acme/service".to_owned()),
            ..PipelineRow::default()
        }];
        let plan = Plan {
            items: vec![
                degraded_issue_item("acme/service#42")?,
                degraded_issue_item("acme/service#99")?,
            ],
            capacity: CapacityCounters::default(),
            new_starts_per_pass: ResolvedCap::default(),
            input: None,
        };

        apply_to_pipeline(&mut rows, &plan);

        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.title == "Ticket · open" && row.status == "SENT")
        );
        assert!(
            !rows
                .iter()
                .any(|row| row.title == "Issue · acme/service#42" && row.status == "DEGRADED")
        );
        assert!(
            rows.iter()
                .any(|row| row.title == "Issue · acme/service#99" && row.status == "DEGRADED")
        );
        Ok(())
    }

    #[test]
    fn keeps_degraded_issue_when_existing_ticket_row_is_closed() -> Result<(), Box<dyn Error>> {
        let mut rows = vec![PipelineRow {
            title: "Ticket · open".to_owned(),
            origin: "github_issues:acme/service#42".to_owned(),
            status: "OBSOLETE".to_owned(),
            delivery: "Decision obsolete".to_owned(),
            decision_id: Some("dec-42".to_owned()),
            work_id: Some("github_issues:acme/service#42".to_owned()),
            repository: Some("acme/service".to_owned()),
            ..PipelineRow::default()
        }];
        let plan = Plan {
            items: vec![degraded_issue_item("acme/service#42")?],
            capacity: CapacityCounters::default(),
            new_starts_per_pass: ResolvedCap::default(),
            input: None,
        };

        apply_to_pipeline(&mut rows, &plan);

        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.title == "Issue · acme/service#42" && row.status == "DEGRADED")
        );
        Ok(())
    }
}
