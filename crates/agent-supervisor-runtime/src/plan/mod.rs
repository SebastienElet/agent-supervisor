mod model;

use std::collections::BTreeMap;

use agent_supervisor_config::ResolvedProfile;
use agent_supervisor_domain::Timestamp;
use agent_supervisor_planning::{Candidate, HandledGuard, Reason, record_handled_guard};
use agent_supervisor_store::planning::PlanState;
use serde::{Deserialize, Serialize};

use crate::run::RunError;

pub(crate) use model::resolve_new_starts_per_pass;
pub use model::{Plan, PlanPolicy, ResolvedCap};

pub type PlanSnapshot = agent_supervisor_planning::PlanSnapshot<ResolvedProfile>;
pub type ProfileOption = agent_supervisor_planning::ProfileOption<ResolvedProfile>;
pub type ProfileRoute = agent_supervisor_planning::ProfileRoute<ResolvedProfile>;
pub type PlannedItem = agent_supervisor_planning::PlannedItem<ResolvedProfile>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanInput {
    pub snapshot: PlanSnapshot,
    pub policy: PlanPolicy,
    pub state: PlanState,
    pub evaluated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_starts_per_pass_origin: Option<String>,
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
    plan_with_guards(snapshot, policy, state, &BTreeMap::new(), now)
}

pub(crate) fn plan_with_guards(
    snapshot: &PlanSnapshot,
    policy: &PlanPolicy,
    state: &PlanState,
    handled_guards: &BTreeMap<String, HandledGuard>,
    now: &Timestamp,
) -> Result<Plan, RunError> {
    let mut closed_ticket_starts = std::collections::BTreeSet::new();
    let mut closed_ticket_guards = BTreeMap::new();
    for record in state
        .session_cleanups
        .values()
        .filter(|record| record.blocks_ticket_start())
    {
        closed_ticket_starts.insert(record.work_id.clone());
        let guard = if record.closed {
            HandledGuard::CleanupClosed
        } else {
            HandledGuard::CleanupPending
        };
        record_handled_guard(&mut closed_ticket_guards, record.work_id.clone(), guard);
    }
    let planning_state = agent_supervisor_planning::PlanState {
        cooldowns: &state.cooldowns,
        retry_after: &state.retry_after,
        provider_circuits: &state.provider_circuits,
        paused_repositories: &state.paused_repositories,
        handled_events: &state.handled_events,
        handled_guards,
        closed_ticket_starts: &closed_ticket_starts,
        closed_ticket_guards: &closed_ticket_guards,
        ignored_work: &state.ignored_work,
        wakeups: &state.wakeups,
    };
    let computed =
        agent_supervisor_planning::plan(snapshot, &policy.planning(), &planning_state, now)?;
    let mut recorded_snapshot = snapshot.clone();
    recorded_snapshot.candidates.sort_by(|a, b| a.id.cmp(&b.id));
    recorded_snapshot.workload.sort_by(|a, b| {
        (
            &a.work_id,
            &a.repository,
            a.active_slots,
            a.manual_slots,
            &a.provider_pool,
        )
            .cmp(&(
                &b.work_id,
                &b.repository,
                b.active_slots,
                b.manual_slots,
                &b.provider_pool,
            ))
    });
    let new_starts_per_pass = policy.new_starts_per_pass();
    let origin = new_starts_per_pass.origin.clone();
    Ok(Plan {
        items: computed.items,
        capacity: computed.capacity,
        new_starts_per_pass,
        input: Some(PlanInput {
            snapshot: recorded_snapshot,
            policy: policy.clone(),
            state: state.clone(),
            evaluated_at: now.clone(),
            new_starts_per_pass_origin: Some(origin),
        }),
    })
}
