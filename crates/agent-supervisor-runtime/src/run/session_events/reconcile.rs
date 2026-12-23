use std::{collections::BTreeMap, num::NonZeroU32};

use agent_supervisor_domain::{
    AdapterResult, AgentStatus, HerdrId, SessionEventKind, SessionEventRecord, Timestamp,
};
use agent_supervisor_process::herdr::{AgentSnapshot, HerdrSnapshot};
use agent_supervisor_store::{
    planning::Execution,
    session_events::{ReconciliationStatus, SessionObservation, StoredSessionEvent},
    store::MachineState,
};

use crate::plan::PlanPolicy;

use super::{RunError, SessionEventsPassReport};
use crate::run::provider_circuits;

struct SessionMatch<'a> {
    agent: Option<&'a AgentSnapshot>,
    terminal_id: Option<HerdrId>,
    execution: Option<(&'a str, &'a Execution)>,
    active_attempt: Option<NonZeroU32>,
}

pub(super) fn reconcile_record(
    state: &mut MachineState,
    herdr: &HerdrSnapshot,
    record: &SessionEventRecord,
    now: &Timestamp,
    policy: &PlanPolicy,
    pre_prune_pools: &BTreeMap<String, (String, String)>,
    report: &mut SessionEventsPassReport,
) -> Result<(), RunError> {
    if reject_duplicate_or_watermark(state, record, report) {
        return Ok(());
    }
    let active_attempt = resolve_session_match(state, herdr, record).active_attempt;
    if reject_stale_or_late(state, record, active_attempt, report) {
        return Ok(());
    }
    let matched = resolve_session_match(state, herdr, record);

    let herdr_status = matched.agent.map(AgentSnapshot::status);
    let (work_id, provider_pool) = resolve_work_and_pool(state, record, &matched, pre_prune_pools);
    let expects_pr = matched
        .execution
        .is_some_and(|(_, execution)| execution.expects_pr);
    let authoritative_pr_present = matched
        .execution
        .filter(|(_, execution)| execution.expects_pr)
        .and_then(|(work, _)| forge_pr_present(state, work));
    let reconciliation = classify_reconciliation(
        record.kind(),
        herdr_status,
        expects_pr,
        authoritative_pr_present,
    );
    let stored = StoredSessionEvent {
        event_id: record.event_id().clone(),
        source: record.source(),
        session: record.session().clone(),
        terminal_id: matched.terminal_id.clone(),
        attempt: record.attempt(),
        timestamp: record.timestamp().clone(),
        ingested_at: now.clone(),
        kind: record.kind(),
        error_class: record.error_class(),
        reconciliation,
        herdr_status,
    };
    update_session_observation(
        state,
        record,
        matched.terminal_id,
        work_id,
        provider_pool.clone(),
        now,
        herdr_status,
        reconciliation,
        authoritative_pr_present,
    );
    let events = &mut state.planning_mut().session_events;
    events
        .seen_ids
        .insert(record.event_id().clone(), record.timestamp().clone());
    events.recent_events.push(stored.clone());
    events.counters.accepted = events.counters.accepted.saturating_add(1);
    report.ingested = report.ingested.saturating_add(1);
    report.reconciled.push(stored);
    provider_circuits::record_accepted_session_event(
        state,
        policy,
        now,
        provider_pool.as_deref(),
        record,
    )
}

fn reject_duplicate_or_watermark(
    state: &mut MachineState,
    record: &SessionEventRecord,
    report: &mut SessionEventsPassReport,
) -> bool {
    if state
        .planning()
        .session_events
        .seen_ids
        .contains_key(record.event_id())
    {
        report.duplicate = report.duplicate.saturating_add(1);
        state.planning_mut().session_events.counters.duplicate = state
            .planning()
            .session_events
            .counters
            .duplicate
            .saturating_add(1);
        return true;
    }
    if state
        .planning()
        .session_events
        .retention_watermark
        .as_ref()
        .is_some_and(|watermark| record.timestamp() <= watermark)
    {
        record_late(state, record, report);
        return true;
    }
    false
}

fn reject_stale_or_late(
    state: &mut MachineState,
    record: &SessionEventRecord,
    active_attempt: Option<NonZeroU32>,
    report: &mut SessionEventsPassReport,
) -> bool {
    if active_attempt.is_some_and(|current| record.attempt() < current) {
        report.stale_attempt = report.stale_attempt.saturating_add(1);
        let events = &mut state.planning_mut().session_events;
        events.counters.stale_attempt = events.counters.stale_attempt.saturating_add(1);
        events
            .seen_ids
            .insert(record.event_id().clone(), record.timestamp().clone());
        return true;
    }
    let is_out_of_order_late = state
        .planning()
        .session_events
        .sessions
        .get(record.session())
        .is_some_and(|obs| {
            obs.current_attempt == record.attempt() && record.timestamp() < &obs.last_event_at
        });
    if is_out_of_order_late {
        record_late(state, record, report);
        return true;
    }
    false
}

fn resolve_work_and_pool(
    state: &MachineState,
    record: &SessionEventRecord,
    matched: &SessionMatch<'_>,
    pre_prune_pools: &BTreeMap<String, (String, String)>,
) -> (Option<String>, Option<String>) {
    let pre_prune = matched
        .terminal_id
        .as_ref()
        .and_then(|tid| pre_prune_pools.get(tid.as_str()));
    let existing_obs = state
        .planning()
        .session_events
        .sessions
        .get(record.session());
    let work_id = matched
        .execution
        .map(|(work, _)| work.to_owned())
        .or_else(|| pre_prune.map(|(work, _)| work.clone()))
        .or_else(|| {
            matched
                .agent
                .and_then(AgentSnapshot::issue_key)
                .map(ToString::to_string)
        })
        .or_else(|| existing_obs.and_then(|obs| obs.work_id.clone()));
    let provider_pool = matched
        .execution
        .and_then(|(_, exec)| {
            provider_circuits::execution_pool(exec, matched.agent.and_then(AgentSnapshot::agent))
        })
        .or_else(|| pre_prune.map(|(_, pool)| pool.clone()))
        .or_else(|| existing_obs.and_then(|obs| obs.provider_pool.clone()))
        .or_else(|| {
            matched.agent.and_then(|agent| {
                provider_circuits::infer_pool_from_agent_kind(
                    agent
                        .agent()
                        .map(agent_supervisor_domain::NonEmptyText::as_str),
                )
            })
        });
    (work_id, provider_pool)
}

pub(super) fn refresh_existing_sessions(state: &mut MachineState, herdr: &HerdrSnapshot) {
    let updates: Vec<(
        agent_supervisor_domain::SessionId,
        Option<AgentStatus>,
        Option<bool>,
        ReconciliationStatus,
    )> = state
        .planning()
        .session_events
        .sessions
        .iter()
        .map(|(session_id, obs)| {
            let matched_agent = obs
                .terminal_id
                .as_ref()
                .and_then(|tid| herdr.agent_by_terminal(tid))
                .or_else(|| {
                    HerdrId::parse(session_id.as_str())
                        .ok()
                        .and_then(|tid| herdr.agent_by_terminal(&tid))
                });
            let herdr_status = matched_agent.map(AgentSnapshot::status);
            let linked = obs
                .terminal_id
                .as_ref()
                .and_then(|tid| find_execution_for_terminal(state, tid));
            let expects_pr = linked.is_some_and(|(_, execution)| execution.expects_pr);
            let pr_present = linked
                .filter(|(_, execution)| execution.expects_pr)
                .and_then(|(work, _)| forge_pr_present(state, work));
            let reconciliation =
                classify_reconciliation(obs.last_kind, herdr_status, expects_pr, pr_present);
            (session_id.clone(), herdr_status, pr_present, reconciliation)
        })
        .collect();

    for (session_id, herdr_status, pr_present, reconciliation) in updates {
        if let Some(obs) = state
            .planning_mut()
            .session_events
            .sessions
            .get_mut(&session_id)
        {
            obs.herdr_status = herdr_status;
            obs.authoritative_pr_present = pr_present;
            obs.reconciliation = reconciliation;
        }
    }
}

fn resolve_session_match<'a>(
    state: &'a MachineState,
    herdr: &'a HerdrSnapshot,
    record: &SessionEventRecord,
) -> SessionMatch<'a> {
    let existing = state
        .planning()
        .session_events
        .sessions
        .get(record.session());
    let prior_terminal = existing.and_then(|obs| obs.terminal_id.clone());
    let agent = match_herdr_agent(herdr, record, prior_terminal.as_ref());
    let terminal_id = record
        .terminal_id()
        .cloned()
        .or_else(|| agent.map(|matched| matched.terminal_id().clone()))
        .or(prior_terminal);
    let execution = terminal_id
        .as_ref()
        .and_then(|tid| find_execution_for_terminal(state, tid));
    let prior_attempt = existing.map(|obs| obs.current_attempt);
    let execution_attempt =
        execution.and_then(|(work_id, exec)| execution_attempt(state, work_id, exec));
    SessionMatch {
        agent,
        terminal_id,
        execution,
        active_attempt: max_attempt(prior_attempt, execution_attempt),
    }
}

fn record_late(
    state: &mut MachineState,
    record: &SessionEventRecord,
    report: &mut SessionEventsPassReport,
) {
    report.late = report.late.saturating_add(1);
    let events = &mut state.planning_mut().session_events;
    events.counters.late = events.counters.late.saturating_add(1);
    events
        .seen_ids
        .insert(record.event_id().clone(), record.timestamp().clone());
}

#[expect(
    clippy::too_many_arguments,
    reason = "session observation update consolidates normalized event and authoritative state"
)]
fn update_session_observation(
    state: &mut MachineState,
    record: &SessionEventRecord,
    terminal_id: Option<HerdrId>,
    work_id: Option<String>,
    provider_pool: Option<String>,
    now: &Timestamp,
    herdr_status: Option<AgentStatus>,
    reconciliation: ReconciliationStatus,
    authoritative_pr_present: Option<bool>,
) {
    let sessions = &mut state.planning_mut().session_events.sessions;
    match sessions.get_mut(record.session()) {
        Some(obs) if obs.current_attempt == record.attempt() => {
            if terminal_id.is_some() {
                obs.terminal_id = terminal_id;
            }
            if work_id.is_some() {
                obs.work_id = work_id;
            }
            if provider_pool.is_some() {
                obs.provider_pool = provider_pool;
            }
            obs.last_event_id = record.event_id().clone();
            obs.last_kind = record.kind();
            obs.last_error_class = record.error_class();
            obs.last_event_at = record.timestamp().clone();
            obs.last_ingested_at = now.clone();
            obs.herdr_status = herdr_status;
            obs.reconciliation = reconciliation;
            obs.authoritative_pr_present = authoritative_pr_present;
            apply_kind_counters(obs, record.kind());
        }
        _ => {
            let mut obs = SessionObservation {
                session: record.session().clone(),
                source: record.source(),
                terminal_id,
                work_id,
                provider_pool,
                current_attempt: record.attempt(),
                last_event_id: record.event_id().clone(),
                last_kind: record.kind(),
                last_error_class: record.error_class(),
                last_event_at: record.timestamp().clone(),
                last_ingested_at: now.clone(),
                herdr_status,
                reconciliation,
                stop_observed: false,
                permission_wait_observed: false,
                authoritative_pr_present,
                starts: 0,
                permission_waits: 0,
                tool_failures: 0,
                api_errors: 0,
                stops: 0,
            };
            apply_kind_counters(&mut obs, record.kind());
            sessions.insert(record.session().clone(), obs);
        }
    }
}

const fn apply_kind_counters(obs: &mut SessionObservation, kind: SessionEventKind) {
    match kind {
        SessionEventKind::Start => {
            obs.starts = obs.starts.saturating_add(1);
            obs.permission_wait_observed = false;
            obs.stop_observed = false;
        }
        SessionEventKind::PermissionWait => {
            obs.permission_waits = obs.permission_waits.saturating_add(1);
            obs.permission_wait_observed = true;
        }
        SessionEventKind::ToolFailure => {
            obs.tool_failures = obs.tool_failures.saturating_add(1);
        }
        SessionEventKind::ApiError => {
            obs.api_errors = obs.api_errors.saturating_add(1);
        }
        SessionEventKind::Stop => {
            obs.stops = obs.stops.saturating_add(1);
            obs.stop_observed = true;
            obs.permission_wait_observed = false;
        }
    }
}

fn match_herdr_agent<'a>(
    herdr: &'a HerdrSnapshot,
    record: &SessionEventRecord,
    prior_terminal: Option<&HerdrId>,
) -> Option<&'a AgentSnapshot> {
    if let Some(tid) = record.terminal_id() {
        return herdr.agent_by_terminal(tid);
    }
    if let Ok(session_as_tid) = HerdrId::parse(record.session().as_str())
        && let Some(agent) = herdr.agent_by_terminal(&session_as_tid)
    {
        return Some(agent);
    }
    prior_terminal.and_then(|tid| herdr.agent_by_terminal(tid))
}

fn find_execution_for_terminal<'a>(
    state: &'a MachineState,
    terminal_id: &HerdrId,
) -> Option<(&'a str, &'a Execution)> {
    state
        .planning()
        .executions
        .iter()
        .find(|(_, execution)| execution.terminal_id == terminal_id.as_str())
        .map(|(work, execution)| (work.as_str(), execution))
}

fn execution_attempt(
    state: &MachineState,
    work_id: &str,
    execution: &Execution,
) -> Option<NonZeroU32> {
    let key = format!("{work_id}:{}:{}", execution.workflow, execution.step);
    state
        .planning()
        .step_visits
        .get(&key)
        .copied()
        .and_then(NonZeroU32::new)
}

fn max_attempt(a: Option<NonZeroU32>, b: Option<NonZeroU32>) -> Option<NonZeroU32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn forge_pr_present(state: &MachineState, work_id: &str) -> Option<bool> {
    let ticket = state
        .adapters()
        .values()
        .filter(|adapter| adapter.partial_errors().is_empty())
        .flat_map(AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work_id)?;
    Some(ticket.has_open_pull_request() || !ticket.scheduling().linked_pull_requests.is_empty())
}

const fn classify_reconciliation(
    kind: SessionEventKind,
    herdr_status: Option<AgentStatus>,
    expects_pr: bool,
    authoritative_pr_present: Option<bool>,
) -> ReconciliationStatus {
    let Some(status) = herdr_status else {
        return ReconciliationStatus::UnmatchedSession;
    };
    match (kind, status) {
        (
            SessionEventKind::Start,
            AgentStatus::Working | AgentStatus::Idle | AgentStatus::Blocked,
        )
        | (SessionEventKind::PermissionWait, AgentStatus::Blocked) => {
            ReconciliationStatus::Corroborated
        }
        (SessionEventKind::Stop, AgentStatus::Done | AgentStatus::Idle) => {
            if expects_pr && !matches!(authoritative_pr_present, Some(true)) {
                ReconciliationStatus::AwaitingAuthoritativeConfirmation
            } else {
                ReconciliationStatus::Corroborated
            }
        }
        (
            SessionEventKind::Start
            | SessionEventKind::PermissionWait
            | SessionEventKind::ToolFailure
            | SessionEventKind::ApiError,
            AgentStatus::Done,
        ) => ReconciliationStatus::SupersededByAuthoritative,
        (
            SessionEventKind::PermissionWait,
            AgentStatus::Working | AgentStatus::Idle | AgentStatus::Unknown,
        )
        | (
            SessionEventKind::Stop,
            AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown,
        ) => ReconciliationStatus::AwaitingAuthoritativeConfirmation,
        (SessionEventKind::Start, AgentStatus::Unknown)
        | (
            SessionEventKind::ToolFailure | SessionEventKind::ApiError,
            AgentStatus::Idle | AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown,
        ) => ReconciliationStatus::Observed,
    }
}
