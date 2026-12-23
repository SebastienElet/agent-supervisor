mod capacity;
mod eligibility;
mod inspection;
mod metadata;
mod model;
mod queue;

use crate::{
    run::{RunError, evaluate_wakeup_gate},
    state::Timestamp,
};
pub use agent_supervisor_domain::{Dependency, DependencyResolution, Priority, SchedulingMetadata};
use capacity::Capacity;
use eligibility::candidate_reason;
pub(crate) use eligibility::eligibility;
pub use inspection::{CapacityCounters, Counter, PlanInput};
pub use metadata::{github_metadata, linear_metadata};
pub use model::{
    Candidate, CandidateKind, CapacityCaps, Plan, PlanPolicy, PlanSnapshot, PlanState, PlannedItem,
    ProfileRoute, Reason, RepositoryPolicy, RepositoryRule, Reservation, ReservationDelivery,
    Workload,
};
pub use queue::{ForgeRequest, Readiness, StepScores, StepTrigger};
use std::collections::BTreeSet;

/// Computes an ordered plan without reading or mutating external state.
///
/// # Errors
/// Returns an error for duplicate candidate identities or invalid wake-up timestamps.
pub fn plan(
    snapshot: &PlanSnapshot,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
) -> Result<Plan, RunError> {
    let mut ids = BTreeSet::new();
    if snapshot
        .candidates
        .iter()
        .any(|candidate| !ids.insert(&candidate.id))
    {
        return Err(RunError::InvalidConfig {
            reason: "planning candidate identities must be unique",
        });
    }
    let gate = evaluate_wakeup_gate(now, &state.wakeups, &policy.wakeup)?;
    let mut candidates: Vec<_> = snapshot.candidates.clone();
    for candidate in &mut candidates {
        if candidate.kind == CandidateKind::LinearIssue || candidate.repository.is_none() {
            candidate.repository = policy.linear_target(&candidate.work_id).cloned();
        }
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
            CandidateKind::Resume => "resume",
            CandidateKind::Cleanup => continue,
        };
        if let Some(priority) = candidate
            .repository
            .as_ref()
            .and_then(|repo| policy.workflow_priorities.get(repo))
            .and_then(|priorities| priorities.get(trigger))
        {
            candidate.step_score = Some(*priority);
        }
    }
    candidates.sort_by(|a, b| queue::compare(a, b, &policy.step_scores));
    let mut capacity = Capacity::read(snapshot, policy);
    let counters = inspection::counters(&capacity, policy, &gate);
    let mut selected_work = BTreeSet::new();
    let mut items = Vec::new();
    for candidate in candidates {
        let reason = if selected_work.contains(&candidate.work_id) && candidate.is_ticket_start() {
            Reason::Reserved
        } else {
            candidate_reason(&candidate, snapshot, policy, state, now, &gate, &capacity)
        };
        let profile = snapshot
            .profile_routes
            .get(&candidate.id)
            .map(|route| route.profile.clone());
        let mut item = PlannedItem {
            profile,
            candidate,
            reason,
            explanation: String::new(),
        };
        item.explanation = inspection::explanation(&item, policy, &capacity);
        if reason == Reason::Selected {
            capacity.select(&item.candidate);
            selected_work.insert(item.candidate.work_id.clone());
        }
        items.push(item);
    }
    let mut recorded_snapshot = snapshot.clone();
    recorded_snapshot.candidates.sort_by(|a, b| a.id.cmp(&b.id));
    recorded_snapshot.workload.sort_by(|a, b| {
        (&a.work_id, &a.repository, a.active_slots, a.manual_slots).cmp(&(
            &b.work_id,
            &b.repository,
            b.active_slots,
            b.manual_slots,
        ))
    });
    Ok(Plan {
        items,
        capacity: counters,
        input: Some(PlanInput {
            snapshot: recorded_snapshot,
            policy: policy.clone(),
            state: state.clone(),
            evaluated_at: now.clone(),
        }),
    })
}
