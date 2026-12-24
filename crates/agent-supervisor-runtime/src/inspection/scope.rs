use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_domain::{RepositoryId, Tracker};
use agent_supervisor_process::herdr::{AgentSnapshot, HerdrId};
use agent_supervisor_store::{incidents::Incident, planning::Execution, store::MachineState};

use crate::{
    observations::Observations,
    run::{parse_issue_repository, parse_work_repository, resolve_agent_repository},
};

struct InspectionScope {
    repositories: BTreeSet<RepositoryId>,
    terminals: BTreeSet<HerdrId>,
}

impl InspectionScope {
    fn contains_repository(&self, repository: &RepositoryId) -> bool {
        self.repositories.iter().any(|configured| {
            configured
                .as_str()
                .eq_ignore_ascii_case(repository.as_str())
        })
    }

    fn contains_terminal(&self, terminal_id: &str) -> bool {
        self.terminals
            .iter()
            .any(|configured| configured.as_str() == terminal_id)
    }

    fn matches_agent(
        &self,
        agent: &AgentSnapshot,
        executions: &BTreeMap<String, Execution>,
    ) -> bool {
        if self.contains_terminal(agent.terminal_id().as_str()) {
            return true;
        }
        resolve_agent_repository(agent, None, executions)
            .is_some_and(|repo| self.contains_repository(&repo))
    }

    fn matches_incident(
        &self,
        incident: &Incident,
        agents: &[AgentSnapshot],
        executions: &BTreeMap<String, Execution>,
    ) -> bool {
        if self.repositories.is_empty() && self.terminals.is_empty() {
            return false;
        }
        if let Some(source) = &incident.source {
            return self.contains_repository(source);
        }
        if let Some(repository) = parse_work_repository(&incident.task) {
            return self.contains_repository(&repository);
        }
        if let Some(terminal_id) = incident.task.strip_prefix("herdr:") {
            if self.contains_terminal(terminal_id) {
                return true;
            }
            if let Some(agent) = agents
                .iter()
                .find(|agent| agent.terminal_id().as_str() == terminal_id)
            {
                return self.matches_agent(agent, executions);
            }
            return executions
                .iter()
                .find(|(_, execution)| execution.terminal_id == terminal_id)
                .and_then(|(work_id, _)| parse_work_repository(work_id))
                .is_some_and(|repo| self.contains_repository(&repo));
        }
        if let Some(execution) = executions.get(&incident.task) {
            if self.contains_terminal(&execution.terminal_id) {
                return true;
            }
            if let Some(agent) = agents
                .iter()
                .find(|agent| agent.terminal_id().as_str() == execution.terminal_id)
            {
                return self.matches_agent(agent, executions);
            }
        }
        agents
            .iter()
            .find(|agent| {
                agent
                    .issue_key()
                    .is_some_and(|key| key.as_str() == incident.task)
            })
            .is_some_and(|agent| self.matches_agent(agent, executions))
    }
}

pub(super) fn filter_incidents_for_inspection(
    state: &mut MachineState,
    observations: &Observations,
) {
    let Some(scope) = inspection_scope(state, observations) else {
        return;
    };
    let executions = state.planning().executions.clone();
    let filtered = state.planning().incidents.filter_incidents(|incident| {
        scope.matches_incident(incident, &observations.agents, &executions)
    });
    state.planning_mut().incidents = filtered;
}

fn inspection_scope(state: &MachineState, observations: &Observations) -> Option<InspectionScope> {
    if let Some(repositories) = &observations.scoped_repositories {
        return Some(InspectionScope {
            repositories: repositories.clone(),
            terminals: observations.scoped_terminals.clone(),
        });
    }
    let mut repositories = BTreeSet::new();
    if let Some(policy) = observations
        .plan
        .as_ref()
        .and_then(|plan| plan.input.as_ref())
        .map(|input| &input.policy)
    {
        repositories.extend(policy.repositories.keys().cloned());
        repositories.extend(policy.workflow_resolutions.keys().cloned());
        for targets in policy.linear_targets.values() {
            repositories.extend(targets.iter().cloned());
        }
    }
    for result in observations
        .adapters
        .iter()
        .chain(state.adapters().values())
    {
        for pr in result.pull_requests() {
            repositories.insert(pr.repository().clone());
        }
        for ticket in result.tickets() {
            if ticket.tracker() == Tracker::GithubIssues
                && let Some(repo) = parse_issue_repository(ticket.key().as_str())
            {
                repositories.insert(repo);
            }
        }
    }
    (!repositories.is_empty() || !observations.scoped_terminals.is_empty()).then(|| {
        InspectionScope {
            repositories,
            terminals: observations.scoped_terminals.clone(),
        }
    })
}
