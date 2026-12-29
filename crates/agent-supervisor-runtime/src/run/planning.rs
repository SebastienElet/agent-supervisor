mod candidates;
mod profiles;
mod workflows;
mod workload;

pub(super) use candidates::{decision_candidate, decision_work_id, issue_candidate, pr_work_id};
pub(super) use profiles::{DispatchTarget, quota, resolve_profile_route, select_dispatch_target};
pub(super) use workflows::{
    discard_ineligible_pending, filter_resolved_candidates, refresh_ignored,
};

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterId, AdapterResult, Timestamp};
use agent_supervisor_planning::{CandidateKind, Readiness};
use agent_supervisor_process::{
    herdr::{AgentStatus, HerdrSnapshot},
    route::RouteDecision,
};
use agent_supervisor_store::store::{
    DecisionRecord, DecisionStatus, MachineState, RunMode, StatePaths,
};

use crate::plan::{Plan, PlanPolicy, PlanSnapshot, plan};

use super::{DegradedScopes, RunError};
use workflows::resolve_candidate_workflows;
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
                || super::dispatch::is_review_overlap_wait(decision)
        })
        .filter_map(|decision| {
            let mut candidate = decision_candidate(decision, state, herdr)?;
            if super::dispatch::is_review_verdict_wait(decision) {
                candidate.readiness = Readiness::ReviewVerdictHuman;
                return Some(candidate);
            }
            candidate.available &= !herdr.has_unresolved_workspaces()
                && decision_is_justified(state, refreshed, herdr, decision, policy);
            if candidate.issue {
                super::pr_links::apply_ticket_publication(&mut candidate, state, policy, refreshed);
                if !candidate.resume_authorized
                    && ticket_needs_human(state, &candidate.work_id, decision.event_ids())
                {
                    candidate.readiness = Readiness::Blocked;
                }
            }
            candidate.active_session |= decision.has_unverified_direct_submission()
                || (!candidate.resume_authorized
                    && execution_is_active(state, herdr, &candidate.work_id));
            Some(candidate)
        })
        .collect();
    add_unrepresented_tickets(state, herdr, refreshed, policy, &mut candidates);
    let mut review_yield_details = BTreeMap::new();
    super::dispatch::review_yield::annotate_planning_reviews(
        state,
        refreshed,
        policy,
        &mut candidates,
        &mut review_yield_details,
    );

    let mut snapshot = PlanSnapshot {
        candidates,
        workload: live_workload(state, herdr, refreshed),
        quota_used_percent: quota(route),
        default_provider_pool: route.provider.map(|provider| provider.as_str().to_owned()),
        profile_routes: BTreeMap::new(),
        unresolved_workflow_events: BTreeMap::new(),
        non_launching_steps: BTreeMap::new(),
        review_yield_details,
    };
    resolve_candidate_workflows(&mut snapshot, state, route, policy);
    snapshot
}

fn decision_is_justified(
    state: &MachineState,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
    herdr: &HerdrSnapshot,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    if decision.kind().as_str() == super::human::REVIEW_REQUESTED {
        return super::human::review_is_justified(state, refreshed, decision, policy);
    }
    refreshed.iter().any(|(adapter, degraded)| {
        super::evaluate_pending_decision_with_herdr(decision, *adapter, degraded, state, herdr)
            == super::ReevaluationOutcome::Justified
    })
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
        let already_blocked = [
            candidate.readiness != Readiness::Ready,
            !candidate.available,
            candidate.active_session,
            snapshot
                .unresolved_workflow_events
                .contains_key(&candidate.id),
            snapshot.non_launching_steps.contains_key(&candidate.id),
        ]
        .into_iter()
        .any(std::convert::identity);
        if already_blocked {
            continue;
        }
        let live_review_blocked = [
            state.mode() == RunMode::Live,
            uses_webhook,
            candidate.kind == CandidateKind::Review,
        ]
        .into_iter()
        .all(std::convert::identity);
        let check_resume = [
            state.mode() == RunMode::Live,
            candidate.issue,
            candidate.open,
            !candidate.linked_pr,
            !candidate.resume_authorized,
        ]
        .into_iter()
        .all(std::convert::identity);
        let blocked_by_stopped_agent = check_resume
            && !*can_resume
                .entry(candidate.work_id.clone())
                .or_insert_with(|| {
                    super::human::can_resume_stopped_agent(state, herdr, source, candidate)
                });
        if !queued.contains(candidate.id.as_str())
            || live_review_blocked
            || blocked_by_stopped_agent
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
        for ticket in adapter
            .tickets()
            .iter()
            .filter(|ticket| !represented.contains(ticket.key().as_str()))
        {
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
    _paths: &StatePaths,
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
    for decision in state.decisions() {
        let Some(candidate) = decision_candidate(decision, state, herdr) else {
            continue;
        };
        if matches!(
            decision.status(),
            DecisionStatus::Sent | DecisionStatus::Claimed | DecisionStatus::AwaitingHuman
        ) {
            planning
                .handled_events
                .insert(format!("issue:{}", candidate.work_id));
        } else if decision.status() == DecisionStatus::Pending
            && matches!(
                decision.kind().as_str(),
                super::evaluate::KIND_ISSUE_START | super::KIND_TICKET_UPDATE
            )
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
