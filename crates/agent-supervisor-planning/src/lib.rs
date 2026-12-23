pub mod budget;
mod capacity;
mod eligibility;
mod error;
mod inspection;
mod model;
mod queue;
pub mod wakeup;

use agent_supervisor_domain::Timestamp;
pub use agent_supervisor_domain::{Dependency, DependencyResolution, Priority, SchedulingMetadata};
use capacity::Capacity;
use eligibility::candidate_reason;
pub use eligibility::eligibility;
pub use error::PlanningError;
pub use inspection::{CapacityCounters, Counter};
pub use model::{
    Candidate, CandidateKind, CapacityCaps, Plan, PlanPolicy, PlanSnapshot, PlanState, PlannedItem,
    ProfileRoute, Reason, RepositoryPolicy, RepositoryRule, SkippedProfile, Workload,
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
        let (profile, skipped_profiles) = snapshot
            .profile_routes
            .get(&candidate.id)
            .map_or((None, Vec::new()), |route| {
                (route.profile.clone(), route.skipped.clone())
            });
        let mut item = PlannedItem {
            profile,
            skipped_profiles,
            candidate,
            reason,
            explanation: String::new(),
        };
        item.explanation = inspection::explanation(&item, snapshot, policy, &capacity);
        if reason == Reason::Selected {
            capacity.select(&item.candidate);
            selected_work.insert(item.candidate.work_id.clone());
        }
        items.push(item);
    }
    Ok(Plan {
        items,
        capacity: counters,
    })
}
