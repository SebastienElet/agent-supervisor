mod actions;
mod events;
mod scope;

pub use actions::{check_start_candidate, is_writable, join_session, write_priority};
use events::collect_events;

use agent_supervisor_domain::{AdapterResult, Timestamp, current_build, now_utc_timestamp};
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_process::herdr::AgentSnapshot;
use agent_supervisor_store::{
    claims::elapsed_seconds,
    incidents::IncidentMetrics,
    outcome_metrics::OutcomeMetricsState,
    planning::PlanState,
    store::{MachineState, StateStore},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    control,
    observations::{Observations, SelfUpdateObservation},
    plan::{Plan, PlanPolicy, PlanSnapshot, plan},
    projection::{DecisionRow, decision_rows},
    run::{DEFAULT_POLL_INTERVAL_SECS, extract_wakeup_timestamps},
};

#[derive(Debug, Clone, Serialize)]
pub struct RecordedDelivery {
    pub at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub status_code: u16,
    pub delivery_id: String,
    pub decisions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordedBlockedWebhook {
    pub at: Timestamp,
    pub decision_id: String,
    pub reason: String,
}

pub struct InspectionSnapshot {
    pub state: Option<MachineState>,
    pub observations: Observations,
    pub evaluated_at: Timestamp,
    pub status: Value,
    pub decisions: Vec<DecisionRow>,
    pub deliveries: Vec<RecordedDelivery>,
    pub blocked_webhooks: Vec<RecordedBlockedWebhook>,
    pub events: Vec<String>,
    pub planned: Plan,
    pub agents: Vec<AgentSnapshot>,
    pub operator_policy: PlanPolicy,
    pub self_update: Option<SelfUpdateObservation>,
}

/// Reads persisted state and observations and builds a complete inspection projection.
///
/// # Errors
/// Returns a user-facing diagnostic if persisted state, observations, markers, or timestamps
/// cannot be read or validated.
pub fn read_snapshot_at(
    store: &StateStore,
    at: Option<&str>,
) -> Result<InspectionSnapshot, String> {
    let mut state = store
        .load_state()
        .map_err(|_| "cannot read state.json (I/O, schema or mode mismatch)")?;
    let observations =
        Observations::load(store.paths()).map_err(|_| "cannot read observations.json")?;
    if let Some(state) = &mut state {
        if !observations.adapters.is_empty() {
            state.set_live_adapters(&observations.adapters);
        }
        scope::filter_incidents_for_inspection(state, &observations);
    }
    let now = at
        .map_or_else(now_utc_timestamp, Timestamp::parse)
        .map_err(|_| "invalid inspection timestamp")?;
    let decisions = state
        .as_ref()
        .map(|state| decision_rows(state, store, &now, &observations))
        .transpose()?
        .unwrap_or_default();
    let planned = evaluate_plan(state.as_ref(), &observations, &decisions, store, &now)?;
    let counts = decision_counts(&decisions);
    let errors: Vec<_> = observations
        .passes
        .iter()
        .rev()
        .flat_map(|pass| {
            pass.errors
                .iter()
                .map(move |code| json!({"at": pass.at, "code": code}))
        })
        .collect();
    let (events, cleanup_events) = collect_events(state.as_ref(), &observations, store)?;

    let deliveries = recorded_deliveries(&observations);
    let blocked_webhooks = recorded_blocked_webhooks(&observations);
    let status = json!({
        "build": current_build(),
        "decisions": decisions,
        "deliveries": deliveries,
        "blocked_webhooks": blocked_webhooks,
        "incidents": state.as_ref().map(|state| &state.planning().incidents),
        "session_events": state.as_ref().map(|state| &state.planning().session_events),
        "plan": planned,
        "planned_queue": planned.items,
        "capacity": planned.capacity,
        "source_observed_at": observations.plan.as_ref().and_then(|plan| plan.input.as_ref()).map(|input| &input.evaluated_at),
        "planning_inputs_available": observations.plan.as_ref().is_some_and(|plan| plan.input.is_some()),
        "next_pass_in": countdown(observations.passes.last().map(|pass| &pass.at), &now),
        "metrics": metrics(&planned, &observations, &now, state.as_ref()),
        "cleanup_events": cleanup_events,
        "self_update": observations.last_self_update,
        "mode": store.mode(),
        "paused": control::is_paused(store.paths()).map_err(|_| "cannot read pause marker")?,
        "initialized": state.is_some(),
        "last_pass": state.as_ref().map(MachineState::updated_at),
        "last_attempt": observations.passes.last(),
        "observations_available": !observations.passes.is_empty(),
        "active_issue_sessions": observations.active_issue_sessions,
        "worktree_overlaps": observations.worktree_overlaps,
        "loop_warnings": observations.loop_warnings,
        "failed_wakeups": (!observations.passes.is_empty()).then(|| observations.passes.iter().filter(|pass| pass.failed_wakeup).count()),
        "recent_errors": errors,
        "counters": {
            "decisions": counts,
            "pull_requests": state.iter().flat_map(|state| state.adapters().values()).map(|adapter| adapter.pull_requests().len()).sum::<usize>(),
            "tickets": state.iter().flat_map(|state| state.adapters().values()).map(|adapter| adapter.tickets().len()).sum::<usize>(),
        },
        "coverage": "Recent attempts are bounded to 20; older installations have no pass-failure telemetry."
    });
    let operator_policy = planned
        .input
        .as_ref()
        .map_or_else(PlanPolicy::default, |input| input.policy.clone());
    let agents = observations.agents.clone();
    let self_update = observations.last_self_update.clone();
    Ok(InspectionSnapshot {
        state,
        observations,
        evaluated_at: now,
        status,
        decisions,
        deliveries,
        blocked_webhooks,
        events,
        planned,
        agents,
        operator_policy,
        self_update,
    })
}

fn evaluate_plan(
    state: Option<&MachineState>,
    observations: &Observations,
    decisions: &[DecisionRow],
    store: &StateStore,
    now: &Timestamp,
) -> Result<Plan, String> {
    let input = observations
        .plan
        .as_ref()
        .and_then(|plan| plan.input.as_ref());
    let mut snapshot = input.map_or_else(
        || PlanSnapshot {
            profile_routes: std::collections::BTreeMap::new(),
            unresolved_workflow_events: std::collections::BTreeMap::new(),
            non_launching_steps: std::collections::BTreeMap::new(),
            candidates: Vec::new(),
            workload: Vec::new(),
            quota_used_percent: None,
            default_provider_pool: None,
        },
        |input| input.snapshot.clone(),
    );
    let mut policy = input.map_or_else(PlanPolicy::default, |input| input.policy.clone());
    if let Some(origin) = input.and_then(|input| input.new_starts_per_pass_origin.clone()) {
        policy.new_starts_per_pass_origin = Some(origin);
    }
    let mut planning = state.map_or_else(PlanState::default, |state| state.planning().clone());
    if let Some(input) = input {
        planning
            .handled_events
            .extend(input.state.handled_events.iter().cloned());
    }
    for decision in decisions.iter().filter(|decision| {
        matches!(
            decision.status.as_str(),
            "sent" | "claimed" | "awaiting_human"
        )
    }) {
        if snapshot
            .candidates
            .iter()
            .any(|candidate| candidate.id == decision.id)
        {
            planning.handled_events.insert(decision.id.clone());
        }
        for source in &decision.sources {
            if let Some(key) = source
                .reference
                .strip_prefix("github_issues:")
                .or_else(|| source.reference.strip_prefix("gitlab_issues:"))
                .or_else(|| source.reference.strip_prefix("linear:"))
            {
                planning.handled_events.insert(format!("issue:{key}"));
            }
        }
    }
    if let Some(state) = state {
        planning.wakeups = extract_wakeup_timestamps(state).map_err(|error| error.to_string())?;
    }
    let paused = control::is_paused(store.paths()).map_err(|error| error.to_string())?;
    if paused {
        planning
            .paused_repositories
            .extend(policy.repositories.keys().cloned());
    }
    if observations
        .passes
        .last()
        .is_some_and(|pass| pass.outcome == "failed")
        || state.map(MachineState::updated_at) != observations.state_updated_at.as_ref()
    {
        for candidate in &mut snapshot.candidates {
            candidate.available = false;
        }
    }
    planning.ignored_work.clear();
    let ignored = control::ignored(store.paths()).map_err(|error| error.to_string())?;
    if let Some(state) = state {
        for ticket in state.adapters().values().flat_map(AdapterResult::tickets) {
            if ignored.contains(&control::work_key(&ticket.event_id())) {
                planning.ignored_work.insert(ticket.key().to_string());
            }
        }
        for candidate in &snapshot.candidates {
            if state
                .decisions()
                .iter()
                .chain(state.history())
                .any(|decision| {
                    decision.id().as_str() == candidate.id
                        && decision
                            .event_ids()
                            .iter()
                            .any(|event| ignored.contains(&control::work_key(event)))
                })
            {
                planning.ignored_work.insert(candidate.work_id.clone());
            }
        }
    }
    plan(&snapshot, &policy, &planning, now).map_err(|error| error.to_string())
}

fn countdown(last: Option<&Timestamp>, now: &Timestamp) -> String {
    let remaining = last
        .and_then(|last| elapsed_seconds(last, now))
        .map_or(DEFAULT_POLL_INTERVAL_SECS, |age| {
            DEFAULT_POLL_INTERVAL_SECS.saturating_sub(age)
        });
    format!(
        "{:02}:{:02}",
        remaining.div_euclid(60),
        remaining.rem_euclid(60)
    )
}

fn metrics(
    plan: &Plan,
    observations: &Observations,
    now: &Timestamp,
    state: Option<&MachineState>,
) -> Value {
    let waits: Vec<_> = plan
        .items
        .iter()
        .filter(|item| item.candidate.kind == CandidateKind::Review)
        .map(|item| {
            json!({"work_id": item.candidate.work_id, "seconds": elapsed_seconds(&item.candidate.queued_at, now)})
        })
        .collect();
    let autonomous_outcomes = state.map_or_else(
        || OutcomeMetricsState::empty().aggregate(),
        |state| state.planning().outcome_metrics.aggregate(),
    );
    json!({
        "incidents": state.map_or_else(IncidentMetrics::default, |state| state.planning().incidents.metrics()),
        "autonomous_outcomes": autonomous_outcomes,
        "review_wait": waits,
        "reviewed_then_merged": observations.reviewed_then_merged.len(),
        "coverage": "Pull requests observed with a submitted review before a later merged snapshot or confirmed cleanup target; unavailable historical merges are not inferred."
    })
}

fn recorded_deliveries(observations: &Observations) -> Vec<RecordedDelivery> {
    observations
        .passes
        .iter()
        .flat_map(|pass| {
            pass.deliveries().into_iter().map(|delivery| {
                let decisions = if delivery.decisions.is_empty() {
                    pass.sent_decisions
                        .iter()
                        .map(ToString::to_string)
                        .collect()
                } else {
                    delivery.decisions.iter().map(ToString::to_string).collect()
                };
                RecordedDelivery {
                    at: pass.at.clone(),
                    destination: delivery.destination.clone(),
                    context: delivery.context.clone(),
                    status_code: delivery.status_code,
                    delivery_id: delivery.delivery_id.clone(),
                    decisions,
                }
            })
        })
        .collect()
}

fn recorded_blocked_webhooks(observations: &Observations) -> Vec<RecordedBlockedWebhook> {
    observations
        .passes
        .iter()
        .flat_map(|pass| {
            pass.blocked_webhooks
                .iter()
                .map(|blocked| RecordedBlockedWebhook {
                    at: pass.at.clone(),
                    decision_id: blocked.decision_id.to_string(),
                    reason: blocked.reason.clone(),
                })
        })
        .collect()
}

fn decision_counts(decisions: &[DecisionRow]) -> serde_json::Map<String, Value> {
    [
        "pending",
        "sent",
        "claimed",
        "awaiting_human",
        "handled",
        "expired",
        "obsolete",
    ]
    .into_iter()
    .map(|status| {
        (
            status.to_owned(),
            json!(decisions.iter().filter(|row| row.status == status).count()),
        )
    })
    .collect::<serde_json::Map<_, _>>()
}
