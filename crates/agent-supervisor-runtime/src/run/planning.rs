mod candidates;
mod profiles;
mod workload;

pub(super) use candidates::{decision_candidate, decision_work_id, issue_candidate, pr_work_id};
pub(super) use profiles::{DispatchTarget, quota, resolve_profile_route, select_dispatch_target};

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterId, AdapterResult, NonEmptyText, Timestamp};
use agent_supervisor_planning::{CandidateKind, Readiness, Reason};
use agent_supervisor_process::{
    herdr::{AgentStatus, HerdrSnapshot},
    route::RouteDecision,
};
use agent_supervisor_store::{
    claims::ClaimStore,
    store::{DecisionId, DecisionRecord, DecisionStatus, MachineState, RunMode, StatePaths},
};

use crate::plan::{Plan, PlanPolicy, PlanSnapshot, plan};

use super::{DegradedScopes, RunError};
use workload::live_workload;

pub(super) fn resolved_snapshot(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    route: &RouteDecision,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
) -> PlanSnapshot {
    let mut candidates: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                || super::dispatch::is_review_verdict_wait(decision)
        })
        .filter_map(|decision| {
            let mut candidate = decision_candidate(decision, state, herdr)?;
            if super::dispatch::is_review_verdict_wait(decision) {
                candidate.readiness = Readiness::ReviewVerdictHuman;
                return Some(candidate);
            }
            candidate.available &= !herdr.has_unresolved_workspaces()
                && (decision.kind().as_str() == super::human::REVIEW_REQUESTED
                    && super::human::review_is_justified(state, refreshed, decision, policy)
                    || decision.kind().as_str() != super::human::REVIEW_REQUESTED
                        && refreshed.iter().any(|(adapter, degraded)| {
                            super::evaluate_pending_decision_with_herdr(
                                decision, *adapter, degraded, state, herdr,
                            ) == super::ReevaluationOutcome::Justified
                        }));
            if candidate.issue {
                super::pr_links::apply_ticket_publication(&mut candidate, state, policy, refreshed);
                if !candidate.resume_authorized
                    && ticket_needs_human(state, &candidate.work_id, decision.event_ids())
                {
                    candidate.readiness = Readiness::Blocked;
                }
            }
            if decision.has_unverified_direct_submission()
                || (!candidate.resume_authorized
                    && execution_is_active(state, herdr, &candidate.work_id))
            {
                candidate.active_session = true;
            }
            Some(candidate)
        })
        .collect();
    add_unrepresented_tickets(state, herdr, refreshed, policy, &mut candidates);

    let mut snapshot = PlanSnapshot {
        candidates,
        workload: live_workload(state, herdr, refreshed),
        quota_used_percent: quota(route),
        default_provider_pool: route.provider.map(|provider| provider.as_str().to_owned()),
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
    };
    resolve_candidate_workflows(&mut snapshot, state, route, policy);
    snapshot
}

fn execution_is_active(state: &MachineState, herdr: &HerdrSnapshot, work: &str) -> bool {
    state
        .planning()
        .executions
        .get(work)
        .is_some_and(|execution| {
            herdr.agents().iter().any(|agent| {
                agent.terminal_id().as_str() == execution.terminal_id
                    && (!execution.verified
                        || matches!(
                            agent.status(),
                            AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown
                        ))
            })
        })
}

fn ticket_needs_human(
    state: &MachineState,
    work: &str,
    events: &[agent_supervisor_domain::EventId],
) -> bool {
    let terminal = state
        .planning()
        .executions
        .get(work)
        .map(|execution| execution.terminal_id.as_str());
    state.decisions().iter().any(|decision| {
        events.iter().any(|event| {
            super::human::blocks_ticket_restart(state, decision, work, event, terminal)
        })
    })
}

pub(super) fn guard_dispatch(
    snapshot: &mut PlanSnapshot,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    source: &dyn super::HerdrSource,
    justified_pending: &[DecisionRecord],
    uses_webhook: bool,
) {
    let queued: BTreeSet<_> = justified_pending
        .iter()
        .map(|decision| decision.id().as_str())
        .collect();
    let mut can_resume = BTreeMap::new();
    for candidate in &mut snapshot.candidates {
        if candidate.readiness != Readiness::Ready
            || !candidate.available
            || candidate.active_session
            || snapshot
                .unresolved_workflow_events
                .contains_key(&candidate.id)
            || snapshot.non_launching_steps.contains_key(&candidate.id)
        {
            continue;
        }
        if !queued.contains(candidate.id.as_str())
            || state.mode() == RunMode::Live
                && (uses_webhook && candidate.kind == CandidateKind::Review
                    || candidate.issue
                        && candidate.open
                        && !candidate.linked_pr
                        && !candidate.resume_authorized
                        && !*can_resume
                            .entry(candidate.work_id.clone())
                            .or_insert_with(|| {
                                super::human::can_resume_stopped_agent(
                                    state, herdr, source, candidate,
                                )
                            }))
        {
            candidate.readiness = Readiness::DispatchBlocked;
        }
    }
}

fn add_unrepresented_tickets(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    candidates: &mut Vec<agent_supervisor_planning::Candidate>,
) {
    let represented: BTreeSet<_> = candidates
        .iter()
        .filter(|candidate| candidate.is_ticket_start())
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
                super::pr_links::apply_ticket_publication(&mut candidate, state, policy, refreshed);
                candidate.active_session |= execution_is_active(state, herdr, &candidate.work_id);
                if !candidate.active_session
                    && (state.planning().executions.contains_key(&candidate.work_id)
                        || ticket_needs_human(state, &candidate.work_id, &[ticket.event_id()]))
                {
                    candidate.readiness = Readiness::DispatchBlocked;
                }
                candidate.available &= !herdr.has_unresolved_workspaces()
                    && refreshed.get(&adapter.adapter()).is_some_and(|degraded| {
                        !degraded.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket))
                    });
                candidates.push(candidate);
            }
        }
    }
}

pub(super) fn evaluate(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    route: &RouteDecision,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    policy: &PlanPolicy,
    now: &Timestamp,
    paths: &StatePaths,
) -> Result<Plan, RunError> {
    let snapshot = resolved_snapshot(state, herdr, route, refreshed, policy);
    evaluate_snapshot(state, herdr, policy, now, paths, &snapshot)
}

pub(super) fn evaluate_snapshot(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
    paths: &StatePaths,
    snapshot: &PlanSnapshot,
) -> Result<Plan, RunError> {
    let mut planning = state.planning().clone();
    planning.session_cleanups.retain(|_, record| {
        !record.requires_publication_check() || super::pr_links::ready_cleanup_merged(state, record)
    });
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
        let event = ticket.event_id();
        if super::personal::delivered_ticket_revision(
            state,
            ticket.key().as_str(),
            std::slice::from_ref(&event),
            policy,
        ) {
            planning
                .handled_events
                .insert(format!("issue:{}", ticket.key()));
        }
    }
    planning.wakeups = super::extract_wakeup_timestamps(state)?;
    let claims = ClaimStore::new(paths.clone());
    for decision in state.decisions() {
        let leased = claims
            .read_lease(decision.id())
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?
            .is_some();
        if leased
            || matches!(
                decision.status(),
                DecisionStatus::Sent | DecisionStatus::Claimed | DecisionStatus::AwaitingHuman
            )
        {
            if leased {
                planning.handled_events.insert(decision.id().to_string());
            }
            if let Some(candidate) = decision_candidate(decision, state, herdr) {
                planning
                    .handled_events
                    .insert(format!("issue:{}", candidate.work_id));
            }
        } else if decision.status() == DecisionStatus::Pending
            && matches!(
                decision.kind().as_str(),
                super::evaluate::KIND_ISSUE_START | super::KIND_TICKET_UPDATE
            )
            && let Some(candidate) = decision_candidate(decision, state, herdr)
            && super::personal::delivered_ticket_revision(
                state,
                &candidate.work_id,
                decision.event_ids(),
                policy,
            )
        {
            planning.handled_events.insert(decision.id().to_string());
        }
    }
    plan(snapshot, policy, &planning, now)
}

fn resolve_candidate_workflows(
    snapshot: &mut PlanSnapshot,
    state: &MachineState,
    route: &RouteDecision,
    policy: &PlanPolicy,
) {
    let mut pending_comment_work = BTreeSet::new();
    for candidate in &mut snapshot.candidates {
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
        candidate.available &= super::dispatch::planning_allows_pr(
            &resolution.resolved,
            candidate.kind,
            decision,
            state,
        );
        match super::dispatch::resolved_step_for_candidate(resolution, candidate, decision, state) {
            Ok(resolved) => {
                if candidate.kind == CandidateKind::Resume
                    && decision.is_some_and(|decision| {
                        decision.kind().as_str() == super::KIND_TICKET_COMMENT
                    })
                {
                    pending_comment_work.insert(candidate.work_id.clone());
                }
                candidate.step_score = Some(resolved.priority);
                match resolved.action {
                    Some(agent_supervisor_config::Action::Wait) => {
                        snapshot.non_launching_steps.insert(
                            candidate.id.clone(),
                            agent_supervisor_planning::NonLaunchingStep {
                                action: agent_supervisor_planning::NonLaunchingAction::Wait,
                                workflow: resolved.workflow,
                                step: resolved.step,
                            },
                        );
                    }
                    Some(agent_supervisor_config::Action::Human) => {
                        snapshot.non_launching_steps.insert(
                            candidate.id.clone(),
                            agent_supervisor_planning::NonLaunchingStep {
                                action: agent_supervisor_planning::NonLaunchingAction::Human,
                                workflow: resolved.workflow,
                                step: resolved.step,
                            },
                        );
                    }
                    Some(agent_supervisor_config::Action::Agent) | None => {
                        if let Some(selection) = resolved.profile_selection {
                            snapshot.profile_routes.insert(
                                candidate.id.clone(),
                                resolve_profile_route(route, selection, policy),
                            );
                        }
                    }
                }
            }
            Err(event) => {
                snapshot
                    .unresolved_workflow_events
                    .insert(candidate.id.clone(), event.to_owned());
            }
        }
    }
    for candidate in &mut snapshot.candidates {
        if candidate.is_ticket_start() && pending_comment_work.contains(&candidate.work_id) {
            candidate.readiness = agent_supervisor_planning::Readiness::Blocked;
        }
    }
}

pub(super) fn unresolved_resume_workflow_event(
    decision: &DecisionRecord,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
) -> Option<&'static str> {
    if decision.has_unverified_direct_submission() {
        return None;
    }
    let candidate = decision_candidate(decision, state, herdr)?;
    if candidate.kind != CandidateKind::Resume {
        return None;
    }
    let resolution = policy
        .candidate_repository(&candidate)
        .and_then(|repo| policy.workflow_resolutions.get(repo))?;
    super::dispatch::resolved_step_for_candidate(resolution, &candidate, Some(decision), state)
        .err()
}

pub(super) fn filter_resolved_candidates(
    candidates: Vec<DecisionRecord>,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    event_reasons: &mut BTreeMap<agent_supervisor_domain::EventId, String>,
) -> Vec<DecisionRecord> {
    let mut kept = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(event) = unresolved_resume_workflow_event(&candidate, state, herdr, policy) {
            let reason = format!("No configured workflow step for `{event}`");
            for event_id in candidate.event_ids() {
                event_reasons.insert(event_id.clone(), reason.clone());
            }
            continue;
        }
        kept.push(candidate);
    }
    kept
}

pub(super) fn discard_ineligible_pending(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    let obsolete: Vec<(DecisionId, String)> = state
        .decisions()
        .iter()
        .filter(|decision| decision.status() == DecisionStatus::Pending)
        .filter_map(|decision| {
            if let Some(event) = unresolved_resume_workflow_event(decision, state, herdr, policy) {
                return Some((
                    decision.id().clone(),
                    format!("No configured workflow step for `{event}`"),
                ));
            }
            if !(matches!(
                decision.kind().as_str(),
                super::evaluate::KIND_ISSUE_START
                    | super::KIND_TICKET_UPDATE
                    | super::KIND_TICKET_COMMENT
            ) || decision.id().as_str().starts_with("relaunch-"))
            {
                return None;
            }
            let mut candidate = decision_candidate(decision, state, herdr)?;
            if candidate.repository.is_none() {
                candidate.repository = policy.candidate_repository(&candidate).cloned();
            }
            if candidate.dependencies.iter().any(|dependency| {
                dependency.resolution != agent_supervisor_domain::DependencyResolution::Completed
            }) {
                return Some((
                    decision.id().clone(),
                    format!("Planning eligibility changed: {:?}", Reason::WaitDependency),
                ));
            }
            let reason = crate::plan::eligibility(&candidate, policy)?;
            matches!(
                reason,
                Reason::NotAssigned
                    | Reason::AssignedElsewhere
                    | Reason::NoAgent
                    | Reason::Closed
                    | Reason::LinkedPr
            )
            .then(|| {
                (
                    decision.id().clone(),
                    format!("Planning eligibility changed: {reason:?}"),
                )
            })
        })
        .collect();
    let mut ids = Vec::new();
    for (id, reason) in obsolete {
        state
            .mark_decision_obsolete(
                &id,
                now.clone(),
                NonEmptyText::parse(reason).map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
        ids.push(id);
    }
    Ok(ids)
}

pub(super) fn refresh_ignored(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    paths: &StatePaths,
) -> Result<(), RunError> {
    let ignored = crate::control::ignored(paths).map_err(RunError::Store)?;
    let mut work = BTreeSet::new();
    for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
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
