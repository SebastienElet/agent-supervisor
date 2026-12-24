use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, Forge, NonEmptyText, TicketKey, Timestamp, Tracker,
};
use agent_supervisor_store::{
    claims::ClaimStore,
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, StatePaths,
        StateStore,
    },
};

use super::{DegradedScopes, RunError, evaluate::KIND_ISSUE_START};
use crate::plan::PlanPolicy;

pub(super) fn enqueue_open_issues(
    state: &mut MachineState,
    paths: &StatePaths,
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    now: &Timestamp,
    sessions: &[TicketKey],
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let store = StateStore::new(paths.root(), paths.mode());
    let claims = ClaimStore::new(paths.clone());
    let mut created = Vec::new();
    let tickets: Vec<_> = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| {
            ticket.tracker() == Tracker::GithubIssues
                && ticket.state().as_str() == "open"
                && !ticket.has_open_pull_request()
        })
        .cloned()
        .collect();
    for ticket in tickets {
        let candidate = super::planning::issue_candidate(
            &ticket,
            format!("issue:{}", ticket.key()),
            sessions,
            now,
        );
        if crate::plan::eligibility(&candidate, policy).is_some() {
            continue;
        }
        if sessions.contains(ticket.key())
            || state
                .planning()
                .executions
                .contains_key(ticket.key().as_str())
        {
            continue;
        }
        let event = ticket.event_id();
        let key = crate::control::work_key(&event);
        if ignored.contains(&key)
            || degraded.get(&AdapterId::Github).is_none_or(|scopes| {
                scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(&ticket))
            })
        {
            continue;
        }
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
        if related.iter().any(|decision| {
            decision.status().is_active() && !super::dispatch::is_notification(decision)
        }) {
            continue;
        }
        if is_completed_or_leased(&related, &event, &claims, &store)? {
            continue;
        }
        let kind = DecisionKind::parse(KIND_ISSUE_START).map_err(RunError::Store)?;
        let base_id =
            derive_decision_id(&kind, std::slice::from_ref(&event)).map_err(RunError::Store)?;
        let id =
            DecisionId::parse(format!("{base_id}-{}", related.len())).map_err(RunError::Store)?;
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

fn is_completed_or_leased(
    related: &[&DecisionRecord],
    event: &EventId,
    claims: &ClaimStore,
    store: &StateStore,
) -> Result<bool, RunError> {
    for decision in related {
        if claims
            .read_lease(decision.id())
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?
            .is_some()
        {
            return Ok(true);
        }
        if decision.event_ids().contains(event)
            && ((decision.status() == DecisionStatus::Handled
                && decision.last_claim_number().is_some())
                || store
                    .read_handled_record(decision.id())
                    .map_err(RunError::Store)?
                    .is_some())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn is_personal(decision: &DecisionRecord, state: &MachineState) -> bool {
    decision.event_ids().iter().all(|event| match event {
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => pr.forge() == Forge::Github,
        EventId::Ticket { tracker, .. } | EventId::TicketComment { tracker, .. } => {
            *tracker == Tracker::GithubIssues
        }
        EventId::Herdr { .. } => state.adapter_memory(AdapterId::Github).is_some(),
    })
}

pub fn may_dispatch(decision: &DecisionRecord, state: &MachineState) -> bool {
    is_personal(decision, state)
        && (decision.kind().as_str() != KIND_ISSUE_START
            || !state.decisions().iter().any(|other| {
                other.id() != decision.id()
                    && !super::dispatch::is_notification(other)
                    && (matches!(
                        other.status(),
                        DecisionStatus::Sent | DecisionStatus::Claimed
                    ) || other.has_unverified_direct_submission())
                    && other.event_ids().iter().any(|event| {
                        decision.event_ids().iter().any(|own| {
                            crate::control::work_key(own) == crate::control::work_key(event)
                        })
                    })
            }))
}

pub fn has_active_session(
    decision: &DecisionRecord,
    state: &MachineState,
    sessions: &[TicketKey],
) -> bool {
    decision.event_ids().iter().any(|event| match event {
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => state
            .adapters()
            .values()
            .flat_map(AdapterResult::tickets)
            .any(|ticket| {
                ticket.tracker() == *tracker
                    && ticket.id() == ticket_id
                    && sessions.contains(ticket.key())
            }),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. }
        | EventId::Herdr { .. } => false,
    })
}
