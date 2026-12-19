use std::collections::{BTreeMap, BTreeSet};

use crate::{
    herdr::{AgentStatus, HerdrSnapshot},
    plan::{
        Candidate, CandidateKind, Plan, PlanPolicy, PlanSnapshot, Priority, Reservation, Workload,
        plan,
    },
    route::RouteDecision,
    state::{EventId, Forge, RepositoryId, Ticket, Timestamp},
    store::{DecisionRecord, DecisionStatus, MachineState},
};

use super::{DegradedScopes, RunError};

pub(super) fn issue_candidate(
    ticket: &Ticket,
    id: String,
    sessions: &[crate::state::TicketKey],
) -> Option<Candidate> {
    let (repo, _) = ticket.key().as_str().rsplit_once('#')?;
    let metadata = ticket.scheduling();
    Some(Candidate {
        id,
        work_id: ticket.key().to_string(),
        repository: RepositoryId::parse(repo).ok()?,
        kind: CandidateKind::Issue,
        issue: true,
        resume_authorized: false,
        priority: metadata.priority,
        created_at: metadata
            .created_at
            .as_ref()
            .unwrap_or_else(|| ticket.updated_at())
            .clone(),
        author: metadata.author.clone(),
        assignees: metadata.assignees.clone(),
        labels: metadata.labels.clone(),
        open: ticket.state().as_str() == "open",
        linked_pr: ticket.has_open_pull_request(),
        active_session: sessions.contains(ticket.key()),
        structured: metadata.structured,
        metadata_complete: metadata.complete,
        dependencies: metadata.dependencies.clone(),
        available: true,
    })
}

fn decision_candidate(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> Option<Candidate> {
    let event = decision.event_ids().first()?;
    let mut candidate = match event {
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => {
            let ticket = state
                .adapters()
                .values()
                .flat_map(crate::state::AdapterResult::tickets)
                .find(|ticket| ticket.tracker() == *tracker && ticket.id() == ticket_id)?;
            issue_candidate(
                ticket,
                decision.id().to_string(),
                herdr.active_issue_sessions(),
            )?
        }
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => {
            if pr.forge() != Forge::Github {
                return None;
            }
            Candidate {
                id: decision.id().to_string(),
                work_id: pr_work_id(&pr.to_string(), state),
                repository: pr.repository().clone(),
                kind: CandidateKind::Resume,
                issue: false,
                resume_authorized: false,
                priority: Priority::P2,
                created_at: decision.created_at().clone(),
                author: None,
                assignees: Vec::new(),
                labels: Vec::new(),
                open: true,
                linked_pr: true,
                active_session: false,
                structured: true,
                metadata_complete: true,
                dependencies: Vec::new(),
                available: true,
            }
        }
        EventId::Herdr { .. } => return None,
    };
    if !candidate.issue {
        if let Some(ticket) = state
            .adapters()
            .values()
            .flat_map(crate::state::AdapterResult::tickets)
            .find(|ticket| ticket.key().as_str() == candidate.work_id)
        {
            let metadata = ticket.scheduling();
            candidate.priority = metadata.priority;
            candidate.labels.clone_from(&metadata.labels);
            candidate.dependencies.clone_from(&metadata.dependencies);
            candidate.metadata_complete = metadata.complete;
        }
        candidate.active_session = herdr
            .active_issue_sessions()
            .iter()
            .any(|key| key.as_str() == candidate.work_id);
    }
    if decision.id().as_str().starts_with("relaunch-") {
        candidate.kind = CandidateKind::Resume;
        candidate.resume_authorized = true;
        let sessions: Vec<_> = herdr
            .agents()
            .iter()
            .filter(|agent| {
                agent
                    .issue_key()
                    .is_some_and(|key| key.as_str() == candidate.work_id)
            })
            .collect();
        if !sessions.is_empty()
            && sessions.iter().all(|agent| {
                matches!(
                    agent.status(),
                    AgentStatus::Blocked | AgentStatus::Idle | AgentStatus::Done
                )
            })
        {
            candidate.active_session = false;
        }
    } else if decision.kind().as_str() == super::KIND_CI_FAILURE {
        candidate.kind = CandidateKind::CiFix;
    } else if decision.kind().as_str() != super::evaluate::KIND_ISSUE_START
        && decision.kind().as_str() != super::KIND_TICKET_UPDATE
    {
        candidate.kind = CandidateKind::Resume;
    }
    Some(candidate)
}

fn quota(route: &RouteDecision) -> Option<f64> {
    let evaluation = route
        .evaluations
        .iter()
        .find(|evaluation| evaluation.agent == route.agent)?;
    if evaluation.windows.is_empty() {
        return None;
    }
    let mut used: f64 = 0.0;
    for window in &evaluation.windows {
        if !window.used_percent.is_finite() || !(0.0..=100.0).contains(&window.used_percent) {
            return None;
        }
        used = used.max(window.used_percent);
    }
    Some(used)
}

pub(super) fn snapshot(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    route: &RouteDecision,
    refreshed: &BTreeMap<crate::state::AdapterId, DegradedScopes>,
) -> PlanSnapshot {
    let mut candidates: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .filter_map(|decision| {
            let mut candidate = decision_candidate(decision, state, herdr)?;
            candidate.available = refreshed.iter().any(|(adapter, degraded)| {
                super::evaluate_pending_decision(decision, *adapter, degraded, state.adapters())
                    == super::ReevaluationOutcome::Justified
            });
            Some(candidate)
        })
        .collect();
    let represented: BTreeSet<_> = candidates
        .iter()
        .filter(|candidate| candidate.kind == CandidateKind::Issue)
        .map(|candidate| candidate.work_id.clone())
        .collect();
    for adapter in state.adapters().values() {
        for ticket in adapter.tickets() {
            if !represented.contains(ticket.key().as_str())
                && let Some(mut candidate) = issue_candidate(
                    ticket,
                    format!("issue:{}", ticket.key()),
                    herdr.active_issue_sessions(),
                )
            {
                candidate.available = refreshed.get(&adapter.adapter()).is_some_and(|degraded| {
                    !degraded.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket))
                });
                candidates.push(candidate);
            }
        }
    }
    let mut workload = Vec::new();
    for adapter in state.adapters().values() {
        for pr in adapter
            .pull_requests()
            .iter()
            .filter(|pr| pr.state() == crate::state::PullRequestState::Open)
        {
            workload.push(Workload {
                work_id: pr_work_id(&pr.key().to_string(), state),
                repository: Some(pr.repository().clone()),
                active_slots: 0,
                manual_slots: 0,
            });
        }
    }
    for agent in herdr.agents() {
        let active = matches!(
            agent.status(),
            AgentStatus::Working | AgentStatus::Unknown | AgentStatus::Blocked
        );
        if !active && agent.issue_key().is_none() {
            continue;
        }
        let work_id = agent.issue_key().map_or_else(
            || format!("session:{}", agent.terminal_id()),
            ToString::to_string,
        );
        let repository = agent
            .issue_key()
            .and_then(|key| key.as_str().rsplit_once('#'))
            .and_then(|(repo, _)| RepositoryId::parse(repo).ok());
        let managed = state
            .planning()
            .reservations
            .values()
            .any(|reservation| reservation.work_id == work_id);
        workload.push(Workload {
            work_id,
            repository,
            active_slots: usize::from(active),
            manual_slots: usize::from(active && !managed),
        });
    }
    PlanSnapshot {
        candidates,
        workload,
        quota_used_percent: quota(route),
    }
}

pub(super) fn evaluate(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    route: &RouteDecision,
    refreshed: &BTreeMap<crate::state::AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<Plan, RunError> {
    let mut planning = state.planning().clone();
    planning.wakeups = super::extract_wakeup_timestamps(state)?;
    plan(
        &snapshot(state, herdr, route, refreshed),
        policy,
        &planning,
        now,
    )
}

pub(super) fn reserve(state: &mut MachineState, candidates: &[Candidate], now: &Timestamp) {
    for candidate in candidates
        .iter()
        .filter(|candidate| candidate.kind != CandidateKind::Cleanup)
    {
        state.planning_mut().reservations.insert(
            candidate.work_id.clone(),
            Reservation {
                delivery: crate::plan::ReservationDelivery::Starting,
                candidate_id: candidate.id.clone(),
                work_id: candidate.work_id.clone(),
                repository: candidate.repository.clone(),
                reserved_at: now.clone(),
                active: true,
            },
        );
    }
}

pub(super) fn reconcile_reservations(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    sources: &[&dyn super::AdapterSource],
) {
    retire_closed_work(state, herdr, sources);
    let retired: Vec<_> = state
        .planning()
        .reservations
        .values()
        .filter_map(|reservation| {
            state
                .adapters()
                .values()
                .flat_map(crate::state::AdapterResult::tickets)
                .find(|ticket| ticket.key().as_str() == reservation.work_id)
                .and_then(|ticket| {
                    (ticket.state().as_str() == "closed"
                        && !herdr.active_issue_sessions().contains(ticket.key()))
                    .then_some(reservation.work_id.clone())
                })
        })
        .collect();
    for key in retired {
        state.planning_mut().reservations.remove(&key);
    }
    let linked: Vec<_> = state
        .adapters()
        .values()
        .flat_map(crate::state::AdapterResult::tickets)
        .filter(|ticket| {
            ticket.has_open_pull_request()
                && !herdr.agents().iter().any(|agent| {
                    agent.issue_key() == Some(ticket.key())
                        && matches!(
                            agent.status(),
                            AgentStatus::Working | AgentStatus::Unknown | AgentStatus::Blocked
                        )
                })
        })
        .map(|ticket| ticket.key().to_string())
        .collect();
    for key in linked {
        if let Some(reservation) = state.planning_mut().reservations.get_mut(&key) {
            reservation.active = false;
        }
    }
    let legacy: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            matches!(
                decision.status(),
                DecisionStatus::Sent | DecisionStatus::Claimed
            )
        })
        .filter_map(|decision| decision_candidate(decision, state, herdr))
        .filter(|candidate| {
            state.adapters().values().any(|adapter| {
                adapter
                    .tickets()
                    .iter()
                    .any(|ticket| ticket.key().as_str() == candidate.work_id)
                    || adapter
                        .pull_requests()
                        .iter()
                        .any(|pr| pr_work_id(&pr.key().to_string(), state) == candidate.work_id)
            })
        })
        .collect();
    for candidate in legacy {
        if !state
            .planning()
            .reservations
            .contains_key(&candidate.work_id)
        {
            let now = state.updated_at().clone();
            reserve(state, std::slice::from_ref(&candidate), &now);
            if let Some(reservation) = state
                .planning_mut()
                .reservations
                .get_mut(&candidate.work_id)
            {
                reservation.delivery = crate::plan::ReservationDelivery::Dispatched;
            }
        }
    }
}

pub(super) fn discard_ineligible_pending(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<Vec<crate::store::DecisionId>, RunError> {
    let obsolete: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .filter(|decision| {
            matches!(
                decision.kind().as_str(),
                super::evaluate::KIND_ISSUE_START
                    | super::KIND_TICKET_UPDATE
                    | super::KIND_TICKET_COMMENT
            ) || decision.id().as_str().starts_with("relaunch-")
        })
        .filter_map(|decision| {
            let candidate = decision_candidate(decision, state, herdr)?;
            let reason = crate::plan::eligibility(&candidate, policy)?;
            matches!(
                reason,
                crate::plan::Reason::NotAssigned
                    | crate::plan::Reason::AssignedElsewhere
                    | crate::plan::Reason::NoAgent
                    | crate::plan::Reason::Closed
                    | crate::plan::Reason::LinkedPr
            )
            .then_some((decision.id().clone(), reason))
        })
        .collect();
    let mut ids = Vec::new();
    for (id, reason) in obsolete {
        state
            .mark_decision_obsolete(
                &id,
                now.clone(),
                crate::state::NonEmptyText::parse(format!(
                    "Planning eligibility changed: {reason:?}"
                ))
                .map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
        ids.push(id);
    }
    Ok(ids)
}

fn pr_work_id(key: &str, state: &MachineState) -> String {
    state
        .adapters()
        .values()
        .flat_map(crate::state::AdapterResult::tickets)
        .find(|ticket| {
            ticket
                .scheduling()
                .linked_pull_requests
                .iter()
                .any(|linked| linked == key)
        })
        .map_or_else(|| format!("pr:{key}"), |ticket| ticket.key().to_string())
}

fn retire_closed_work(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    sources: &[&dyn super::AdapterSource],
) {
    let retired: Vec<_> = state
        .planning()
        .reservations
        .values()
        .filter(|reservation| {
            if reservation.delivery == crate::plan::ReservationDelivery::Starting
                || herdr
                    .active_issue_sessions()
                    .iter()
                    .any(|key| key.as_str() == reservation.work_id)
            {
                return false;
            }
            let pr_work = reservation.work_id.starts_with("pr:");
            let covered = sources
                .iter()
                .filter_map(|source| source.github_scope())
                .any(|(repositories, issues)| {
                    (pr_work || issues)
                        && repositories
                            .iter()
                            .any(|repo| repo.repository_id() == &reservation.repository)
                });
            let present = state.adapters().values().any(|adapter| {
                adapter
                    .tickets()
                    .iter()
                    .any(|ticket| ticket.key().as_str() == reservation.work_id)
                    || adapter
                        .pull_requests()
                        .iter()
                        .any(|pr| pr_work_id(&pr.key().to_string(), state) == reservation.work_id)
            });
            covered && !present
        })
        .map(|reservation| reservation.work_id.clone())
        .collect();
    for key in retired {
        state.planning_mut().reservations.remove(&key);
    }
}

pub(super) fn refresh_ignored(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    paths: &crate::store::StatePaths,
) -> Result<(), RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut work = BTreeSet::new();
    for ticket in state
        .adapters()
        .values()
        .flat_map(crate::state::AdapterResult::tickets)
    {
        if ignored.contains(&crate::control::work_key(&ticket.event_id())) {
            work.insert(ticket.key().to_string());
        }
    }
    for decision in state.decisions().iter().chain(state.history()) {
        if decision
            .event_ids()
            .iter()
            .any(|event| ignored.contains(&crate::control::work_key(event)))
            && let Some(candidate) = decision_candidate(decision, state, herdr)
        {
            work.insert(candidate.work_id);
        }
    }
    state.planning_mut().ignored_work = work;
    Ok(())
}
