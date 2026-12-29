mod policy;

pub(super) use policy::may_dispatch as may_dispatch_for_policy;
pub(super) use policy::preserve_uncertain_ticket_submissions;
pub use policy::{has_active_session, is_personal, may_dispatch};

use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DependencyResolution, EventId, NonEmptyText, Ticket, Timestamp,
    Tracker,
};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    derive_decision_id,
    planning::Execution,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
        StatePaths,
    },
};

use super::{
    DegradedScopes, RunError,
    evaluate::{KIND_ISSUE_START, KIND_TICKET_COMMENT},
};
use crate::plan::PlanPolicy;

const MAX_TICKET_STARTS: usize = 3;

pub(super) fn enqueue_open_issues(
    state: &mut MachineState,
    paths: &StatePaths,
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    now: &Timestamp,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    if herdr.has_unresolved_workspaces() {
        return Ok(Vec::new());
    }
    let sessions = herdr.active_issue_sessions();
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut created = Vec::new();
    let tickets: Vec<_> = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| can_start_ticket(ticket))
        .cloned()
        .collect();
    for ticket in tickets {
        let mut candidate = super::planning::issue_candidate(
            &ticket,
            format!("issue:{}", ticket.key()),
            sessions,
            now,
        );
        if ticket.tracker() == Tracker::Linear {
            let Some(repo) = policy
                .candidate_repository(&candidate)
                .filter(|repo| policy.workflow_resolutions.contains_key(*repo))
            else {
                continue;
            };
            candidate.repository = Some(repo.clone());
        }
        super::pr_links::apply_ticket_publication(&mut candidate, state, policy, degraded);
        let adapter_id = match ticket.tracker() {
            Tracker::GithubIssues => AdapterId::Github,
            Tracker::Linear => AdapterId::Linear,
            Tracker::GitlabIssues => continue,
        };
        let work = ticket.key().as_str();
        let execution = state.planning().executions.get(work);
        let event = ticket.event_id();
        let blocked = [
            crate::plan::eligibility(&candidate, policy).is_some(),
            crate::lifecycle::legacy_ticket_excluded_by_lifecycle(state, &ticket, policy),
            state.planning().session_cleanups.values().any(|record| {
                record.work_id == work
                    && record.blocks_ticket_start()
                    && (!record.requires_publication_check()
                        || super::pr_links::ready_cleanup_merged(state, record))
            }),
            sessions.contains(ticket.key()),
            execution.is_some_and(|exec| !exec.verified || !exec.is_completion_confirmed()),
            completed_ticket_revision(state, work, std::slice::from_ref(&event)),
            delivered_ticket_revision(state, work, std::slice::from_ref(&event), policy),
            candidate
                .dependencies
                .iter()
                .any(|dep| dep.resolution != DependencyResolution::Completed),
            ignored.contains(&crate::control::work_key(&event)),
            degraded.get(&adapter_id).is_none_or(|scopes| {
                scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(&ticket))
            }),
        ]
        .into_iter()
        .any(std::convert::identity);
        if blocked {
            continue;
        }
        let Some(attempt) = next_ticket_start(state, &ticket, execution, |decision| {
            !is_unresolved_pending_comment(decision, state, herdr, policy)
        }) else {
            continue;
        };
        let kind = DecisionKind::parse(KIND_ISSUE_START).map_err(RunError::Store)?;
        let base_id =
            derive_decision_id(&kind, std::slice::from_ref(&event)).map_err(RunError::Store)?;
        let id = DecisionId::parse(format!("{base_id}-{attempt}")).map_err(RunError::Store)?;
        let reason = NonEmptyText::parse(format!(
            "Eligible issue {}; no open pull request or active supervisor session",
            ticket.key()
        ))
        .map_err(RunError::Validation)?;
        state
            .insert_pending_decision(
                DecisionRecord::new_pending(id.clone(), kind, vec![event], reason, now.clone())
                    .map_err(RunError::Store)?,
            )
            .map_err(RunError::Store)?;
        created.push(id);
    }
    Ok(created)
}

pub(super) fn has_handled_ticket_revision(state: &MachineState, events: &[EventId]) -> bool {
    state.history().iter().any(|origin| {
        origin.status() == DecisionStatus::Handled
            && !super::dispatch::is_notification(origin)
            && events.iter().any(|event| {
                matches!(event, EventId::Ticket { .. }) && origin.event_ids().contains(event)
            })
    })
}

pub(super) fn delivered_ticket_revision(
    state: &MachineState,
    work: &str,
    events: &[EventId],
    policy: &PlanPolicy,
) -> bool {
    has_handled_ticket_revision(state, events)
        && super::pr_links::work_is_published(state, work, policy)
}

pub(super) fn completed_ticket_revision(
    state: &MachineState,
    work: &str,
    events: &[EventId],
) -> bool {
    state
        .planning()
        .executions
        .get(work)
        .filter(|execution| {
            execution.submitted && execution.verified && execution.is_completion_confirmed()
        })
        .and_then(|execution| DecisionId::parse(&execution.decision_id).ok())
        .and_then(|id| state.find_decision(&id))
        .is_some_and(|origin| {
            origin.status() == DecisionStatus::Handled
                && events.iter().any(|event| {
                    matches!(event, EventId::Ticket { .. }) && origin.event_ids().contains(event)
                })
        })
}

fn is_unresolved_pending_comment(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> bool {
    decision.kind().as_str() == KIND_TICKET_COMMENT
        && decision.status() == DecisionStatus::Pending
        && !decision.has_unverified_direct_submission()
        && super::planning::decision_candidate(decision, state, herdr).is_some_and(|candidate| {
            policy
                .candidate_repository(&candidate)
                .and_then(|repo| policy.workflow_resolutions.get(repo))
                .is_some_and(|resolution| {
                    super::dispatch::resolved_step_for_candidate(
                        resolution,
                        &candidate,
                        Some(decision),
                        state,
                    )
                    .is_err()
                })
        })
}

fn next_ticket_start(
    state: &MachineState,
    ticket: &Ticket,
    execution: Option<&Execution>,
    blocks_start: impl Fn(&DecisionRecord) -> bool,
) -> Option<usize> {
    let event = ticket.event_id();
    let key = crate::control::work_key(&event);
    let work = ticket.key().as_str();
    let related: Vec<_> = state
        .decisions()
        .iter()
        .chain(state.history())
        .filter(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| crate::control::work_key(event) == key)
        })
        .collect();
    let terminal = execution.map(|execution| execution.terminal_id.as_str());
    let blocked = [
        related.iter().any(|decision| {
            decision.status().is_active()
                && !super::dispatch::is_notification(decision)
                && blocks_start(decision)
        }),
        state.decisions().iter().any(|decision| {
            super::human::blocks_ticket_restart(state, decision, work, &event, terminal)
        }),
        related.iter().any(|decision| {
            decision.kind().as_str() == KIND_ISSUE_START
                && decision
                    .human_context()
                    .is_some_and(|context| context.question.is_some())
        }),
        related
            .iter()
            .filter(|decision| {
                decision.kind().as_str() == KIND_ISSUE_START
                    && decision.transitions().iter().any(|transition| {
                        matches!(
                            transition.to(),
                            DecisionStatus::Sent | DecisionStatus::Handled
                        )
                    })
            })
            .count()
            >= MAX_TICKET_STARTS,
        related.iter().any(|decision| {
            decision.kind().as_str() == KIND_ISSUE_START
                && decision.delivery_channel() != Some(DeliveryChannel::Direct)
                && decision.event_ids().contains(&event)
                && decision.last_claim_number().is_some()
                && decision.status() == DecisionStatus::Handled
        }),
    ]
    .into_iter()
    .any(std::convert::identity);
    (!blocked).then_some(related.len())
}

fn can_start_ticket(ticket: &Ticket) -> bool {
    !ticket.has_open_pull_request()
        && !ticket.forge_pull_requests_unavailable()
        && ticket.scheduling().unresolved_pull_requests.is_empty()
        && matches!(
            (ticket.tracker(), ticket.state().as_str()),
            (Tracker::GithubIssues, "open") | (Tracker::Linear, "backlog" | "todo" | "in_progress")
        )
}
