use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, Forge, NonEmptyText, TicketKey, Timestamp, Tracker,
};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_process::herdr::HerdrSnapshot;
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
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    if herdr.has_unresolved_workspaces() {
        return Ok(Vec::new());
    }
    let sessions = herdr.active_issue_sessions();
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let store = StateStore::new(paths.root(), paths.mode());
    let claims = ClaimStore::new(paths.clone());
    let mut created = Vec::new();
    let tickets: Vec<_> = state
        .adapters()
        .values()
        .flat_map(AdapterResult::tickets)
        .filter(|ticket| {
            !ticket.has_open_pull_request()
                && ((ticket.tracker() == Tracker::GithubIssues
                    && ticket.state().as_str() == "open")
                    || (ticket.tracker() == Tracker::Linear
                        && matches!(ticket.state().as_str(), "todo" | "in_progress")))
        })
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
            let Some(repo) = policy.candidate_repository(&candidate) else {
                continue;
            };
            if !policy.workflow_resolutions.contains_key(repo) {
                continue;
            }
            candidate.repository = Some(repo.clone());
        }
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
        let adapter_id = match ticket.tracker() {
            Tracker::GithubIssues => AdapterId::Github,
            Tracker::Linear => AdapterId::Linear,
            Tracker::GitlabIssues => continue,
        };
        let event = ticket.event_id();
        let key = crate::control::work_key(&event);
        if ignored.contains(&key)
            || degraded.get(&adapter_id).is_none_or(|scopes| {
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
    is_personal(decision, state) && no_conflicting_active_issue_start(decision, state)
}

pub(super) fn may_dispatch_for_policy(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    (is_personal(decision, state) || is_workflow_managed(decision, state, policy))
        && no_conflicting_active_issue_start(decision, state)
}

fn is_workflow_managed(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: &PlanPolicy,
) -> bool {
    if policy.workflow_resolutions.is_empty() {
        return false;
    }
    !decision.event_ids().is_empty()
        && decision.event_ids().iter().all(|event| match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => {
                matches!(pr.forge(), Forge::Github | Forge::Bitbucket)
                    && repo_is_workflow_managed(pr.repository(), policy)
            }
            EventId::Ticket {
                tracker, ticket_id, ..
            }
            | EventId::TicketComment {
                tracker, ticket_id, ..
            } => match tracker {
                Tracker::GithubIssues => true,
                Tracker::Linear => state
                    .adapters()
                    .values()
                    .flat_map(AdapterResult::tickets)
                    .find(|ticket| ticket.tracker() == *tracker && ticket.id() == ticket_id)
                    .and_then(|ticket| unique_linear_target(ticket.key().as_str(), policy))
                    .is_some_and(|repo| repo_is_workflow_managed(repo, policy)),
                Tracker::GitlabIssues => false,
            },
            EventId::Herdr { .. } => {
                state.adapter_memory(AdapterId::Github).is_some()
                    || state.adapter_memory(AdapterId::Bitbucket).is_some()
                    || state.adapter_memory(AdapterId::Linear).is_some()
            }
        })
}

fn repo_is_workflow_managed(
    repo: &agent_supervisor_domain::RepositoryId,
    policy: &PlanPolicy,
) -> bool {
    policy.workflow_resolutions.contains_key(repo)
        && policy
            .repositories
            .get(repo)
            .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
}

fn unique_linear_target<'a>(
    work_id: &str,
    policy: &'a PlanPolicy,
) -> Option<&'a agent_supervisor_domain::RepositoryId> {
    let mut targets = policy.linear_targets.get(work_id)?.iter();
    let first = targets.next()?;
    targets.all(|target| target == first).then_some(first)
}

fn no_conflicting_active_issue_start(decision: &DecisionRecord, state: &MachineState) -> bool {
    decision.kind().as_str() != KIND_ISSUE_START
        || !state.decisions().iter().any(|other| {
            other.id() != decision.id()
                && !super::dispatch::is_notification(other)
                && (matches!(
                    other.status(),
                    DecisionStatus::Sent | DecisionStatus::Claimed
                ) || other.has_unverified_direct_submission())
                && other.event_ids().iter().any(|event| {
                    decision
                        .event_ids()
                        .iter()
                        .any(|own| crate::control::work_key(own) == crate::control::work_key(event))
                })
        })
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
