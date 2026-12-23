mod candidates;

use candidates::decision_candidate;
pub(super) use candidates::{issue_candidate, pr_work_id};

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    herdr::{AgentStatus, HerdrSnapshot},
    plan::{CandidateKind, Plan, PlanPolicy, PlanSnapshot, Workload, plan},
    route::RouteDecision,
    state::{RepositoryId, Timestamp},
    store::{DecisionStatus, MachineState},
};

use super::{DegradedScopes, RunError};

const PLANNING_MAX_QUOTA_USED_EXCLUSIVE: f64 = 85.0;

pub(super) fn quota(route: &RouteDecision) -> Option<f64> {
    let evaluation = route
        .evaluations
        .iter()
        .find(|evaluation| evaluation.agent == route.agent)?;
    evaluation_quota(evaluation)
}

pub(super) fn profile_quota(
    route: &RouteDecision,
    profile: &crate::config::ResolvedProfile,
) -> Option<f64> {
    let evaluation = route
        .evaluations
        .iter()
        .find(|evaluation| evaluation.provider.as_str() == profile.definition.provider_pool)?;
    evaluation_quota(evaluation)
}

pub(super) fn resolve_profile_route(
    route: &RouteDecision,
    selection: crate::config::StepProfileSelection,
) -> crate::plan::ProfileRoute {
    match selection {
        crate::config::StepProfileSelection::Single(profile) => crate::plan::ProfileRoute {
            quota_used_percent: profile_quota(route, &profile),
            profile: Some(profile),
            selected_name: None,
            skipped: Vec::new(),
        },
        crate::config::StepProfileSelection::Ordered(profiles) => {
            let mut skipped = Vec::new();
            let mut max_exceeded: Option<f64> = None;
            let mut any_unknown = false;
            for profile in profiles {
                let evaluation = route.evaluations.iter().find(|evaluation| {
                    evaluation.provider.as_str() == profile.definition.provider_pool
                });
                let quota = evaluation.and_then(evaluation_quota);
                match quota {
                    Some(used)
                        if used.is_finite()
                            && (0.0..PLANNING_MAX_QUOTA_USED_EXCLUSIVE).contains(&used) =>
                    {
                        return crate::plan::ProfileRoute {
                            selected_name: Some(profile.name.clone()),
                            profile: Some(profile),
                            quota_used_percent: Some(used),
                            skipped,
                        };
                    }
                    Some(used)
                        if used.is_finite()
                            && (PLANNING_MAX_QUOTA_USED_EXCLUSIVE..=100.0).contains(&used) =>
                    {
                        let detail = evaluation
                            .and_then(|evaluation| evaluation.reason.clone())
                            .or_else(|| {
                                Some(format!(
                                    "quota usage {used}% (limit < {PLANNING_MAX_QUOTA_USED_EXCLUSIVE}%)"
                                ))
                            });
                        max_exceeded = Some(max_exceeded.map_or(used, |current| current.max(used)));
                        skipped.push(crate::plan::SkippedProfile {
                            name: profile.name,
                            provider_pool: profile.definition.provider_pool,
                            reason: crate::plan::Reason::QuotaExceeded,
                            detail,
                        });
                    }
                    _ => {
                        let detail = evaluation.map_or_else(
                            || {
                                format!(
                                    "no quota measurement for provider pool `{}`",
                                    profile.definition.provider_pool
                                )
                            },
                            |evaluation| {
                                evaluation.reason.clone().unwrap_or_else(|| {
                                    format!(
                                        "quota unavailable for provider pool `{}`",
                                        profile.definition.provider_pool
                                    )
                                })
                            },
                        );
                        any_unknown = true;
                        skipped.push(crate::plan::SkippedProfile {
                            name: profile.name,
                            provider_pool: profile.definition.provider_pool,
                            reason: crate::plan::Reason::QuotaUnknown,
                            detail: Some(detail),
                        });
                    }
                }
            }
            crate::plan::ProfileRoute {
                profile: None,
                selected_name: None,
                quota_used_percent: if any_unknown { None } else { max_exceeded },
                skipped,
            }
        }
    }
}

fn evaluation_quota(evaluation: &crate::route::CandidateEvaluation) -> Option<f64> {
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
    match evaluation.status {
        crate::route::CandidateStatus::QuotaExceeded => {
            if let Some(guard) = &evaluation.guard {
                for check in &guard.checks {
                    if let Some(remaining) = check.remaining_percent.filter(|remaining| {
                        remaining.is_finite() && (0.0..=100.0).contains(remaining)
                    }) {
                        used = used.max(100.0 - remaining);
                    }
                }
            }
            return Some(used.max(crate::route::MAX_USED_PERCENT_EXCLUSIVE));
        }
        crate::route::CandidateStatus::Unavailable => return None,
        crate::route::CandidateStatus::Eligible => {}
    }
    {
        let guard = evaluation.guard.as_ref()?;
        if guard.checks.is_empty() {
            return None;
        }
        if guard.status != crate::route::GuardStatus::Ok {
            return None;
        }
        for check in &guard.checks {
            let remaining = check
                .remaining_percent
                .filter(|remaining| remaining.is_finite() && (0.0..=100.0).contains(remaining))?;
            used = used.max(100.0 - remaining);
        }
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
            if let Some(execution) = state.planning().executions.get(&candidate.work_id)
                && !candidate.resume_authorized
                && herdr.agents().iter().any(|agent| {
                    agent.terminal_id().as_str() == execution.terminal_id
                        && (!execution.verified
                            || matches!(
                                agent.status(),
                                AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
                            ))
                })
            {
                candidate.active_session = true;
            }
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
            if !represented.contains(ticket.key().as_str()) {
                let mut candidate = issue_candidate(
                    ticket,
                    format!("issue:{}", ticket.key()),
                    herdr.active_issue_sessions(),
                    state.updated_at(),
                );
                candidate.active_session |= state
                    .planning()
                    .executions
                    .get(&candidate.work_id)
                    .is_some_and(|execution| {
                        herdr
                            .agents()
                            .iter()
                            .any(|agent| agent.terminal_id().as_str() == execution.terminal_id)
                    });
                candidate.available = refreshed.get(&adapter.adapter()).is_some_and(|degraded| {
                    !degraded.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket))
                });
                candidates.push(candidate);
            }
        }
    }
    PlanSnapshot {
        candidates,
        workload: live_workload(state, herdr, refreshed),
        quota_used_percent: quota(route),
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
    }
}

fn live_workload(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    refreshed: &BTreeMap<crate::state::AdapterId, DegradedScopes>,
) -> Vec<Workload> {
    let mut workload = Vec::new();
    for adapter in state.adapters().values() {
        for pr in adapter.pull_requests().iter().filter(|pr| {
            pr.state() == crate::state::PullRequestState::Open
                && refreshed
                    .get(&adapter.adapter())
                    .is_some_and(|scope| !scope.covers_pr(&pr.key()))
        }) {
            workload.push(Workload {
                work_id: pr_work_id(&pr.key().to_string(), state),
                repository: Some(pr.repository().clone()),
                active_slots: 0,
                manual_slots: 0,
            });
        }
    }
    for agent in herdr.agents() {
        let binding = state
            .planning()
            .executions
            .iter()
            .find(|(_, execution)| execution.terminal_id == agent.terminal_id().as_str());
        let active = matches!(
            agent.status(),
            AgentStatus::Working | AgentStatus::Unknown | AgentStatus::Blocked
        ) || binding
            .is_some_and(|(_, execution)| execution.submitted && !execution.verified);
        if !active && agent.issue_key().is_none() && binding.is_none() {
            continue;
        }
        let work_id = binding.map_or_else(
            || {
                agent.issue_key().map_or_else(
                    || format!("session:{}", agent.terminal_id()),
                    ToString::to_string,
                )
            },
            |(work, _)| work.clone(),
        );
        let repository = agent.repository().cloned().or_else(|| {
            work_id
                .strip_prefix("pr:github:")
                .unwrap_or(&work_id)
                .rsplit_once('#')
                .and_then(|(repo, _)| RepositoryId::parse(repo).ok())
        });
        let managed = binding.is_some();
        workload.push(Workload {
            work_id,
            repository,
            active_slots: usize::from(active),
            manual_slots: usize::from(active && !managed),
        });
    }
    workload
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
    for decision in state.decisions().iter().filter(|decision| {
        matches!(
            decision.status(),
            DecisionStatus::Sent | DecisionStatus::Claimed | DecisionStatus::AwaitingHuman
        )
    }) {
        if let Some(candidate) = decision_candidate(decision, state, herdr) {
            planning
                .handled_events
                .insert(format!("issue:{}", candidate.work_id));
        }
    }
    let mut snapshot = snapshot(state, herdr, route, refreshed);
    for candidate in &snapshot.candidates {
        if candidate.kind == CandidateKind::Cleanup {
            continue;
        }
        let Some(resolution) = policy
            .candidate_repository(candidate)
            .and_then(|repo| policy.workflow_resolutions.get(repo))
        else {
            continue;
        };
        let decision = state
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == candidate.id);
        match super::dispatch::profile_selection_for_candidate(
            resolution, candidate, decision, state,
        ) {
            Ok(Some(selection)) => {
                snapshot.profile_routes.insert(
                    candidate.id.clone(),
                    resolve_profile_route(route, selection),
                );
            }
            Ok(None) => {}
            Err(event) => {
                snapshot
                    .unresolved_workflow_events
                    .insert(candidate.id.clone(), event.to_owned());
            }
        }
    }
    plan(&snapshot, policy, &planning, now)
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
