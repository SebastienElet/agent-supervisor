use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_store::store::{DecisionRecord, DecisionStatus, MachineState, RunLock};

use super::alert;
use crate::run::{RunError, dispatch::error};

pub(in crate::run::dispatch) fn record_human_steps(
    config: &crate::run::dispatch::DispatchConfig,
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
    let loaded = config.load_config()?;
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
        if !crate::run::dispatch::workflow::human_step_ready(
            &loaded,
            config,
            &item.candidate,
            decision,
            state,
        )? {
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

pub(in crate::run::dispatch) fn silence_waits(
    config: &crate::run::dispatch::DispatchConfig,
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
    let loaded = config.load_config()?;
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
        if pr.forge() != agent_supervisor_domain::Forge::Github {
            continue;
        }
        let Some(entry) = config.entry(pr.repository()) else {
            continue;
        };
        if agent_supervisor_config::WorkflowForge::try_from(pr.forge()).ok() != Some(entry.forge) {
            continue;
        }
        let resolved = loaded
            .resolve(
                &entry.context,
                entry.forge,
                pr.repository().as_str(),
                entry.bot.as_deref(),
            )
            .map_err(|failure| error(failure.to_string()))?;
        let work = crate::run::planning::pr_work_id(&pr.to_string(), state);
        let previous = state.planning().executions.get(&work);
        let waits =
            crate::run::dispatch::workflow::matching_step(&resolved, previous, "ci_passed", true)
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
