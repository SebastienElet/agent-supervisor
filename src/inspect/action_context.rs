use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_runtime::{
    plan::{PlanPolicy, PlannedItem},
    run::sources::{RunSources, SourceOverrides},
};

use super::{Snapshot, tui::TopArgs};

pub(super) fn sources(args: &TopArgs) -> Result<RunSources, String> {
    let mut sources = RunSources::load(&SourceOverrides {
        config: args.config.clone(),
        repos: args.repos.clone(),
        ..SourceOverrides::default()
    })
    .map_err(|error| error.to_string())?;
    if let Some(dispatch) = &sources.dispatch {
        dispatch
            .configure_policy(&mut sources.planning)
            .map_err(|error| error.to_string())?;
    }
    Ok(sources)
}

pub(super) fn writable(policy: &PlanPolicy, repository: Option<&RepositoryId>) -> bool {
    agent_supervisor_runtime::inspection::is_writable(policy, repository)
}

#[derive(Default, Clone)]
pub(super) struct Target {
    pub item: Option<PlannedItem>,
    pub decision_id: Option<String>,
    pub repository: Option<RepositoryId>,
    pub terminal_id: Option<String>,
    pub detail: Option<String>,
}

impl Target {
    pub(super) fn from_item(item: &PlannedItem, decision_id: Option<String>) -> Self {
        Self {
            repository: item.candidate.repository.clone(),
            item: Some(item.clone()),
            decision_id,
            terminal_id: None,
            detail: None,
        }
    }

    pub(super) fn candidate(&self) -> Result<&Candidate, String> {
        self.item
            .as_ref()
            .map(|item| &item.candidate)
            .ok_or_else(|| "Select a planned item first".to_owned())
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.item.is_none()
            && self.decision_id.is_none()
            && self.terminal_id.is_none()
            && self.detail.is_none()
    }

    #[cfg(test)]
    pub(super) fn saved_writable(&self, snapshot: &Snapshot) -> bool {
        writable(&snapshot.operator_policy, self.repository.as_ref())
            || self.is_empty()
                && snapshot
                    .operator_policy
                    .repositories
                    .values()
                    .any(|rule| rule.policy != RepositoryPolicy::Observe)
    }

    pub(super) fn is_explicitly_observe(&self, snapshot: &Snapshot) -> bool {
        if snapshot.operator_policy.repositories.is_empty() {
            return false;
        }
        if let Some(repo) = &self.repository {
            return snapshot
                .operator_policy
                .repositories
                .get(repo)
                .is_some_and(|rule| rule.policy == RepositoryPolicy::Observe);
        }
        self.is_empty()
            && snapshot
                .operator_policy
                .repositories
                .values()
                .all(|rule| rule.policy == RepositoryPolicy::Observe)
    }
}
