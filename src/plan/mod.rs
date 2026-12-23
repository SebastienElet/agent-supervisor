mod model;

use crate::{config::ResolvedProfile, run::RunError, state::Timestamp};
pub use agent_supervisor_collect::metadata::{github_metadata, linear_metadata};
pub use agent_supervisor_planning::{
    Candidate, CandidateKind, CapacityCaps, CapacityCounters, Counter, Dependency,
    DependencyResolution, ForgeRequest, Priority, Readiness, Reason, RepositoryPolicy,
    RepositoryRule, SchedulingMetadata, SkippedProfile, StepScores, StepTrigger, Workload,
};
pub use model::{Plan, PlanPolicy, PlanState, Reservation, ReservationDelivery};
use serde::{Deserialize, Serialize};

pub type PlanSnapshot = agent_supervisor_planning::PlanSnapshot<ResolvedProfile>;
pub type ProfileRoute = agent_supervisor_planning::ProfileRoute<ResolvedProfile>;
pub type PlannedItem = agent_supervisor_planning::PlannedItem<ResolvedProfile>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanInput {
    pub snapshot: PlanSnapshot,
    pub policy: PlanPolicy,
    pub state: PlanState,
    pub evaluated_at: Timestamp,
}

pub(crate) fn eligibility(candidate: &Candidate, policy: &PlanPolicy) -> Option<Reason> {
    agent_supervisor_planning::eligibility(candidate, &policy.planning())
}

/// Computes an ordered plan and records its application-level inputs.
///
/// # Errors
/// Returns an error for duplicate candidate identities or invalid wake-up timestamps.
pub fn plan(
    snapshot: &PlanSnapshot,
    policy: &PlanPolicy,
    state: &PlanState,
    now: &Timestamp,
) -> Result<Plan, RunError> {
    let computed =
        agent_supervisor_planning::plan(snapshot, &policy.planning(), &state.planning(), now)?;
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
        items: computed.items,
        capacity: computed.capacity,
        input: Some(PlanInput {
            snapshot: recorded_snapshot,
            policy: policy.clone(),
            state: state.clone(),
            evaluated_at: now.clone(),
        }),
    })
}
