pub mod budget;
mod calendar;
mod capacity;
mod eligibility;
mod error;
mod inspection;
mod model;
mod provider;
mod queue;
pub mod wakeup;

use agent_supervisor_domain::Timestamp;
pub use agent_supervisor_domain::{
    CircuitStatus, Dependency, DependencyResolution, Priority, ProviderCircuit, ProviderPoolPolicy,
    ProviderPoolQuota, SchedulingMetadata,
};
use capacity::Capacity;
pub use eligibility::eligibility;
use eligibility::{post_provider_reason, pre_provider_reason};
pub use error::PlanningError;
pub use inspection::{CapacityCounters, Counter, ProviderPoolStatus};
pub use model::{
    Candidate, CandidateKind, CapacityCaps, HandledGuard, NonLaunchingAction, NonLaunchingStep,
    Plan, PlanPolicy, PlanSnapshot, PlanState, PlannedItem, ProfileOption, ProfileRoute, Reason,
    RepositoryPolicy, RepositoryRule, SkippedProfile, Workload, record_handled_guard,
};
pub use queue::{ForgeRequest, Readiness, StepScores, StepTrigger};
use std::collections::BTreeSet;
use wakeup::evaluate_wakeup_gate;

/// Computes an ordered plan without reading or mutating external state.
///
/// # Errors
/// Returns an error for duplicate candidate identities or invalid wake-up timestamps.
pub fn plan<P: Clone>(
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
) -> Result<Plan<P>, PlanningError> {
    let mut ids = BTreeSet::new();
    if snapshot
        .candidates
        .iter()
        .any(|candidate| !ids.insert(&candidate.id))
    {
        return Err(PlanningError::InvalidConfig {
            reason: "planning candidate identities must be unique",
        });
    }
    let gate = evaluate_wakeup_gate(now, state.wakeups, policy.wakeup)?;
    let mut candidates: Vec<_> = snapshot.candidates.clone();
    for candidate in &mut candidates {
        candidate.repository = policy.candidate_repository(candidate).cloned();
    }
    candidates.retain(|candidate| {
        policy
            .only_work
            .as_ref()
            .is_none_or(|work| work == &candidate.work_id)
    });
    for candidate in &mut candidates {
        let trigger = match candidate.kind {
            CandidateKind::Issue | CandidateKind::LinearIssue => "ticket_ready",
            CandidateKind::Review => "review_requested",
            CandidateKind::CiFix => "ci_failed",
            CandidateKind::Resume if candidate.trigger == StepTrigger::PostMergeValidation => {
                "post_merge_validation"
            }
            CandidateKind::Resume => "resume",
            CandidateKind::Cleanup => continue,
        };
        if candidate.step_score.is_none()
            && let Some(priority) = candidate
                .repository
                .as_ref()
                .and_then(|repo| policy.workflow_priorities.get(repo))
                .and_then(|priorities| priorities.get(trigger))
        {
            candidate.step_score = Some(*priority);
        }
    }
    candidates.sort_by(|a, b| queue::compare(a, b, &policy.step_scores));
    let ticket_start_gate = if matches!(&gate, wakeup::WakeupGate::Defer(deferral)
        if deferral.reason == wakeup::WakeupBlockReason::Debounce)
        && candidates
            .iter()
            .any(|candidate| candidate.trigger == StepTrigger::IssueStart)
    {
        evaluate_wakeup_gate(now, state.wakeups, &policy.wakeup.without_debounce())?
    } else {
        gate.clone()
    };
    let mut capacity = Capacity::read(snapshot, policy);
    let counters = inspection::counters(&capacity, policy, state, now, &gate);
    let mut selected_work = BTreeSet::new();
    let mut items = Vec::new();
    for candidate in candidates {
        let candidate_gate = if candidate.trigger == StepTrigger::IssueStart {
            &ticket_start_gate
        } else {
            &gate
        };
        let (item, is_probe) = plan_candidate(
            candidate,
            snapshot,
            policy,
            state,
            now,
            candidate_gate,
            &capacity,
            &selected_work,
        );
        if item.reason == Reason::Selected {
            capacity.select(&item.candidate, item.provider_pool.as_deref(), is_probe);
            selected_work.insert(item.candidate.work_id.clone());
        }
        items.push(item);
    }
    Ok(Plan {
        items,
        capacity: counters,
    })
}

type CandidateRouting<P> = (
    Reason,
    Option<HandledGuard>,
    Option<P>,
    Vec<SkippedProfile>,
    Option<String>,
    Option<String>,
    Option<Timestamp>,
    bool,
);

fn early_routing<P: Clone>(
    candidate: &Candidate,
    snapshot: &PlanSnapshot<P>,
    state: &PlanState<'_>,
    now: &Timestamp,
    reason: Reason,
    handled_guard: Option<HandledGuard>,
) -> CandidateRouting<P> {
    if matches!(reason, Reason::WorkflowWait | Reason::WorkflowHuman) {
        return (reason, None, None, Vec::new(), None, None, None, false);
    }
    let (profile, skipped, selected_name, pool) =
        snapshot.profile_routes.get(&candidate.id).map_or_else(
            || {
                (
                    None,
                    Vec::new(),
                    None,
                    snapshot.default_provider_pool.clone(),
                )
            },
            |route| {
                let profile = route.profile.clone().or_else(|| {
                    (!route.ordered_fallback)
                        .then(|| route.options.first().map(|opt| opt.profile.clone()))
                        .flatten()
                });
                let pool = route
                    .provider_pool
                    .clone()
                    .or_else(|| route.options.first().map(|opt| opt.provider_pool.clone()));
                (
                    profile,
                    route.skipped.clone(),
                    route.selected_name.clone(),
                    pool,
                )
            },
        );
    let next_retry = if reason == Reason::Retry {
        state
            .retry_after
            .get(&candidate.work_id)
            .into_iter()
            .chain(state.retry_after.get(&candidate.id))
            .filter(|until| *until > now)
            .max()
            .cloned()
    } else {
        None
    };
    (
        reason,
        handled_guard,
        profile,
        skipped,
        selected_name,
        pool,
        next_retry,
        false,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "candidate planning joins pure snapshot, policy, state, clock and capacity inputs"
)]
fn plan_candidate<P: Clone>(
    candidate: Candidate,
    snapshot: &PlanSnapshot<P>,
    policy: &PlanPolicy<'_>,
    state: &PlanState<'_>,
    now: &Timestamp,
    gate: &wakeup::WakeupGate,
    capacity: &Capacity,
    selected_work: &BTreeSet<String>,
) -> (PlannedItem<P>, bool) {
    let early = if selected_work.contains(&candidate.work_id) && candidate.is_ticket_start() {
        Some((Reason::Reserved, None))
    } else {
        pre_provider_reason(&candidate, snapshot, policy, state, now)
    };
    let (
        reason,
        handled_guard,
        profile,
        skipped_profiles,
        selected_name,
        provider_pool,
        next_retry_at,
        probe,
    ) = if let Some((reason, handled_guard)) = early {
        early_routing(&candidate, snapshot, state, now, reason, handled_guard)
    } else {
        let eval = provider::evaluate_candidate_provider(
            &candidate, snapshot, policy, state, now, capacity,
        );
        let reason = post_provider_reason(&candidate, policy, gate, capacity, &eval);
        let pool = eval.blocking_pool.or(eval.provider_pool);
        let next_retry = if reason == Reason::ProviderOutage {
            eval.next_retry_at
        } else {
            None
        };
        (
            reason,
            None,
            eval.profile,
            eval.skipped,
            eval.selected_name,
            pool,
            next_retry,
            eval.is_recovery_probe && reason == Reason::Selected,
        )
    };
    let mut item = PlannedItem {
        profile,
        skipped_profiles,
        next_retry_at,
        provider_pool,
        candidate,
        reason,
        handled_guard,
        explanation: String::new(),
    };
    item.explanation = inspection::explanation(
        &item,
        snapshot,
        policy,
        state,
        capacity,
        selected_name.as_deref(),
        probe,
    );
    (item, probe)
}
