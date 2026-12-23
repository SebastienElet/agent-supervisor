use std::{collections::BTreeMap, path::PathBuf};

use agent_supervisor_domain::RepositoryId;
use serde::Deserialize;

use super::{ConfigError, WorkflowForge, fail};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceScope {
    pub repos: Vec<String>,
    pub bots: Vec<String>,
    pub worktrees: Vec<PathBuf>,
}

pub type SourceContexts = BTreeMap<String, BTreeMap<WorkflowForge, SourceScope>>;

#[derive(Deserialize)]
pub struct SourceCatalog {
    #[serde(default)]
    pub contexts: SourceContexts,
}

impl SourceCatalog {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.contexts.is_empty() {
            return fail("sources.json: declare at least one context and forge in contexts");
        }
        for (context, forges) in &self.contexts {
            if !identifier(context) || forges.is_empty() {
                return fail(format!("invalid or empty source context {context:?}"));
            }
            for scope in forges.values() {
                let mut repos = std::collections::BTreeSet::new();
                let mut bots = std::collections::BTreeSet::new();
                for repo in &scope.repos {
                    if !exact_repo(repo) || !repos.insert(repo.to_ascii_lowercase()) {
                        return fail(format!("invalid or duplicate repository identity {repo:?}"));
                    }
                }
                for bot in &scope.bots {
                    if bot.is_empty()
                        || bot.len() > 255
                        || !bot
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:{}".contains(&byte))
                        || !bots.insert(bot)
                    {
                        return fail(format!("invalid or duplicate bot identity {bot:?}"));
                    }
                }
            }
        }
        Ok(())
    }
}

pub use agent_supervisor_domain::profile::identifier;

pub fn exact_repo(value: &str) -> bool {
    value.split('/').count() == 2 && RepositoryId::parse(value).is_ok()
}
