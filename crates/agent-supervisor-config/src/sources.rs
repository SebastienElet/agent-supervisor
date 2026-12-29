use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use agent_supervisor_domain::RepositoryId;
use serde::{Deserialize, Serialize};

use super::{ContextDefinition, WorkflowForge};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceScope {
    pub repos: Vec<String>,
    pub bots: Vec<String>,
    pub worktrees: Vec<PathBuf>,
}

pub type SourceContexts = BTreeMap<String, BTreeMap<WorkflowForge, SourceScope>>;

pub use agent_supervisor_domain::profile::identifier;

#[must_use]
pub(crate) fn exact_repo(value: &str) -> bool {
    value.split('/').count() == 2 && RepositoryId::parse(value).is_ok()
}

#[must_use]
pub(crate) fn valid_bot_id(bot: &str) -> bool {
    !bot.is_empty()
        && bot.len() <= 255
        && bot
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:{}".contains(&byte))
}

#[must_use]
pub(crate) fn derive_source_contexts(
    contexts: &BTreeMap<String, ContextDefinition>,
) -> SourceContexts {
    let mut out = SourceContexts::new();
    for (context_name, definition) in contexts {
        let mut by_forge: BTreeMap<WorkflowForge, SourceScope> = BTreeMap::new();
        for (repo_name, repo) in &definition.repositories {
            let scope = by_forge.entry(repo.forge).or_default();
            scope.repos.push(repo_name.clone());
        }
        for scope in by_forge.values_mut() {
            let mut bots = BTreeSet::new();
            if let Some(bot) = &definition.bot {
                bots.insert(bot.clone());
            }
            for bot in &definition.bots {
                bots.insert(bot.clone());
            }
            for (repo_name, repo) in &definition.repositories {
                if scope.repos.contains(repo_name) {
                    if let Some(bot) = &repo.bot {
                        bots.insert(bot.clone());
                    }
                    for bot in repo.bots.keys() {
                        bots.insert(bot.clone());
                    }
                }
            }
            scope.bots = bots.into_iter().collect();
            scope.worktrees.clone_from(&definition.worktrees);
        }
        if !by_forge.is_empty() {
            out.insert(context_name.clone(), by_forge);
        }
    }
    out
}
