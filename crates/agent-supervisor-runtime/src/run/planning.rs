mod candidates;
mod filters;
mod guards;
mod profiles;
mod workflows;
mod workload;

pub(super) use candidates::{decision_candidate, decision_work_id, issue_candidate, pr_work_id};
pub(super) use filters::{discard_ineligible_pending, filter_resolved_candidates};
pub(crate) use guards::{
    collect_ignored_tickets, finished_without_pr_matches_current_tickets,
    record_state_handled_guards, source_reference_ticket_key, status_str_handled_guard,
};
pub(super) use profiles::{DispatchTarget, quota, resolve_profile_route, select_dispatch_target};
pub(super) use workflows::{evaluate, evaluate_snapshot, refresh_ignored};

use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterId, HerdrRuntime};
use agent_supervisor_planning::{CandidateKind, Readiness, StepTrigger};
use agent_supervisor_process::{
    herdr::{AgentStatus, HerdrSnapshot},
    route::RouteDecision,
};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState, RunMode};

use crate::plan::{PlanPolicy, PlanSnapshot};

use super::DegradedScopes;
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
            let candidate_rt = candidate_runtime(state, policy, &candidate);
            candidate.available &= !herdr.has_unresolved_workspaces()
                && !herdr.is_runtime_unavailable(candidate_rt)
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
    if decision.kind().as_str() == super::KIND_POST_MERGE_VALIDATION
        && !super::personal::decision_matches_post_merge_request(decision, state, policy)
    {
        return false;
    }
    refreshed.iter().any(|(adapter, degraded)| {
        super::evaluate_pending_decision_with_herdr(decision, *adapter, degraded, state, herdr)
            == super::ReevaluationOutcome::Justified
    })
}

fn candidate_runtime(
    state: &MachineState,
    policy: &PlanPolicy,
    candidate: &agent_supervisor_planning::Candidate,
) -> HerdrRuntime {
    if let Some(execution) = state.planning().executions.get(&candidate.work_id) {
        return execution.runtime;
    }
    policy
        .candidate_repository(candidate)
        .map_or(HerdrRuntime::Tui, |repo| policy.herdr_runtime(repo))
}

fn execution_is_active(state: &MachineState, herdr: &HerdrSnapshot, work: &str) -> bool {
    state
        .planning()
        .executions
        .get(work)
        .is_some_and(|execution| {
            if herdr.is_runtime_unavailable(execution.runtime) {
                return !execution.is_completion_confirmed();
            }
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
    _source: &dyn super::HerdrSource,
    justified_pending: &[DecisionRecord],
    uses_webhook: bool,
) {
    let queued: BTreeSet<_> = justified_pending
        .iter()
        .map(|decision| decision.id().as_str())
        .collect();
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
        let live_review_blocked = state.mode() == RunMode::Live
            && uses_webhook
            && candidate.kind == CandidateKind::Review;
        let blocked_by_stopped_session = state.mode() == RunMode::Live
            && candidate.issue
            && candidate.open
            && !candidate.linked_pr
            && !candidate.resume_authorized
            && has_stopped_session(state, herdr, &candidate.work_id);
        if !queued.contains(candidate.id.as_str())
            || live_review_blocked
            || blocked_by_stopped_session
        {
            candidate.readiness = Readiness::DispatchBlocked;
        }
    }
}

fn has_stopped_session(state: &MachineState, herdr: &HerdrSnapshot, work_id: &str) -> bool {
    let execution = state.planning().executions.get(work_id);
    herdr.agents().iter().any(|agent| {
        let owned_by_work =
            execution.is_some_and(|exec| agent.terminal_id().as_str() == exec.terminal_id);
        let matches_work =
            owned_by_work || agent.issue_key().is_some_and(|key| key.as_str() == work_id);
        if !matches_work {
            return false;
        }
        if agent.status() == AgentStatus::Blocked {
            return true;
        }
        agent.completion_seq().is_some()
            && !(owned_by_work
                && execution.is_some_and(
                    agent_supervisor_store::planning::Execution::is_completion_confirmed,
                ))
    })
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
        .filter(|candidate| {
            candidate.is_ticket_start() || candidate.trigger == StepTrigger::PostMergeValidation
        })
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
            if policy.is_post_merge_validation_request(ticket)
                && !super::personal::handled_post_merge_validation(state, &candidate.work_id)
            {
                candidate.kind = CandidateKind::Resume;
                candidate.trigger = StepTrigger::PostMergeValidation;
            }
            super::pr_links::apply_ticket_publication(&mut candidate, state, policy, refreshed);
            candidate.active_session |= execution_is_active(state, herdr, &candidate.work_id);
            if !candidate.active_session
                && (state.planning().executions.contains_key(&candidate.work_id)
                    || ticket_needs_human(state, &candidate.work_id, &[ticket.event_id()]))
            {
                candidate.readiness = Readiness::DispatchBlocked;
            }
            let candidate_rt = candidate_runtime(state, policy, &candidate);
            candidate.available &= !herdr.has_unresolved_workspaces()
                && !herdr.is_runtime_unavailable(candidate_rt)
                && refreshed.get(&adapter.adapter()).is_some_and(|degraded| {
                    !degraded.covers_ticket(ticket.tracker(), ticket.id(), Some(ticket))
                });
            candidates.push(candidate);
        }
    }
}
