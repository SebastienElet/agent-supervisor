use clap::Parser;

use crate::{
    plan::{Candidate, PlannedItem, RepositoryPolicy},
    run::{RunArgs, sources::RunSources},
    state::RepositoryId,
};

use super::{Snapshot, tui::TopArgs};

#[derive(Parser)]
struct RunOptions {
    #[command(flatten)]
    run: RunArgs,
}

pub(super) fn sources(args: &TopArgs) -> Result<RunSources, String> {
    let mut run = RunOptions::try_parse_from(["run"])
        .map_err(|error| error.to_string())?
        .run;
    run.config.clone_from(&args.config);
    run.repos.clone_from(&args.repos);
    let mut sources = RunSources::load(&run).map_err(|error| error.to_string())?;
    if let Some(dispatch) = &sources.dispatch {
        dispatch
            .configure_policy(&mut sources.planning)
            .map_err(|error| error.to_string())?;
    }
    Ok(sources)
}

pub(super) fn writable(
    policy: &crate::plan::PlanPolicy,
    repository: Option<&RepositoryId>,
) -> bool {
    repository
        .and_then(|repo| policy.repositories.get(repo))
        .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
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
    pub fn from_item(item: &PlannedItem, decision_id: Option<String>) -> Self {
        Self {
            repository: item.candidate.repository.clone(),
            item: Some(item.clone()),
            decision_id,
            terminal_id: None,
            detail: None,
        }
    }

    pub fn candidate(&self) -> Result<&Candidate, String> {
        self.item
            .as_ref()
            .map(|item| &item.candidate)
            .ok_or_else(|| "Select a planned item first".to_owned())
    }

    pub const fn is_empty(&self) -> bool {
        self.item.is_none()
            && self.decision_id.is_none()
            && self.terminal_id.is_none()
            && self.detail.is_none()
    }

    pub fn saved_writable(&self, snapshot: &Snapshot) -> bool {
        writable(&snapshot.operator_policy, self.repository.as_ref())
            || self.is_empty()
                && snapshot
                    .operator_policy
                    .repositories
                    .values()
                    .any(|rule| rule.policy != RepositoryPolicy::Observe)
    }
}
