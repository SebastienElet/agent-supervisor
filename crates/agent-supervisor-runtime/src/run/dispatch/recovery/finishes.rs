use std::num::NonZeroU32;

use agent_supervisor_domain::{
    DegradedScopes, HerdrRuntime, NonEmptyText, Timestamp, elapsed_seconds,
};
use agent_supervisor_process::herdr::DispatchSnapshot;
use agent_supervisor_store::{
    planning::{CompletionConfirmation, Execution},
    store::{DecisionId, MachineState},
};

use super::super::{
    error,
    finish_alerts::{
        NEWER_TURN_REASON, RESUMED_WORKING_REASON, alert_finished_without_pr,
        retire_finished_without_pr_alerts,
    },
    herdr, is_delivered_direct_review,
};
use crate::run::RunError;

pub(super) fn observe_finishes(
    snapshot: &DispatchSnapshot,
    state: &mut MachineState,
    now: &Timestamp,
    confirm_secs: NonZeroU32,
    runtime_filter: Option<HerdrRuntime>,
) -> Result<(), RunError> {
    let executions = state.planning().executions.clone();
    for (work, execution) in executions {
        if !execution.verified || runtime_filter.is_some_and(|only| execution.runtime != only) {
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
            clear_observation(state, &work);
            continue;
        }
        let Some(observed_seq) = session.completion_seq.filter(|seq| {
            ["done", "idle"].contains(&session.status.as_str())
                && Some(*seq) > execution.before_completion
        }) else {
            clear_observation(state, &work);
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

fn clear_observation(state: &mut MachineState, work: &str) {
    if let Some(current) = state.planning_mut().executions.get_mut(work) {
        current.clear_completion_observation();
    }
}

fn complete_confirmed_execution(
    state: &mut MachineState,
    work: &str,
    execution: &Execution,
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
        .is_some_and(is_delivered_direct_review)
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
    if !execution.is_completion_confirmed() {
        absorb_current_ticket_revision(state, work, execution, &id, now)?;
    }
    if execution.expects_pr && has_confirmed_missing_pr(state, work) {
        let Some(decision) = state.find_decision(&id).cloned() else {
            return Err(error("execution has no decision"));
        };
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

fn absorb_current_ticket_revision(
    state: &mut MachineState,
    work: &str,
    execution: &Execution,
    decision_id: &DecisionId,
    now: &Timestamp,
) -> Result<(), RunError> {
    if work.starts_with("pr:")
        || state
            .find_decision(decision_id)
            .is_some_and(|d| d.kind().as_str() == crate::run::KIND_POST_MERGE_VALIDATION)
    {
        return Ok(());
    }
    let Some(event) = state
        .adapters()
        .values()
        .flat_map(agent_supervisor_domain::AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work)
        .map(agent_supervisor_domain::Ticket::event_id)
    else {
        return Ok(());
    };
    let record = state
        .planning_mut()
        .session_cleanups
        .entry(execution.terminal_id.clone())
        .or_insert_with(|| {
            agent_supervisor_store::cleanup::SessionCleanup::new(work.to_owned(), None)
        });
    if !record.closed && record.work_id == work {
        record.delivered_event = Some(event.clone());
    }
    let _ = crate::run::retire_absorbed_ticket_decisions(state, &event, now)?;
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

pub(in crate::run) fn has_confirmed_missing_pr(state: &MachineState, work: &str) -> bool {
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
