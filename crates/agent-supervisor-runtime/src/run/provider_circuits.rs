use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AgentStatus, CircuitStatus, NonEmptyText, SessionEventKind, SessionEventRecord, Timestamp,
    is_provider_infrastructure_failure,
};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    session_events::{ReconciliationStatus, SessionEventConfig},
    store::{DecisionStatus, MachineState, RunLock, StatePaths},
};

use crate::plan::PlanPolicy;

use super::{PassInputs, RunError, WakeupDispatcher, session_events::PreparedSessionEvents};

#[must_use]
pub(super) fn infer_pool_from_agent_kind(kind: Option<&str>) -> Option<String> {
    match kind {
        Some("codex") => Some("codex".to_owned()),
        Some("agy") => Some("antigravity".to_owned()),
        Some("cursor") => Some("cursor".to_owned()),
        _ => None,
    }
}

pub(super) fn capture_terminal_pools(state: &MachineState) -> BTreeMap<String, (String, String)> {
    let mut pools = BTreeMap::new();
    for (work_id, execution) in &state.planning().executions {
        if let Some(profile) = &execution.profile {
            pools.insert(
                execution.terminal_id.clone(),
                (work_id.clone(), profile.definition.provider_pool.clone()),
            );
        }
    }
    pools
}

pub(super) fn record_accepted_session_event(
    state: &mut MachineState,
    policy: &PlanPolicy,
    now: &Timestamp,
    provider_pool: Option<&str>,
    record: &SessionEventRecord,
) -> Result<(), RunError> {
    if !is_provider_infrastructure_failure(record.kind(), record.error_class()) {
        return Ok(());
    }
    let Some(pool) = provider_pool else {
        return Ok(());
    };
    let Some((threshold, cooldown_secs)) = policy
        .provider_pools
        .get(pool)
        .and_then(agent_supervisor_domain::ProviderPoolPolicy::circuit_config)
    else {
        return Ok(());
    };
    let circuit = state
        .planning_mut()
        .provider_circuits
        .entry(pool.to_owned())
        .or_default();
    circuit
        .record_infrastructure_failure(now, record.error_class(), threshold, cooldown_secs)
        .map_err(RunError::Validation)
}

pub(super) fn activate_probe_if_due(
    state: &mut MachineState,
    pool: &str,
    work_id: &str,
    now: &Timestamp,
) -> Result<bool, RunError> {
    let Some(circuit) = state.planning_mut().provider_circuits.get_mut(pool) else {
        return Ok(false);
    };
    if !circuit.is_probe_ready(now) {
        return Ok(false);
    }
    circuit
        .begin_probe(work_id.to_owned(), now)
        .map_err(RunError::Validation)?;
    Ok(true)
}

pub(super) fn record_completed_execution(state: &mut MachineState, pool: &str, work_id: &str) {
    let probe_started = state
        .planning()
        .provider_circuits
        .get(pool)
        .and_then(|circuit| circuit.probe_started_at.clone());
    if session_had_infra_failure(state, work_id, probe_started.as_ref()) {
        return;
    }
    if let Some(circuit) = state.planning_mut().provider_circuits.get_mut(pool) {
        match circuit.status {
            CircuitStatus::HalfOpen if circuit.probe_work_id.as_deref() == Some(work_id) => {
                circuit.record_success();
            }
            CircuitStatus::Closed if circuit.consecutive_failures > 0 => {
                circuit.record_success();
            }
            CircuitStatus::Closed | CircuitStatus::Open | CircuitStatus::HalfOpen => {}
        }
    }
    prune_clean_circuits(state);
}

pub(super) fn ingest_baseline_session_events(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    paths: &StatePaths,
    now: &Timestamp,
    config: SessionEventConfig,
    policy: &PlanPolicy,
) -> Result<PreparedSessionEvents, RunError> {
    let prepared = super::session_events::ingest_and_reconcile(
        state,
        herdr,
        paths,
        now,
        config,
        policy,
        &BTreeMap::new(),
    )?;
    reconcile_circuits(state, herdr, policy, now, &[])?;
    Ok(prepared)
}

pub(super) fn recover_live_pass(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &PassInputs,
    dispatcher: &dyn WakeupDispatcher,
    herdr: &dyn super::HerdrSource,
    policy: &PlanPolicy,
) -> Result<crate::plan::Plan, RunError> {
    let recovery = dispatcher.recover(lock, state, &inputs.now);
    super::human::observe_questions(state, inputs, herdr)?;
    super::human::backfill_questions(state, inputs, herdr)?;
    super::human::auto_resolve_dependency_wait_questions(state, &inputs.now)?;
    super::human::surface_questions(state, inputs, lock.paths(), policy)?;
    recovery?;
    let pull_requests: Vec<_> = inputs
        .adapter_results
        .iter()
        .flat_map(|adapter| {
            adapter.pull_requests().iter().filter(|pr| {
                pr.state() == agent_supervisor_domain::PullRequestState::Open
                    && inputs
                        .degraded
                        .get(&adapter.adapter())
                        .is_some_and(|scope| !scope.covers_pr(&pr.key()))
            })
        })
        .collect();
    dispatcher.reconcile_direct_reviews(
        state,
        &pull_requests,
        policy,
        &inputs.herdr_snapshot,
        &inputs.now,
    )?;
    reconcile_circuits(state, &inputs.herdr_snapshot, policy, &inputs.now, &[])?;
    inputs.plan(state, policy, lock.paths())
}

pub(super) fn reconcile_circuits(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
    pruned_works: &[String],
) -> Result<(), RunError> {
    let half_open: Vec<(String, String, Option<Timestamp>)> = state
        .planning()
        .provider_circuits
        .iter()
        .filter(|(_, circuit)| circuit.status == CircuitStatus::HalfOpen)
        .filter_map(|(pool, circuit)| {
            Some((
                pool.clone(),
                circuit.probe_work_id.clone()?,
                circuit.probe_started_at.clone(),
            ))
        })
        .collect();

    for (pool, work_id, probe_started) in half_open {
        let had_infra_failure = session_had_infra_failure(state, &work_id, probe_started.as_ref());
        if !had_infra_failure && probe_succeeded(state, herdr, &work_id, probe_started.as_ref()) {
            if let Some(circuit) = state.planning_mut().provider_circuits.get_mut(&pool) {
                circuit.record_success();
            }
            continue;
        }
        let vanished = pruned_works.iter().any(|work| work == &work_id)
            && !has_live_herdr_agent(state, herdr, &work_id);
        if vanished
            && let Some((_, cooldown_secs)) = policy
                .provider_pools
                .get(&pool)
                .and_then(agent_supervisor_domain::ProviderPoolPolicy::circuit_config)
            && let Some(circuit) = state.planning_mut().provider_circuits.get_mut(&pool)
            && circuit.status == CircuitStatus::HalfOpen
        {
            circuit
                .reopen_after_lost_probe(now, cooldown_secs)
                .map_err(RunError::Validation)?;
        }
    }

    let closed_with_failures: Vec<String> = state
        .planning()
        .provider_circuits
        .iter()
        .filter(|(_, circuit)| {
            circuit.status == CircuitStatus::Closed && circuit.consecutive_failures > 0
        })
        .map(|(pool, _)| pool.clone())
        .collect();
    for pool in closed_with_failures {
        let last_failure = state
            .planning()
            .provider_circuits
            .get(&pool)
            .and_then(|circuit| circuit.last_failure_at.clone());
        let has_clean_completion = state
            .planning()
            .session_events
            .sessions
            .values()
            .any(|obs| {
                obs.provider_pool.as_deref() == Some(pool.as_str())
                    && obs.last_kind == SessionEventKind::Stop
                    && obs.reconciliation == ReconciliationStatus::Corroborated
                    && last_failure
                        .as_ref()
                        .is_none_or(|failed_at| &obs.last_ingested_at > failed_at)
            });
        if has_clean_completion
            && let Some(circuit) = state.planning_mut().provider_circuits.get_mut(&pool)
        {
            circuit.record_success();
        }
    }

    prune_clean_circuits(state);
    Ok(())
}

fn probe_succeeded(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    work_id: &str,
    probe_started: Option<&Timestamp>,
) -> bool {
    let herdr_done = matching_herdr_agent(state, herdr, work_id)
        .is_some_and(|agent| agent.status() == AgentStatus::Done);
    if herdr_done {
        return true;
    }
    let corroborated_stop = state
        .planning()
        .session_events
        .sessions
        .values()
        .any(|obs| {
            obs.work_id.as_deref() == Some(work_id)
                && obs.last_kind == SessionEventKind::Stop
                && obs.reconciliation == ReconciliationStatus::Corroborated
                && probe_started.is_none_or(|started| &obs.last_ingested_at >= started)
        });
    if corroborated_stop {
        return true;
    }
    state.history().iter().any(|decision| {
        decision.status() == DecisionStatus::Handled
            && probe_started.is_none_or(|started| decision.updated_at() >= started)
            && state
                .planning()
                .executions
                .get(work_id)
                .is_some_and(|execution| execution.decision_id == decision.id().as_str())
    })
}

fn session_had_infra_failure(
    state: &MachineState,
    work_id: &str,
    since: Option<&Timestamp>,
) -> bool {
    let terminal_id = state
        .planning()
        .executions
        .get(work_id)
        .map(|execution| execution.terminal_id.as_str());
    state
        .planning()
        .session_events
        .recent_events
        .iter()
        .any(|event| {
            let matches_work = terminal_id.is_some_and(|tid| {
                event
                    .terminal_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == tid)
            }) || state
                .planning()
                .session_events
                .sessions
                .get(&event.session)
                .is_some_and(|obs| obs.work_id.as_deref() == Some(work_id));
            matches_work
                && is_provider_infrastructure_failure(event.kind, event.error_class)
                && since.is_none_or(|started| &event.ingested_at >= started)
        })
}

fn matching_herdr_agent<'a>(
    state: &MachineState,
    herdr: &'a HerdrSnapshot,
    work_id: &str,
) -> Option<&'a agent_supervisor_process::herdr::AgentSnapshot> {
    if let Some(execution) = state.planning().executions.get(work_id)
        && let Some(agent) = herdr
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == execution.terminal_id)
    {
        return Some(agent);
    }
    herdr
        .agents()
        .iter()
        .find(|agent| agent.issue_key().is_some_and(|key| key.as_str() == work_id))
}

fn has_live_herdr_agent(state: &MachineState, herdr: &HerdrSnapshot, work_id: &str) -> bool {
    matching_herdr_agent(state, herdr, work_id).is_some()
}

pub(super) fn execution_pool(
    execution: &agent_supervisor_store::planning::Execution,
    agent_kind: Option<&NonEmptyText>,
) -> Option<String> {
    execution
        .profile
        .as_ref()
        .map(|profile| profile.definition.provider_pool.clone())
        .or_else(|| infer_pool_from_agent_kind(agent_kind.map(NonEmptyText::as_str)))
}

fn prune_clean_circuits(state: &mut MachineState) {
    state
        .planning_mut()
        .provider_circuits
        .retain(|_, circuit| !circuit.is_clean());
}
