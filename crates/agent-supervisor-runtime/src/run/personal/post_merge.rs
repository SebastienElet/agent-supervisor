use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, DependencyResolution, NonEmptyText, Ticket, TicketKey, Timestamp,
    Tracker, find_ticket,
};
use agent_supervisor_planning::Candidate;
use agent_supervisor_store::{
    planning::{Execution, PostMergeValidation},
    store::{DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState},
};

use crate::{
    plan::PlanPolicy,
    run::{
        DegradedScopes, KIND_POST_MERGE_VALIDATION, RunError, hashed_decision_id,
        mark_decisions_obsolete,
    },
};

pub(in crate::run) fn reconcile_post_merge_validations(
    state: &mut MachineState,
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    now: &Timestamp,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let Some(linear_degraded) = degraded.get(&AdapterId::Linear) else {
        return Ok(Vec::new());
    };
    let linear_tickets: Vec<Ticket> = state
        .adapters()
        .values()
        .filter(|adapter| adapter.adapter() == AdapterId::Linear)
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| ticket.tracker() == Tracker::Linear)
        .cloned()
        .collect();

    for ticket in &linear_tickets {
        if linear_degraded.covers_ticket(Tracker::Linear, ticket.id(), Some(ticket))
            || forge_evidence_unavailable(ticket, policy, degraded)
        {
            continue;
        }
        let work = ticket.key().as_str();
        let has_open_pr = ticket.has_open_pull_request()
            || !ticket.scheduling().linked_pull_requests.is_empty()
            || crate::run::pr_links::has_open_linked_pr(state, work, policy);
        if !policy.is_post_merge_validation_request(ticket) || has_open_pr {
            continue;
        }
        let entry = state
            .planning_mut()
            .post_merge_validations
            .entry(work.to_owned())
            .or_insert(PostMergeValidation {
                episode: 1,
                active: true,
                decision_id: None,
            });
        if !entry.active {
            entry.active = true;
            entry.episode = entry.episode.saturating_add(1);
            entry.decision_id = None;
        }
    }

    let active_works: Vec<String> = state
        .planning()
        .post_merge_validations
        .iter()
        .filter(|(_, entry)| entry.active)
        .map(|(work, _)| work.clone())
        .collect();
    let mut deactivated_works = Vec::new();
    let mut deactivated_decisions = BTreeSet::new();
    for work in active_works {
        let ticket = linear_tickets
            .iter()
            .find(|ticket| ticket.key().as_str() == work);
        let degraded_for_work = ticket.map_or_else(
            || linear_degraded.covers_any_ticket(Tracker::Linear),
            |ticket| {
                linear_degraded.covers_ticket(Tracker::Linear, ticket.id(), Some(ticket))
                    || forge_evidence_unavailable(ticket, policy, degraded)
            },
        );
        if degraded_for_work {
            continue;
        }
        let still_active = ticket.is_some_and(|ticket| {
            let has_open_pr = ticket.has_open_pull_request()
                || !ticket.scheduling().linked_pull_requests.is_empty()
                || crate::run::pr_links::has_open_linked_pr(state, &work, policy);
            policy.is_post_merge_validation_request(ticket) && !has_open_pr
        });
        if !still_active {
            if let Some(entry) = state.planning_mut().post_merge_validations.get_mut(&work) {
                if let Some(id) = entry.decision_id.take() {
                    deactivated_decisions.insert(id);
                }
                entry.active = false;
            }
            deactivated_works.push(work);
        }
    }

    if deactivated_works.is_empty() {
        return Ok(Vec::new());
    }
    let obsolete: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                && decision.kind().as_str() == KIND_POST_MERGE_VALIDATION
                && !decision.has_unverified_direct_submission()
                && (deactivated_decisions.contains(decision.id())
                    || decision_work_matches(state, decision, &deactivated_works))
        })
        .map(|decision| {
            (
                decision.id().clone(),
                "Post-merge validation request is no longer active".to_owned(),
            )
        })
        .collect();
    mark_decisions_obsolete(state, now, obsolete)
}

#[expect(
    clippy::too_many_arguments,
    reason = "post-merge enqueueing validates candidate eligibility, session state, exclusions and episode latches"
)]
pub(super) fn enqueue_post_merge_validation(
    state: &mut MachineState,
    ticket: &Ticket,
    candidate: &Candidate,
    execution: Option<&Execution>,
    sessions: &[TicketKey],
    ignored: &BTreeSet<String>,
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
    now: &Timestamp,
    policy: &PlanPolicy,
) -> Result<Option<DecisionId>, RunError> {
    let work = ticket.key().as_str();
    let event = ticket.event_id();
    if crate::plan::eligibility(candidate, policy).is_some()
        || sessions.contains(ticket.key())
        || execution.is_some_and(|exec| !exec.verified || !exec.is_completion_confirmed())
        || candidate
            .dependencies
            .iter()
            .any(|dep| dep.resolution != DependencyResolution::Completed)
        || ignored.contains(&crate::control::work_key(&event))
        || degraded
            .get(&AdapterId::Linear)
            .is_none_or(|scopes| scopes.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket)))
    {
        return Ok(None);
    }

    let Some(entry) = state.planning().post_merge_validations.get(work).cloned() else {
        return Ok(None);
    };
    if !entry.active || entry.decision_id.is_some() {
        return Ok(None);
    }

    let key = crate::control::work_key(&event);
    let terminal = execution.map(|exec| exec.terminal_id.as_str());
    let has_active_blocker = state.decisions().iter().any(|decision| {
        (decision.status().is_active()
            && !crate::run::dispatch::is_notification(decision)
            && decision
                .event_ids()
                .iter()
                .any(|other| crate::control::work_key(other) == key))
            || crate::run::human::blocks_ticket_restart(state, decision, work, &event, terminal)
    });
    if has_active_blocker {
        return Ok(None);
    }

    let kind = DecisionKind::parse(KIND_POST_MERGE_VALIDATION).map_err(RunError::Store)?;
    let id = hashed_decision_id(
        "post-merge-validation-",
        format!("{work}\0{}", entry.episode).as_bytes(),
    )?;
    if state.find_decision(&id).is_some() {
        if let Some(current) = state.planning_mut().post_merge_validations.get_mut(work) {
            current.decision_id = Some(id);
        }
        return Ok(None);
    }

    let reason = NonEmptyText::parse(format!(
        "Explicit post-merge validation requested for {}",
        ticket.key()
    ))
    .map_err(RunError::Validation)?;
    state
        .insert_pending_decision(
            DecisionRecord::new_pending(id.clone(), kind, vec![event], reason, now.clone())
                .map_err(RunError::Store)?,
        )
        .map_err(RunError::Store)?;
    if let Some(current) = state.planning_mut().post_merge_validations.get_mut(work) {
        current.decision_id = Some(id.clone());
    }
    Ok(Some(id))
}

pub(in crate::run) fn handled_post_merge_validation(state: &MachineState, work: &str) -> bool {
    let Some(entry) = state.planning().post_merge_validations.get(work) else {
        return false;
    };
    if !entry.active {
        return false;
    }
    let Some(decision_id) = entry.decision_id.as_ref() else {
        return false;
    };
    state
        .find_decision(decision_id)
        .is_none_or(|decision| decision.status() != DecisionStatus::Pending)
}

pub(in crate::run) fn reset_prelaunch_obsolete(state: &mut MachineState, id: &DecisionId) {
    let Some(decision) = state.find_decision(id) else {
        return;
    };
    if decision.kind().as_str() != KIND_POST_MERGE_VALIDATION {
        return;
    }
    let ever_launched = decision.transitions().iter().any(|transition| {
        matches!(
            transition.to(),
            DecisionStatus::Sent | DecisionStatus::Claimed | DecisionStatus::Handled
        )
    });
    if ever_launched {
        return;
    }
    for entry in state.planning_mut().post_merge_validations.values_mut() {
        if entry.active && entry.decision_id.as_ref() == Some(id) {
            entry.decision_id = None;
            entry.episode = entry.episode.saturating_add(1);
        }
    }
}

pub(in crate::run) fn decision_matches_post_merge_request(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    decision.event_ids().iter().any(|event| {
        event.ticket().is_some_and(|(tracker, ticket_id)| {
            find_ticket(state.adapters(), tracker, ticket_id)
                .is_some_and(|ticket| policy.is_post_merge_validation_request(ticket))
        })
    })
}

fn decision_work_matches(
    state: &MachineState,
    decision: &DecisionRecord,
    works: &[String],
) -> bool {
    decision.event_ids().iter().any(|event| {
        event.ticket().is_some_and(|(tracker, ticket_id)| {
            find_ticket(state.adapters(), tracker, ticket_id)
                .is_some_and(|ticket| works.iter().any(|work| work == ticket.key().as_str()))
        })
    })
}

fn forge_evidence_unavailable(
    ticket: &Ticket,
    policy: &PlanPolicy,
    degraded: &BTreeMap<AdapterId, DegradedScopes>,
) -> bool {
    if ticket.forge_pull_requests_unavailable()
        || !ticket.scheduling().unresolved_pull_requests.is_empty()
    {
        return true;
    }
    let Some(repo) = policy.linear_target(ticket.key().as_str()) else {
        return false;
    };
    let Some(forge) = policy.repository_forges.get(repo).copied() else {
        return false;
    };
    degraded
        .iter()
        .find(|(adapter, _)| adapter.supports_forge(forge))
        .is_some_and(|(_, scopes)| scopes.covers_repository(forge, repo))
}
