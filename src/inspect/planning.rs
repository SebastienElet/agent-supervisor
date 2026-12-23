use agent_supervisor_domain::{AdapterResult, Timestamp};
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_runtime::{
    control,
    observations::Observations,
    plan::{Plan, PlanPolicy, PlanSnapshot, PlannedItem, plan},
    run::{DEFAULT_POLL_INTERVAL_SECS, extract_wakeup_timestamps},
};
use agent_supervisor_store::{
    claims::elapsed_seconds,
    incidents::IncidentMetrics,
    planning::PlanState,
    store::{DecisionStatus, MachineState, StateStore},
};

pub(super) fn evaluate(
    state: Option<&MachineState>,
    observations: &Observations,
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
            candidates: Vec::new(),
            workload: Vec::new(),
            quota_used_percent: None,
        },
        |input| input.snapshot.clone(),
    );
    let policy = input.map_or_else(PlanPolicy::default, |input| input.policy.clone());
    let mut planning = state.map_or_else(PlanState::default, |state| state.planning().clone());
    if let Some(input) = input {
        planning
            .handled_events
            .extend(input.state.handled_events.iter().cloned());
    }
    if let Some(state) = state {
        for candidate in &snapshot.candidates {
            if state.decisions().iter().any(|decision| {
                decision.id().as_str() == candidate.id
                    && matches!(
                        decision.status(),
                        DecisionStatus::Sent
                            | DecisionStatus::Claimed
                            | DecisionStatus::AwaitingHuman
                    )
            }) {
                planning.handled_events.insert(candidate.id.clone());
            }
        }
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

pub(super) fn countdown(last: Option<&Timestamp>, now: &Timestamp) -> String {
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

pub(super) fn metrics(
    plan: &Plan,
    observations: &Observations,
    now: &Timestamp,
    state: Option<&MachineState>,
) -> serde_json::Value {
    let waits: Vec<_> = plan
        .items
        .iter()
        .filter(|item| item.candidate.kind == CandidateKind::Review)
        .map(|item| {
            serde_json::json!({"work_id": item.candidate.work_id, "seconds": elapsed_seconds(&item.candidate.queued_at, now)})
        })
        .collect();
    serde_json::json!({"incidents": state.map_or_else(IncidentMetrics::default, |state| state.planning().incidents.metrics()), "review_wait": waits, "reviewed_then_merged": observations.reviewed_then_merged.len(), "coverage": "Pull requests observed with a submitted review before a later merged snapshot or confirmed cleanup target; unavailable historical merges are not inferred."})
}

pub(super) fn apply_to_pipeline(rows: &mut Vec<super::pipeline::PipelineRow>, plan: &Plan) {
    for item in &plan.items {
        let route_detail = route_detail_lines(item);
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.decision_id.as_deref() == Some(&item.candidate.id))
        {
            row.candidate_id = Some(item.candidate.id.clone());
            row.observation |= item.excluded();
            row.delivery.clone_from(&item.explanation);
            row.detail.push_str("\nPlanning      ");
            row.detail.push_str(&item.explanation);
            row.detail.push_str(&route_detail);
        } else {
            let mut detail = item.explanation.clone();
            detail.push_str(&route_detail);
            rows.push(super::pipeline::PipelineRow {
                title: format!("{:?} · {}", item.candidate.kind, item.candidate.work_id),
                origin: item
                    .candidate
                    .repository
                    .as_ref()
                    .map_or_else(|| "Unresolved repository".to_owned(), ToString::to_string),
                status: item.reason.as_str().to_owned(),
                delivery: item.explanation.clone(),
                detail,
                links: Vec::new(),
                decision_id: None,
                candidate_id: Some(item.candidate.id.clone()),
                terminal_id: None,
                observation: item.excluded(),
                webhook: false,
            });
        }
    }
}

fn route_detail_lines(item: &PlannedItem) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if let Some(profile) = &item.profile {
        let _ = write!(out, "\nProfile       {profile}");
    }
    for skipped in &item.skipped_profiles {
        let _ = write!(out, "\nSkipped       {skipped}");
    }
    out
}
