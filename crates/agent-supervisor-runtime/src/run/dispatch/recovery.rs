mod retained;
mod steps;
mod submissions;
use retained::{
    has_retained_cleanup_executions, observe_retained_finishes, prune_retained_cleanups,
};
pub(super) use steps::{record_human_steps, silence_waits};
pub(in crate::run) use submissions::is_dispatch_human_wait;
use submissions::reconcile_legacy_reservations;
pub(super) use submissions::{
    WORKTREE_COLLISION_PREFIX, has_unverified_submission, park_decision_for_human,
    park_incompatible_session_profile, record_submission, session_profile_compatible,
    stamp_launch_origin_context, verify_submission,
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
    planning::CompletionConfirmation,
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
    if state.planning().executions.is_empty()
        && state.planning().reservations.is_empty()
        && !has_retained_cleanup_executions(state)
    {
        return Ok(());
    }
    let before = serde_json::to_vec(state).ok();
    let reservations_before = state.planning().reservations.len();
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
    observe_retained_finishes(&snapshot, state, now, confirm_secs);
    prune(state, now, |terminal| {
        herdr::session_status(&snapshot, terminal)
    })?;
    if before.is_none()
        || state.planning().reservations.len() != reservations_before
        || serde_json::to_vec(state).ok() != before
    {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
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
    if has_unresolved_dependency(state, work) {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(
                    &id,
                    now.clone(),
                    NonEmptyText::parse("Waiting on unresolved blocking dependency")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        }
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

fn has_unresolved_dependency(state: &MachineState, work: &str) -> bool {
    state.adapters().values().any(|adapter| {
        adapter.tickets().iter().any(|ticket| {
            ticket.key().as_str() == work
                && ticket.scheduling().dependencies.iter().any(|dep| {
                    dep.resolution != agent_supervisor_domain::DependencyResolution::Completed
                })
        })
    })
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
                    && ticket.scheduling().dependencies.iter().all(|dep| {
                        dep.resolution == agent_supervisor_domain::DependencyResolution::Completed
                    })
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
    prune_retained_cleanups(state, &session_status);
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
    retire_decisions(state, now, retired, &mut retired_ids)?;
    Ok(retired_ids)
}

fn retire_decisions(
    state: &mut MachineState,
    now: &Timestamp,
    retired: Vec<(DecisionId, &str)>,
    retired_ids: &mut Vec<DecisionId>,
) -> Result<(), RunError> {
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
    Ok(())
}
