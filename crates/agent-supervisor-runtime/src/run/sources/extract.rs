use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_config::{GithubLifecycleMode, HerdrRuntime, WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::{Forge, ProviderPoolPolicy, ProviderPoolQuota, RepositoryId};
use agent_supervisor_planning::RepositoryRule;

use crate::run::{RunError, dispatch::DispatchRepository};

pub(super) struct ExtractedRepositories {
    pub(super) github_repos: Vec<String>,
    pub(super) bitbucket_repos: Vec<String>,
    pub(super) planning_repos: BTreeMap<RepositoryId, RepositoryRule>,
    pub(super) repository_forges: BTreeMap<RepositoryId, Forge>,
    pub(super) github_lifecycle_modes: BTreeMap<RepositoryId, GithubLifecycleMode>,
    pub(super) herdr_runtimes: BTreeMap<RepositoryId, HerdrRuntime>,
    pub(super) dispatch_repos: BTreeMap<RepositoryId, DispatchRepository>,
    pub(super) active_contexts: BTreeSet<String>,
}

pub(super) fn extract_context_repositories(
    loaded: &WorkflowConfig,
) -> Result<ExtractedRepositories, RunError> {
    let doc = loaded.document();
    let effective_caps = doc.effective_caps();
    let mut github_repos = Vec::new();
    let mut bitbucket_repos = Vec::new();
    let mut planning_repos = BTreeMap::new();
    let mut repository_forges = BTreeMap::new();
    let mut github_lifecycle_modes = BTreeMap::new();
    let mut herdr_runtimes = BTreeMap::new();
    let mut dispatch_repos = BTreeMap::new();
    let mut active_contexts = BTreeSet::new();

    for (context_name, context) in &doc.contexts {
        let mut context_active = false;
        for (repo_name, repo) in &context.repositories {
            let repo_id = RepositoryId::parse(repo_name).map_err(RunError::Validation)?;
            repository_forges.insert(repo_id.clone(), repo.forge.into());
            if !repo.lifecycle_mode.is_legacy() {
                github_lifecycle_modes.insert(repo_id.clone(), repo.lifecycle_mode);
            }
            if repo.herdr_runtime.is_core() {
                herdr_runtimes.insert(repo_id.clone(), repo.herdr_runtime);
            }
            if repo.collect {
                context_active = true;
                match repo.forge {
                    WorkflowForge::Github => github_repos.push(repo_name.clone()),
                    WorkflowForge::Bitbucket => bitbucket_repos.push(repo_name.clone()),
                }
            }
            let effective_bot = repo.bot.as_deref().or(context.bot.as_deref());
            let resolved = loaded
                .resolve(context_name, repo.forge, repo_name, effective_bot)
                .map_err(|error| RunError::SourceConfig {
                    message: error.to_string(),
                })?;
            let active_cap = (resolved.caps.active_per_repo != effective_caps.active_per_repo)
                .then_some(resolved.caps.active_per_repo);
            planning_repos.insert(
                repo_id.clone(),
                RepositoryRule {
                    policy: repo.policy,
                    user: repo.user.clone(),
                    active_cap,
                },
            );
            if let Some(checkout) = &repo.checkout {
                context_active = true;
                dispatch_repos.insert(
                    repo_id,
                    DispatchRepository {
                        context: context_name.clone(),
                        forge: repo.forge,
                        bot: effective_bot.map(str::to_owned),
                        user: repo.user.clone(),
                        checkout: checkout.clone(),
                        herdr_runtime: repo.herdr_runtime,
                    },
                );
            }
        }
        if context_active {
            active_contexts.insert(context_name.clone());
        }
    }

    Ok(ExtractedRepositories {
        github_repos,
        bitbucket_repos,
        planning_repos,
        repository_forges,
        github_lifecycle_modes,
        herdr_runtimes,
        dispatch_repos,
        active_contexts,
    })
}

pub(crate) fn merge_provider_pools(
    target: &mut BTreeMap<String, ProviderPoolPolicy>,
    source: &BTreeMap<String, ProviderPoolPolicy>,
) {
    for (pool, incoming) in source {
        match target.get_mut(pool) {
            Some(existing) => {
                if let Some(cap) = incoming.active_agents {
                    existing.active_agents = Some(
                        existing
                            .active_agents
                            .map_or(cap, |current| current.min(cap)),
                    );
                }
                if incoming.failure_threshold.is_some() && incoming.cooldown_secs.is_some() {
                    existing.failure_threshold = incoming.failure_threshold;
                    existing.cooldown_secs = incoming.cooldown_secs;
                }
                if incoming.quota == ProviderPoolQuota::None {
                    existing.quota = incoming.quota;
                }
            }
            None => {
                target.insert(pool.clone(), *incoming);
            }
        }
    }
}
