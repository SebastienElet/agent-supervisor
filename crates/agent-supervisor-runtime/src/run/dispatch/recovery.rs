mod steps;
mod submissions;
pub(super) use steps::{record_human_steps, silence_waits};
pub(super) use submissions::{
    has_unverified_submission, record_submission, stamp_launch_origin_context, verify_submission,
};

use std::{collections::BTreeSet, num::NonZeroU32};

use agent_supervisor_domain::{
    AdapterResult, AgentStatus, DegradedScopes, NonEmptyText, Timestamp, elapsed_seconds,
};
use agent_supervisor_process::herdr::{
    AgentSnapshot, DispatchSnapshot, HerdrControlPort, HerdrSnapshot,
};
use agent_supervisor_store::{
    derive_decision_id,
    planning::{CompletionConfirmation, ReservationDelivery},
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
        RunLock,
    },
};

use super::{
    error,
    finish_alerts::{
        FINISHED_WITHOUT_PR_KIND, NEWER_TURN_REASON, RESUMED_WORKING_REASON,
        SESSION_INACTIVE_REASON, alert_finished_without_pr, matches_finished_without_pr_alert,
        retire_finished_without_pr_alerts,
    },
    herdr,
    start_alerts::{
        START_UNVERIFIED_KIND, alert_unverified_start, matches_start_unverified_alert,
        retire_unverified_start_alerts,
    },
};
use crate::run::RunError;

pub(super) fn alert(
    state: &mut MachineState,
    decisions: &[DecisionRecord],
    kind: &str,
    message: &str,
    now: &Timestamp,
) -> Result<(), RunError> {
    let events = decisions
        .iter()
        .flat_map(|decision| decision.event_ids().iter().cloned())
        .collect::<Vec<_>>();
    let kind = DecisionKind::parse(kind).map_err(RunError::Store)?;
    let id = derive_decision_id(&kind, &events).map_err(RunError::Store)?;
    if state.find_decision(&id).is_none() {
        let mut decision = DecisionRecord::new_pending(
            id,
            kind,
            events,
            NonEmptyText::parse(message).map_err(RunError::Validation)?,
            now.clone(),
        )
        .map_err(RunError::Store)?;
        let contexts: BTreeSet<_> = decisions
            .iter()
            .filter_map(DecisionRecord::origin_context)
            .cloned()
            .collect();
        if !decisions.is_empty()
            && decisions
                .iter()
                .all(|decision| decision.origin_context().is_some())
            && contexts.len() == 1
            && let Some(origin_context) = contexts.into_iter().next()
        {
            decision
                .set_origin_context(origin_context)
                .map_err(RunError::Store)?;
        }
        state
            .insert_pending_decision(decision)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

pub(super) fn recover(
    herdr: &dyn HerdrControlPort,
    lock: &RunLock,
    state: &mut MachineState,
    now: &Timestamp,
    confirm_secs: NonZeroU32,
) -> Result<(), RunError> {
    if state.planning().executions.is_empty() && state.planning().reservations.is_empty() {
        return Ok(());
    }
    let snapshot = herdr.snapshot().map_err(error)?;
    prune(state, now, |terminal| {
        herdr::session_status(&snapshot, terminal)
    })?;
    let incomplete = state.planning().executions.clone();
    for (key, execution) in incomplete {
        if execution.verified {
            continue;
        }
        let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
        if herdr::session(&snapshot, &execution.terminal_id)
            .is_some_and(|session| session.started(&execution))
        {
            if state
                .active_decision(&id)
                .is_some_and(|decision| decision.status() == DecisionStatus::Pending)
            {
                state
                    .mark_decision_sent_via(&id, now.clone(), DeliveryChannel::Direct)
                    .map_err(RunError::Store)?;
            } else if state.active_decision(&id).is_some() {
                state
                    .verify_direct_submission(&id)
                    .map_err(RunError::Store)?;
            }
            if let Some(execution) = state.planning_mut().executions.get_mut(&key) {
                execution.verified = true;
            }
            retire_unverified_start_alerts(state, &key, &execution, now)?;
        } else if let Some(decision) = state.find_decision(&id).cloned() {
            alert_unverified_start(state, &key, &execution, &decision, now)?;
        }
    }
    observe_finishes(&snapshot, state, now, confirm_secs)?;
    prune(state, now, |terminal| {
        herdr::session_status(&snapshot, terminal)
    })?;
    lock.save_state(state).map_err(RunError::Store)
}

fn observe_finishes(
    snapshot: &DispatchSnapshot,
    state: &mut MachineState,
    now: &Timestamp,
    confirm_secs: NonZeroU32,
) -> Result<(), RunError> {
    let executions = state.planning().executions.clone();
    for (work, execution) in executions {
        if !execution.verified {
            continue;
        }
        let Some(session) = herdr::session(snapshot, &execution.terminal_id) else {
            continue;
        };
        if session.status == "working" {
            retire_finished_without_pr_alerts(
                state,
                &work,
                &execution,
                now,
                RESUMED_WORKING_REASON,
            )?;
            if let Some(current) = state.planning_mut().executions.get_mut(&work) {
                current.clear_completion_observation();
            }
            continue;
        }
        if !matches!(session.status.as_str(), "done" | "idle")
            || session.completion_seq <= execution.before_completion
        {
            if let Some(current) = state.planning_mut().executions.get_mut(&work) {
                current.clear_completion_observation();
            }
            continue;
        }
        let Some(observed_seq) = session.completion_seq else {
            if let Some(current) = state.planning_mut().executions.get_mut(&work) {
                current.clear_completion_observation();
            }
            continue;
        };
        let same_episode = execution
            .completion
            .as_ref()
            .is_some_and(|completion| completion.completion_seq == observed_seq);
        if !same_episode {
            if execution.completion.is_some() {
                retire_finished_without_pr_alerts(
                    state,
                    &work,
                    &execution,
                    now,
                    NEWER_TURN_REASON,
                )?;
            }
            if let Some(current) = state.planning_mut().executions.get_mut(&work) {
                current.completion = Some(CompletionConfirmation {
                    observed_at: now.clone(),
                    completion_seq: observed_seq,
                    confirmed: false,
                });
            }
            continue;
        }
        let confirmed = execution.completion.as_ref().is_some_and(|completion| {
            completion.confirmed
                || elapsed_seconds(&completion.observed_at, now)
                    .is_some_and(|secs| secs >= u64::from(confirm_secs.get()))
        });
        if !confirmed {
            continue;
        }
        complete_confirmed_execution(state, &work, &execution, session.agent.as_deref(), now)?;
    }
    Ok(())
}

fn complete_confirmed_execution(
    state: &mut MachineState,
    work: &str,
    execution: &agent_supervisor_store::planning::Execution,
    agent_kind: Option<&str>,
    now: &Timestamp,
) -> Result<(), RunError> {
    if let Some(completion) = state
        .planning_mut()
        .executions
        .get_mut(work)
        .and_then(|current| current.completion.as_mut())
    {
        completion.confirmed = true;
    }
    if let Some(pool) = execution
        .profile
        .as_ref()
        .map(|profile| profile.definition.provider_pool.clone())
        .or_else(|| crate::run::provider_circuits::infer_pool_from_agent_kind(agent_kind))
    {
        crate::run::provider_circuits::record_completed_execution(state, &pool, work);
    }
    let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
    if state
        .find_decision(&id)
        .is_some_and(super::is_delivered_direct_review)
    {
        return Ok(());
    }
    state
        .planning_mut()
        .step_results
        .entry(work.to_owned())
        .or_default()
        .insert(
            format!("steps.{}.{}.result", execution.workflow, execution.step),
            "completed".to_owned(),
        );
    if state.active_decision(&id).is_some() {
        state
            .mark_direct_decision_completed(
                &id,
                now.clone(),
                NonEmptyText::parse("Workflow step completed").map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
    }
    if execution.expects_pr && has_confirmed_missing_pr(state, work) {
        let decision = state
            .find_decision(&id)
            .cloned()
            .ok_or_else(|| error("execution has no decision"))?;
        let current = state
            .planning()
            .executions
            .get(work)
            .cloned()
            .unwrap_or_else(|| execution.clone());
        alert_finished_without_pr(state, work, &current, &decision, now)?;
    }
    Ok(())
}

pub fn has_confirmed_missing_pr(state: &MachineState, work: &str) -> bool {
    !crate::run::pr_links::work_is_published(state, work, &crate::plan::PlanPolicy::default())
        && state.adapters().values().any(|adapter| {
            let degraded = DegradedScopes::from_adapter_result(adapter);
            adapter.tickets().iter().any(|ticket| {
                ticket.key().as_str() == work
                    && !degraded.covers_ticket_pull_requests(ticket)
                    && ticket.state().is_open_for_work()
                    && !ticket.has_open_pull_request()
                    && !ticket.forge_pull_requests_unavailable()
                    && ticket.scheduling().unresolved_pull_requests.is_empty()
                    && ticket.scheduling().linked_pull_requests.is_empty()
            })
        })
}

pub(super) fn prune_dispatch_snapshot(
    state: &mut MachineState,
    snapshot: &DispatchSnapshot,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    prune(state, now, |terminal| {
        herdr::session_status(snapshot, terminal)
    })
}

pub(in crate::run) fn prune_bindings(
    state: &mut MachineState,
    snapshot: &HerdrSnapshot,
    now: &Timestamp,
) -> Result<Vec<DecisionId>, RunError> {
    prune(state, now, |terminal| {
        snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == terminal && agent.agent().is_some())
            .map(AgentSnapshot::status)
    })
}

pub(super) fn prune(
    state: &mut MachineState,
    now: &Timestamp,
    session_status: impl Fn(&str) -> Option<AgentStatus>,
) -> Result<Vec<DecisionId>, RunError> {
    let dead: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            !execution.submitted || session_status(&execution.terminal_id).is_none()
        })
        .map(|(work, execution)| (work.clone(), execution.clone()))
        .collect();
    let mut dead_works = BTreeSet::new();
    let mut retired = Vec::new();
    for (work, execution) in dead {
        dead_works.insert(work.clone());
        state.planning_mut().executions.remove(&work);
        if let Some(origin) = state
            .decisions()
            .iter()
            .find(|decision| decision.id().as_str() == execution.decision_id)
            && !super::is_delivered_direct_review(origin)
            && origin.status() != DecisionStatus::AwaitingHuman
            && (origin.status() != DecisionStatus::Pending || execution.submitted)
        {
            retired.push((origin.id().clone(), SESSION_INACTIVE_REASON));
        }
    }
    let mut legacy_retired = Vec::new();
    reconcile_legacy_reservations(state, now, &dead_works, &mut legacy_retired)?;
    for id in legacy_retired {
        retired.push((id, SESSION_INACTIVE_REASON));
    }
    let resumed: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| {
            execution.verified
                && session_status(&execution.terminal_id) == Some(AgentStatus::Working)
        })
        .map(|(work, execution)| (work.clone(), execution.clone()))
        .collect();
    let mut retired_ids = Vec::new();
    for (work, execution) in resumed {
        retired_ids.extend(retire_finished_without_pr_alerts(
            state,
            &work,
            &execution,
            now,
            RESUMED_WORKING_REASON,
        )?);
        if let Some(current) = state.planning_mut().executions.get_mut(&work) {
            current.clear_completion_observation();
        }
    }
    for decision in state.decisions().iter().filter(|decision| {
        matches!(
            decision.kind().as_str(),
            START_UNVERIFIED_KIND | FINISHED_WITHOUT_PR_KIND
        )
    }) {
        let live = state.planning().executions.iter().any(|(work, execution)| {
            match decision.kind().as_str() {
                START_UNVERIFIED_KIND => {
                    !execution.verified
                        && matches_start_unverified_alert(state, work, execution, decision)
                }
                FINISHED_WITHOUT_PR_KIND => {
                    matches_finished_without_pr_alert(state, work, execution, decision)
                        && execution.verified
                        && session_status(&execution.terminal_id) != Some(AgentStatus::Working)
                        && state
                            .adapters()
                            .values()
                            .flat_map(AdapterResult::tickets)
                            .all(|ticket| {
                                ticket.key().as_str() != work
                                    || ticket.state().is_open_for_work()
                                        && !ticket.has_open_pull_request()
                                        && ticket.scheduling().linked_pull_requests.is_empty()
                            })
                }
                _ => false,
            }
        });
        if !live && !super::finish_alerts::holds_operator_question(decision) {
            retired.push((decision.id().clone(), SESSION_INACTIVE_REASON));
        }
    }
    for (id, reason) in retired {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(
                    &id,
                    now.clone(),
                    NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
            retired_ids.push(id);
        }
    }
    Ok(retired_ids)
}

fn reconcile_legacy_reservations(
    state: &mut MachineState,
    now: &Timestamp,
    dead_works: &BTreeSet<String>,
    retired: &mut Vec<DecisionId>,
) -> Result<(), RunError> {
    let legacy = std::mem::take(&mut state.planning_mut().reservations);
    for reservation in legacy.values() {
        if state
            .planning()
            .executions
            .contains_key(&reservation.work_id)
            || dead_works.contains(&reservation.work_id)
        {
            continue;
        }
        let Ok(id) = DecisionId::parse(&reservation.candidate_id) else {
            continue;
        };
        if reservation.delivery == ReservationDelivery::Starting {
            if state.active_decision(&id).is_some_and(|decision| {
                matches!(
                    decision.status(),
                    DecisionStatus::Pending | DecisionStatus::Sent
                )
            }) {
                state
                    .await_decision_human(
                        &id,
                        now.clone(),
                        NonEmptyText::parse(
                            "Unresolved starting reservation; previous delivery result is uncertain; inspect existing session or pull request before relaunch",
                        )
                        .map_err(RunError::Validation)?,
                    )
                    .map_err(RunError::Store)?;
                state.planning_mut().retry_after.remove(id.as_str());
            }
            continue;
        }
        if reservation.active
            && state
                .active_decision(&id)
                .is_some_and(|decision| decision.status() != DecisionStatus::Pending)
            && !retired.contains(&id)
        {
            retired.push(id);
        }
    }
    Ok(())
}

pub(super) fn verify_session_profile(
    state: &MachineState,
    candidate: &agent_supervisor_planning::Candidate,
    existing: Option<&super::Session>,
    profile: Option<&agent_supervisor_config::ResolvedProfile>,
) -> Result<(), RunError> {
    let Some(session) = existing.filter(|session| session.agent.is_some()) else {
        return Ok(());
    };
    let previous = state.planning().executions.get(&candidate.work_id);
    let original = previous.filter(|execution| execution.terminal_id == session.terminal_id);
    if (profile.is_some()
        || previous.is_some_and(|execution| execution.profile.is_some())
        || state.planning().profiled_work.contains(&candidate.work_id))
        && original.is_none_or(|execution| execution.profile.as_ref() != profile)
    {
        return Err(super::error(
            "existing session profile is incompatible or unverified; human review required",
        ));
    }
    Ok(())
}
