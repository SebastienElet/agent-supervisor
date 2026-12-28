use agent_supervisor_domain::{
    EventId, PACKAGE_VERSION, RepositoryId, Timestamp, current_build_id,
};
use agent_supervisor_planning::Reason;
use agent_supervisor_process::herdr::{ActiveWorktree, AgentStatus, HerdrSnapshot};
use agent_supervisor_store::{
    incidents::{Evidence, IncidentState, Observation, PublicationConfig, Wait},
    planning::Execution,
    store::{MachineState, RunLock},
};

use crate::{
    plan::{Plan, PlanPolicy},
    run::{BlockedScope, resolve_agent_repository},
};

struct ObservationContext<'a> {
    snapshot: &'a HerdrSnapshot,
    worktrees: &'a [ActiveWorktree],
    scope: &'a BlockedScope,
    plan: &'a Plan,
    harness_version: &'a str,
    harness_build_id: Option<&'a str>,
}

/// Collects incident observations from active agents, plans, and dispatch alerts.
///
/// # Errors
/// Returns an error if incident state updates fail validation.
pub fn collect(
    state: &mut MachineState,
    snapshot: &HerdrSnapshot,
    worktrees: &[ActiveWorktree],
    scope: &BlockedScope,
    now: &Timestamp,
    plan: &Plan,
) -> Result<(), String> {
    collect_with_build(
        state,
        &ObservationContext {
            snapshot,
            worktrees,
            scope,
            plan,
            harness_version: PACKAGE_VERSION,
            harness_build_id: current_build_id(),
        },
        now,
    )
}

fn collect_with_build(
    state: &mut MachineState,
    ctx: &ObservationContext<'_>,
    now: &Timestamp,
) -> Result<(), String> {
    let mut observations = agent_observations(state, ctx);
    observe_dispatch_alerts(state, ctx, &mut observations);
    let tasks: Vec<_> = ctx
        .plan
        .input
        .iter()
        .flat_map(|input| {
            input
                .snapshot
                .candidates
                .iter()
                .map(|candidate| candidate.work_id.clone())
                .chain(
                    input
                        .snapshot
                        .workload
                        .iter()
                        .map(|work| work.work_id.clone()),
                )
        })
        .chain(state.planning().executions.keys().cloned())
        .collect();
    for task in tasks {
        state.planning_mut().incidents.record_task_for_build(
            &task,
            ctx.harness_version,
            ctx.harness_build_id,
        );
    }
    let unresolved_tasks: std::collections::BTreeSet<String> = ctx
        .snapshot
        .agents()
        .iter()
        .filter(|agent| ctx.snapshot.is_workspace_unresolved(agent.workspace_id()))
        .flat_map(|agent| {
            let terminal = agent.terminal_id().as_str();
            let bound = state
                .planning()
                .executions
                .iter()
                .filter(move |(_, execution)| execution.terminal_id == terminal)
                .map(|(work, _)| work.clone());
            std::iter::once(format!("herdr:{terminal}")).chain(bound)
        })
        .collect();
    let incidents = &mut state.planning_mut().incidents;
    let absent: Vec<_> = incidents
        .active
        .iter()
        .filter(|(task, id)| {
            !unresolved_tasks.contains(task.as_str())
                && !observations.iter().any(|observation| {
                    observation.task == **task
                        && incidents.incidents.get(*id).is_none_or(|incident| {
                            !matches!(
                                incident.evidence,
                                Evidence::StartUnverified | Evidence::MissingPullRequest
                            ) || incident.evidence == observation.evidence
                        })
                })
        })
        .map(|(task, _)| task.clone())
        .collect();
    for task in absent {
        incidents.resolve(&task, now);
    }
    attach_fixes(incidents, &observations, now)
}

fn observe_dispatch_alerts(
    state: &MachineState,
    ctx: &ObservationContext<'_>,
    observations: &mut Vec<Observation>,
) {
    for decision in state.decisions() {
        let evidence = match decision.kind().as_str() {
            "dispatch_start_unverified" => Evidence::StartUnverified,
            "finished_without_pr" => Evidence::MissingPullRequest,
            _ => continue,
        };
        let execution = state
            .planning()
            .executions
            .iter()
            .find(|(work, execution)| {
                if evidence == Evidence::StartUnverified {
                    crate::run::dispatch::matches_start_unverified_alert(
                        state, work, execution, decision,
                    )
                } else {
                    crate::run::dispatch::matches_finished_without_pr_alert(
                        state, work, execution, decision,
                    )
                }
            });
        let Some((task, binding)) = execution else {
            continue;
        };
        let Some(agent) = ctx
            .snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == binding.terminal_id)
        else {
            continue;
        };
        if !ctx
            .scope
            .matches_herdr_agent(agent, ctx.worktrees, &state.planning().executions)
        {
            continue;
        }
        let observed = match evidence {
            Evidence::StartUnverified => binding.submitted && !binding.verified,
            Evidence::MissingPullRequest => {
                binding.verified
                    && binding.is_completion_confirmed()
                    && matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
                    && agent.completion_seq() > binding.before_completion
                    && binding.completion.as_ref().is_none_or(|completion| {
                        agent.completion_seq() == Some(completion.completion_seq)
                    })
                    && crate::run::dispatch::has_confirmed_missing_pr(state, task)
            }
            Evidence::Unknown
            | Evidence::FixBlocked
            | Evidence::InfrastructureUnavailable
            | Evidence::RegressionFailed => false,
        };
        if !observed {
            continue;
        }
        let worktree = ctx
            .worktrees
            .iter()
            .find(|entry| entry.workspace_id == *agent.workspace_id());
        let task = task.clone();
        observations.retain(|observation| observation.task != task);
        observations.push(Observation {
            source: task_repository(&task)
                .or_else(|| {
                    decision.event_ids().iter().find_map(|event| match event {
                        EventId::PullRequestHead { pr, .. }
                        | EventId::CiRun { pr, .. }
                        | EventId::Review { pr, .. }
                        | EventId::Comment { pr, .. }
                        | EventId::Task { pr, .. } => Some(pr.repository().clone()),
                        EventId::Ticket { .. }
                        | EventId::TicketComment { .. }
                        | EventId::Herdr { .. } => None,
                    })
                })
                .or_else(|| {
                    resolve_agent_repository(agent, worktree, &state.planning().executions)
                }),
            task: task.clone(),
            epoch: decision.id().to_string(),
            step: binding.step.clone(),
            harness_version: ctx.harness_version.to_owned(),
            harness_build_id: ctx.harness_build_id.map(str::to_owned),
            attempts: attempts(state, &task, Some(binding)),
            blocked: decision.status().is_active(),
            wait: None,
            evidence,
        });
    }
}

fn agent_observations(state: &MachineState, ctx: &ObservationContext<'_>) -> Vec<Observation> {
    let mut observations = Vec::new();
    for agent in ctx.snapshot.agents() {
        if agent.agent().is_none()
            || ctx.snapshot.is_workspace_unresolved(agent.workspace_id())
            || !ctx
                .scope
                .matches_herdr_agent(agent, ctx.worktrees, &state.planning().executions)
        {
            continue;
        }
        let worktree = ctx
            .worktrees
            .iter()
            .find(|entry| entry.workspace_id == *agent.workspace_id());
        let execution = state
            .planning()
            .executions
            .iter()
            .find(|(_, execution)| execution.terminal_id == agent.terminal_id().as_str());
        let task = execution.map_or_else(
            || {
                agent.issue_key().map_or_else(
                    || format!("herdr:{}", agent.terminal_id()),
                    ToString::to_string,
                )
            },
            |(work, _)| work.clone(),
        );
        let source = resolve_agent_repository(agent, worktree, &state.planning().executions)
            .or_else(|| task_repository(&task));
        let step =
            execution.map_or_else(|| "agent".into(), |(_, execution)| execution.step.clone());
        let attempts = attempts(state, &task, execution.map(|(_, execution)| execution));
        let fallback = state.decisions().iter().find(|decision| {
            decision.kind().as_str() == "declared_blocked" && decision.status().is_active()
                && decision.event_ids().iter().any(|event| matches!(event, EventId::Herdr { terminal_id, .. } if terminal_id == agent.terminal_id()))
        });
        let reported = agent.status() == AgentStatus::Blocked;
        let wait = if reported {
            None
        } else {
            normal_wait(
                ctx.plan,
                &task,
                fallback.map(|decision| decision.id().as_str()),
            )
        };
        observations.push(Observation {
            task,
            epoch: fallback.map_or_else(
                || agent.state_change_seq().to_string(),
                |decision| decision.id().to_string(),
            ),
            source,
            step,
            harness_version: ctx.harness_version.to_owned(),
            harness_build_id: ctx.harness_build_id.map(str::to_owned),
            attempts,
            blocked: reported || (agent.status() == AgentStatus::Working && fallback.is_some()),
            wait,
            evidence: Evidence::Unknown,
        });
    }
    observations
}

fn attach_fixes(
    incident_state: &mut IncidentState,
    observations: &[Observation],
    now: &Timestamp,
) -> Result<(), String> {
    for observation in observations {
        if let Some((id, _)) = incident_state.incidents.iter().find(|(_, incident)| {
            incident.parent.is_none()
                && incident
                    .receipt
                    .as_ref()
                    .zip(incident.target.as_ref())
                    .is_some_and(|(receipt, repo)| {
                        observation.task == format!("{repo}#{}", receipt.issue)
                    })
        }) {
            incident_state
                .fix_work
                .insert(observation.task.clone(), id.clone());
        }
    }
    incident_state.observe(observations, now)
}

fn task_repository(task: &str) -> Option<RepositoryId> {
    task.rsplit_once('#')
        .and_then(|(repo, _)| RepositoryId::parse(repo).ok())
}

/// Publishes qualified incidents while checkpointing durable intent state under `lock`.
///
/// # Errors
/// Returns an error on forge discovery, publication, or state save failure.
pub fn checkpoint(
    lock: &RunLock,
    state: &mut MachineState,
    config: &PublicationConfig,
    policy: &PlanPolicy,
    forge: &dyn super::IssueForge,
) -> Result<(), String> {
    let mut incidents = state.planning().incidents.clone();
    super::publish(&mut incidents, config, policy, forge, &mut |incidents| {
        state.planning_mut().incidents = incidents.clone();
        lock.save_state(state).map_err(|error| error.to_string())
    })
}

fn attempts(state: &MachineState, task: &str, execution: Option<&Execution>) -> u32 {
    execution
        .and_then(|execution| {
            state
                .planning()
                .step_visits
                .get(&format!("{task}:{}:{}", execution.workflow, execution.step))
        })
        .copied()
        .unwrap_or(1)
}

fn normal_wait(plan: &Plan, task: &str, decision: Option<&str>) -> Option<Wait> {
    if plan.input.as_ref().is_some_and(|input| {
        input
            .snapshot
            .quota_used_percent
            .is_none_or(|used| used >= 85.0)
    }) {
        return Some(Wait::Quota);
    }
    plan.items
        .iter()
        .filter(|item| {
            item.candidate.work_id == task || Some(item.candidate.id.as_str()) == decision
        })
        .find_map(|item| {
            if item.reason == Reason::WaitingForCi {
                Some(Wait::Ci)
            } else if matches!(
                item.reason,
                Reason::WaitDependency
                    | Reason::DependencyConfirmation
                    | Reason::RunningDependencyConflict
            ) {
                Some(Wait::Dependency)
            } else if item.reason == Reason::ReviewNotRequested {
                Some(Wait::Review)
            } else if matches!(item.reason, Reason::QuotaUnknown | Reason::QuotaExceeded) {
                Some(Wait::Quota)
            } else {
                None
            }
        })
}

#[cfg(test)]
mod tests;
