use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{AdapterId, AdapterResult, PullRequestState};
use agent_supervisor_planning::Workload;
use agent_supervisor_process::herdr::{AgentStatus, HerdrSnapshot};
use agent_supervisor_store::store::MachineState;

use super::pr_work_id;
use crate::run::{DegradedScopes, provider_circuits};

pub(super) fn live_workload(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> Vec<Workload> {
    let mut workload = Vec::new();
    for adapter in state.adapters().values() {
        for pr in adapter.pull_requests().iter().filter(|pr| {
            pr.state() == PullRequestState::Open
                && refreshed
                    .get(&adapter.adapter())
                    .is_some_and(|scope| !scope.covers_pr(&pr.key()))
        }) {
            workload.push(Workload {
                work_id: pr_work_id(&pr.key().to_string(), state),
                repository: Some(pr.repository().clone()),
                active_slots: 0,
                manual_slots: 0,
                provider_pool: None,
            });
        }
    }
    let mut active_works = BTreeSet::new();
    for agent in herdr.agents() {
        let binding = state
            .planning()
            .executions
            .iter()
            .find(|(_, execution)| execution.terminal_id == agent.terminal_id().as_str());
        let managed = binding.is_some();
        let completion_unconfirmed = binding.is_some_and(|(_, execution)| {
            execution.submitted
                && (!execution.verified
                    || !execution.is_completion_confirmed()
                    || execution.completion.as_ref().is_some_and(|completion| {
                        agent.completion_seq() != Some(completion.completion_seq)
                    }))
        });
        let active = matches!(
            agent.status(),
            AgentStatus::Working | AgentStatus::Unknown | AgentStatus::Blocked
        ) || completion_unconfirmed;
        if !active && !managed {
            continue;
        }
        let work_id = binding.map_or_else(
            || {
                agent.issue_key().map_or_else(
                    || format!("session:{}", agent.terminal_id()),
                    ToString::to_string,
                )
            },
            |(work, _)| work.clone(),
        );
        if !active
            && managed
            && state
                .adapters()
                .values()
                .flat_map(AdapterResult::tickets)
                .any(|ticket| {
                    ticket.key().as_str() == work_id
                        && ticket.scheduling().dependencies.iter().any(|dependency| {
                            dependency.resolution
                                != agent_supervisor_domain::DependencyResolution::Completed
                        })
                })
        {
            continue;
        }
        let repository = agent
            .repository()
            .cloned()
            .or_else(|| crate::run::parse_work_repository(&work_id));
        let provider_pool = if active && managed {
            active_works.insert(work_id.clone());
            binding.and_then(|(_, exec)| provider_circuits::execution_pool(exec, agent.agent()))
        } else {
            None
        };
        workload.push(Workload {
            work_id,
            repository,
            active_slots: usize::from(active && managed),
            manual_slots: usize::from(active && !managed),
            provider_pool,
        });
    }
    append_unobserved_executions(state, herdr, &mut active_works, &mut workload);
    workload.extend(crate::lifecycle::lifecycle_capacity_workloads(
        state,
        &mut active_works,
    ));
    workload
}

fn append_unobserved_executions(
    state: &MachineState,
    herdr: &HerdrSnapshot,
    active_works: &mut BTreeSet<String>,
    workload: &mut Vec<Workload>,
) {
    for (work_id, execution) in &state.planning().executions {
        let uncertain_unavailable =
            herdr.is_runtime_unavailable(execution.runtime) && !execution.is_completion_confirmed();
        if ((execution.submitted && !execution.verified) || uncertain_unavailable)
            && active_works.insert(work_id.clone())
        {
            let repository = crate::run::parse_work_repository(work_id);
            workload.push(Workload {
                work_id: work_id.clone(),
                repository,
                active_slots: 1,
                manual_slots: 0,
                provider_pool: provider_circuits::execution_pool(execution, None),
            });
        }
    }
}
