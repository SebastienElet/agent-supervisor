mod submissions;
pub(super) use submissions::{has_unverified_submission, record_submission, verify_submission};

use std::collections::BTreeSet;

use agent_supervisor_domain::{AdapterResult, DegradedScopes, NonEmptyText, Timestamp};
use agent_supervisor_process::herdr::{DispatchSnapshot, HerdrControlPort, HerdrSnapshot};
use agent_supervisor_store::{
    derive_decision_id,
    planning::ReservationDelivery,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
        RunLock,
    },
};

use super::{
    error, herdr,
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
        let decision = DecisionRecord::new_pending(
            id,
            kind,
            events,
            NonEmptyText::parse(message).map_err(RunError::Validation)?,
            now.clone(),
        )
        .map_err(RunError::Store)?;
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
) -> Result<(), RunError> {
    if state.planning().executions.is_empty() && state.planning().reservations.is_empty() {
        return Ok(());
    }
    let snapshot = herdr.snapshot().map_err(error)?;
    prune(state, now, |terminal| {
        herdr::session(&snapshot, terminal).is_some()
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
    observe_finishes(&snapshot, state, now)?;
    prune(state, now, |terminal| {
        herdr::session(&snapshot, terminal).is_some()
    })?;
    lock.save_state(state).map_err(RunError::Store)
}

fn observe_finishes(
    snapshot: &DispatchSnapshot,
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<(), RunError> {
    let executions = state.planning().executions.clone();
    for (work, execution) in executions {
        if !execution.verified {
            continue;
        }
        let Some(session) = herdr::session(snapshot, &execution.terminal_id) else {
            continue;
        };
        if !matches!(session.status.as_str(), "done" | "idle")
            || session.completion_seq <= execution.before_completion
        {
            continue;
        }
        state
            .planning_mut()
            .step_results
            .entry(work.clone())
            .or_default()
            .insert(
                format!("steps.{}.{}.result", execution.workflow, execution.step),
                "completed".to_owned(),
            );
        if let Some(pool) = execution
            .profile
            .as_ref()
            .map(|profile| profile.definition.provider_pool.clone())
            .or_else(|| {
                crate::run::provider_circuits::infer_pool_from_agent_kind(session.agent.as_deref())
            })
        {
            crate::run::provider_circuits::record_completed_execution(state, &pool, &work);
        }
        let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
        if state.active_decision(&id).is_some() {
            state
                .mark_direct_decision_completed(
                    &id,
                    now.clone(),
                    NonEmptyText::parse("Workflow step completed").map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        }
        if execution.expects_pr && has_confirmed_missing_pr(state, &work) {
            let id = DecisionId::parse(&execution.decision_id).map_err(RunError::Store)?;
            let decision = state
                .find_decision(&id)
                .cloned()
                .ok_or_else(|| error("execution has no decision"))?;
            alert(
                state,
                &[decision],
                "finished_without_pr",
                "Agent finished without the expected pull request; human intervention required",
                now,
            )?;
        }
    }
    Ok(())
}

pub fn has_confirmed_missing_pr(state: &MachineState, work: &str) -> bool {
    state.adapters().values().any(|adapter| {
        let degraded = DegradedScopes::from_adapter_result(adapter);
        adapter.tickets().iter().any(|ticket| {
            ticket.key().as_str() == work
                && !degraded.covers_ticket_pull_requests(ticket)
                && matches!(ticket.state().as_str(), "open" | "todo" | "in_progress")
                && !ticket.has_open_pull_request()
                && ticket.scheduling().linked_pull_requests.is_empty()
        })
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
            .any(|agent| agent.terminal_id().as_str() == terminal)
    })
}

pub(super) fn prune(
    state: &mut MachineState,
    now: &Timestamp,
    terminal_exists: impl Fn(&str) -> bool,
) -> Result<Vec<DecisionId>, RunError> {
    let dead: Vec<_> = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| !execution.submitted || !terminal_exists(&execution.terminal_id))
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
            && (origin.status() != DecisionStatus::Pending || execution.submitted)
        {
            retired.push(origin.id().clone());
        }
    }
    reconcile_legacy_reservations(state, now, &dead_works, &mut retired)?;
    for decision in state.decisions().iter().filter(|decision| {
        matches!(
            decision.kind().as_str(),
            START_UNVERIFIED_KIND | "finished_without_pr"
        )
    }) {
        let live = state.planning().executions.iter().any(|(work, execution)| {
            match decision.kind().as_str() {
                START_UNVERIFIED_KIND => {
                    !execution.verified
                        && matches_start_unverified_alert(state, work, execution, decision)
                }
                "finished_without_pr" => {
                    DecisionId::parse(&execution.decision_id)
                        .ok()
                        .and_then(|id| state.find_decision(&id))
                        .is_some_and(|origin| origin.event_ids() == decision.event_ids())
                        && execution.verified
                        && state
                            .adapters()
                            .values()
                            .flat_map(AdapterResult::tickets)
                            .all(|ticket| {
                                ticket.key().as_str() != work
                                    || matches!(
                                        ticket.state().as_str(),
                                        "open" | "todo" | "in_progress"
                                    ) && !ticket.has_open_pull_request()
                                        && ticket.scheduling().linked_pull_requests.is_empty()
                            })
                }
                _ => false,
            }
        });
        if !live {
            retired.push(decision.id().clone());
        }
    }
    for id in &retired {
        state
            .mark_decision_obsolete(
                id,
                now.clone(),
                NonEmptyText::parse("Workflow session is no longer active")
                    .map_err(RunError::Validation)?,
            )
            .map_err(RunError::Store)?;
    }
    Ok(retired)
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

pub(super) fn record_human_steps(
    config: &super::DispatchConfig,
    lock: &RunLock,
    state: &mut MachineState,
    planned: &crate::plan::Plan,
    justified_pending: &[DecisionRecord],
    policy: &crate::plan::PlanPolicy,
    now: &Timestamp,
) -> Result<(), RunError> {
    let human_items: Vec<_> = planned
        .items
        .iter()
        .filter(|item| item.reason == agent_supervisor_planning::Reason::WorkflowHuman)
        .collect();
    if human_items.is_empty() {
        return Ok(());
    }
    let loaded = agent_supervisor_config::WorkflowConfig::load(&config.config_dir)
        .map_err(|failure| error(failure.to_string()))?;
    let mut changed = false;
    for item in human_items {
        let Some(decision) = justified_pending
            .iter()
            .find(|decision| decision.id().as_str() == item.candidate.id)
        else {
            continue;
        };
        let Some(repo) = item.candidate.repository.as_ref() else {
            continue;
        };
        if policy
            .repositories
            .get(repo)
            .is_none_or(|rule| rule.policy == agent_supervisor_planning::RepositoryPolicy::Observe)
        {
            continue;
        }
        if !super::workflow::human_step_ready(&loaded, config, &item.candidate, decision, state)? {
            continue;
        }
        let before = state.decisions().len();
        alert(
            state,
            std::slice::from_ref(decision),
            "workflow_human",
            "Workflow requires human intervention",
            now,
        )?;
        changed |= state.decisions().len() != before;
    }
    if changed {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(())
}

pub(super) fn silence_waits(
    config: &super::DispatchConfig,
    state: &mut MachineState,
    now: &Timestamp,
) -> Result<(), RunError> {
    let pending: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending && decision.kind().as_str() == "ci_passed"
        })
        .cloned()
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let loaded = agent_supervisor_config::WorkflowConfig::load(&config.config_dir)
        .map_err(|failure| error(failure.to_string()))?;
    for decision in pending {
        let Some(pr) = decision.event_ids().iter().find_map(|event| {
            if let agent_supervisor_domain::EventId::CiRun { pr, .. } = event {
                Some(pr)
            } else {
                None
            }
        }) else {
            continue;
        };
        let resolved = loaded
            .resolve(
                &config.context,
                agent_supervisor_config::WorkflowForge::Github,
                pr.repository().as_str(),
                config.bot.as_deref(),
            )
            .map_err(|failure| error(failure.to_string()))?;
        let work = super::super::planning::pr_work_id(&pr.to_string(), state);
        let previous = state.planning().executions.get(&work);
        let waits = super::workflow::matching_step(&resolved, previous, "ci_passed", true)
            .is_some_and(|(_, _, step)| {
                matches!(
                    step.action,
                    Some(
                        agent_supervisor_config::Action::Wait
                            | agent_supervisor_config::Action::Human
                    )
                )
            });
        if waits {
            state
                .mark_decision_obsolete(
                    decision.id(),
                    now.clone(),
                    NonEmptyText::parse("Green CI awaits human review")
                        .map_err(RunError::Validation)?,
                )
                .map_err(RunError::Store)?;
        }
    }
    Ok(())
}
