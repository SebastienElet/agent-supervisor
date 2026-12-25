use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, DEFAULT_MAX_REQUESTS_PER_PASS, DEFAULT_POLL_INTERVAL_SECS,
    DEFAULT_REQUESTS_PER_HOUR,
};
use agent_supervisor_config::{
    CONFIG_FILE_NAME, SelfUpdateConfig, SourceContexts, WebhookDestinationConfig, WorkflowConfig,
    WorkflowForge, detect_legacy_files, legacy_migration_hint,
};
use agent_supervisor_domain::{ProviderPoolPolicy, ProviderPoolQuota, RepositoryId};
use agent_supervisor_planning::{RepositoryPolicy, RepositoryRule, budget::BudgetPolicy};
use agent_supervisor_store::{
    incidents::PublicationConfig, loop_detection::LoopDetectionConfig,
    outcome_metrics::OutcomeMetricsConfig, session_events::SessionEventConfig,
};

use super::{
    BlockedScope, RunError,
    dispatch::{DispatchConfig, DispatchRepository},
};
use crate::{
    plan::PlanPolicy, webhook::WebhookRoutingConfig, worktree_overlaps::WorktreeOverlapConfig,
};

#[derive(Debug, Clone, Default)]
pub struct SourceOverrides {
    pub config: Option<PathBuf>,
    pub repos: Vec<String>,
    pub bitbucket_repos: Vec<String>,
    pub bitbucket_discover: bool,
    pub bitbucket_bkt_context: Option<String>,
    pub bitbucket_poll_interval_secs: Option<u64>,
    pub bitbucket_requests_per_hour: Option<u64>,
    pub bitbucket_max_requests_per_pass: Option<u64>,
    pub linear_team: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitbucketSourceConfig {
    pub bkt_context: Option<String>,
    pub poll_interval_secs: Option<u64>,
    pub requests_per_hour: Option<u64>,
    pub max_requests_per_pass: Option<u64>,
}

impl BitbucketSourceConfig {
    fn from_settings(settings: Option<&agent_supervisor_config::BitbucketSettings>) -> Self {
        settings.map_or_else(Self::default, |bb| Self {
            bkt_context: bb.bkt_context.clone(),
            poll_interval_secs: bb.poll_interval_secs,
            requests_per_hour: bb.requests_per_hour,
            max_requests_per_pass: bb.max_requests_per_pass,
        })
    }

    fn apply_overrides(&mut self, overrides: &SourceOverrides) {
        self.bkt_context = overrides
            .bitbucket_bkt_context
            .clone()
            .or_else(|| self.bkt_context.take());
        self.poll_interval_secs = overrides
            .bitbucket_poll_interval_secs
            .or(self.poll_interval_secs);
        self.requests_per_hour = overrides
            .bitbucket_requests_per_hour
            .or(self.requests_per_hour);
        self.max_requests_per_pass = overrides
            .bitbucket_max_requests_per_pass
            .or(self.max_requests_per_pass);
    }

    fn validate(&self) -> Result<(), RunError> {
        if let Some(context) = &self.bkt_context
            && context.trim().is_empty()
        {
            return Err(RunError::SourceConfig {
                message: "bitbucket.bkt_context must not be empty".to_owned(),
            });
        }
        if self.poll_interval_secs.is_some()
            || self.requests_per_hour.is_some()
            || self.max_requests_per_pass.is_some()
        {
            BitbucketConfig::validate_polling(
                BitbucketEdition::Cloud,
                self.poll_interval_secs
                    .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
                self.requests_per_hour.unwrap_or(DEFAULT_REQUESTS_PER_HOUR),
                self.max_requests_per_pass
                    .unwrap_or(DEFAULT_MAX_REQUESTS_PER_PASS),
            )
            .map_err(RunError::Bitbucket)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct RunSources {
    pub github_repos: Vec<String>,
    pub bitbucket_repos: Vec<String>,
    pub bitbucket_discover: bool,
    pub bitbucket: BitbucketSourceConfig,
    pub linear_team: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
    pub webhook: Option<WebhookDestinationConfig>,
    pub planning: PlanPolicy,
    pub dispatch: Option<DispatchConfig>,
    pub incidents: Option<PublicationConfig>,
    pub session_events: SessionEventConfig,
    pub worktree_overlaps: Option<WorktreeOverlapConfig>,
    pub loop_detection: Option<LoopDetectionConfig>,
    pub outcome_metrics: Option<OutcomeMetricsConfig>,
    pub contexts: SourceContexts,
    pub cleanup_repos: Vec<String>,
    pub config_dir: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub webhook_routing: WebhookRoutingConfig,
    pub self_update: Option<SelfUpdateConfig>,
    active_contexts: BTreeSet<String>,
    loaded_config: Option<WorkflowConfig>,
}

impl RunSources {
    /// Parses and validates a single `config.toml` file without requiring a non-empty source
    /// selection or applying CLI overrides.
    ///
    /// # Errors
    /// Returns [`RunError`] if `path` is a legacy config file, cannot be read, contains invalid
    /// TOML, or fails configuration validation.
    pub fn load_file(path: &Path) -> Result<Self, RunError> {
        let loaded = WorkflowConfig::load_file(path).map_err(|error| RunError::SourceConfig {
            message: error.to_string(),
        })?;
        Self::from_loaded(loaded, path.to_path_buf())
    }

    /// Loads source configuration from `config.toml` and applies explicit CLI/caller overrides.
    ///
    /// # Errors
    /// Returns [`RunError`] if configuration files cannot be read, legacy files exist without
    /// `config.toml`, or validation fails.
    pub fn load(overrides: &SourceOverrides) -> Result<Self, RunError> {
        let mut sources = if let Some(path) = &overrides.config {
            Self::load_file(path)?
        } else {
            let dir = std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config/agent-supervisor"))
                .ok_or_else(|| RunError::SourceConfig {
                    message: "HOME is unavailable; supply --config PATH".to_owned(),
                })?;
            let path = dir.join(CONFIG_FILE_NAME);
            if fs::symlink_metadata(&path).is_ok() {
                let loaded = WorkflowConfig::load_dir_for_run(&dir).map_err(|error| {
                    RunError::SourceConfig {
                        message: error.to_string(),
                    }
                })?;
                Self::from_loaded(loaded, path)?
            } else {
                let legacy = detect_legacy_files(&dir);
                if !legacy.is_empty() {
                    return Err(RunError::SourceConfig {
                        message: legacy_migration_hint(&dir, &legacy),
                    });
                }
                Self {
                    config_dir: Some(dir),
                    ..Self::default()
                }
            }
        };

        sources.cleanup_repos.clone_from(&sources.github_repos);
        sources.github_repos.extend(overrides.repos.iter().cloned());
        sources
            .bitbucket_repos
            .extend(overrides.bitbucket_repos.iter().cloned());
        sources.bitbucket_discover |= overrides.bitbucket_discover;
        sources.bitbucket.apply_overrides(overrides);
        sources.bitbucket.validate()?;
        sources.linear_team = overrides.linear_team.clone().or(sources.linear_team);
        sources.linear_workspace = overrides
            .linear_workspace
            .clone()
            .or(sources.linear_workspace);
        sources.linear_assignee_id = overrides
            .linear_assignee_id
            .clone()
            .or(sources.linear_assignee_id);
        if let Some(dispatch) = &mut sources.dispatch {
            dispatch
                .bkt_context
                .clone_from(&sources.bitbucket.bkt_context);
            dispatch
                .linear_workspace
                .clone_from(&sources.linear_workspace);
        }

        if sources.github_repos.is_empty()
            && sources.bitbucket_repos.is_empty()
            && !sources.bitbucket_discover
            && sources.linear_team.is_none()
        {
            return Err(RunError::InvalidConfig {
                reason: "select --repo, --bitbucket-repo, --bitbucket-discover or --linear-team, or configure sources",
            });
        }
        if sources.linear_team.is_none()
            && (sources.linear_workspace.is_some() || sources.linear_assignee_id.is_some())
        {
            return Err(RunError::InvalidConfig {
                reason: "Linear workspace and assignee require a Linear team",
            });
        }

        sources.webhook_routing.default_webhook = sources.webhook.clone();
        sources.webhook_routing.config_dir = sources.config_dir.clone();
        sources.cleanup_repos.retain(|repo| {
            sources
                .planning
                .repositories
                .iter()
                .any(|(id, rule)| id.as_str() == repo && rule.policy != RepositoryPolicy::Observe)
        });
        Ok(sources)
    }

    fn from_loaded(loaded: WorkflowConfig, config_path: PathBuf) -> Result<Self, RunError> {
        let doc = loaded.document();
        let config_dir = loaded.config_dir().to_path_buf();
        let extracted = extract_context_repositories(&loaded)?;
        let dispatch = (!extracted.dispatch_repos.is_empty()).then(|| DispatchConfig {
            config_dir: config_dir.clone(),
            config_path: Some(config_path.clone()),
            repositories: extracted.dispatch_repos,
            completion_confirm_secs: doc.dispatch.unwrap_or_default().completion_confirm_secs,
            bkt_context: doc.bitbucket.as_ref().and_then(|b| b.bkt_context.clone()),
            linear_workspace: doc.linear.as_ref().and_then(|l| l.workspace.clone()),
        });
        let planning = PlanPolicy {
            only_work: None,
            repositories: extracted.planning_repos,
            caps: doc.effective_caps(),
            new_starts_per_pass_origin: doc
                .caps
                .new_starts_per_pass
                .map(|_| "global.caps".to_owned()),
            provider_pools: doc.provider_pools.clone(),
            step_scores: doc.step_scores,
            workflow_resolutions: BTreeMap::new(),
            workflow_priorities: BTreeMap::new(),
            linear_targets: doc
                .linear
                .as_ref()
                .map(|linear| linear.targets.clone())
                .unwrap_or_default(),
            wakeup: doc.wakeup,
            webhook_retry: doc.webhook_retry,
        };
        let mut webhook_routing = WebhookRoutingConfig::from_workflow_config(&loaded, None)
            .with_workflow_config_dir(config_dir.clone());
        webhook_routing.default_webhook.clone_from(&doc.webhook);
        webhook_routing.config_dir = Some(config_dir.clone());
        let self_update = doc
            .self_update
            .as_ref()
            .filter(|config| config.enabled)
            .cloned();

        Ok(Self {
            github_repos: extracted.github_repos,
            bitbucket_repos: extracted.bitbucket_repos,
            bitbucket_discover: doc.bitbucket.as_ref().is_some_and(|b| b.discover),
            bitbucket: BitbucketSourceConfig::from_settings(doc.bitbucket.as_ref()),
            linear_team: doc.linear.as_ref().and_then(|l| l.team.clone()),
            linear_workspace: doc.linear.as_ref().and_then(|l| l.workspace.clone()),
            linear_assignee_id: doc.linear.as_ref().and_then(|l| l.assignee_id.clone()),
            webhook: doc.webhook.clone(),
            planning,
            dispatch,
            incidents: doc.incidents.clone(),
            session_events: doc.session_events,
            worktree_overlaps: doc.worktree_overlaps.clone(),
            loop_detection: doc.loop_detection,
            outcome_metrics: doc.outcome_metrics,
            contexts: loaded.source_contexts().clone(),
            cleanup_repos: Vec::new(),
            config_dir: Some(config_dir),
            config_path: Some(config_path),
            webhook_routing,
            self_update,
            active_contexts: extracted.active_contexts,
            loaded_config: Some(loaded),
        })
    }

    /// Resolves trusted workflow policies and optional Grok Bot budget limits into `self.planning`
    /// and `budget` from the already-loaded `config.toml`.
    ///
    /// # Errors
    /// Returns [`RunError`] if workflow resolution or budget validation fails.
    pub fn configure_workflow_policies(
        &mut self,
        budget: &mut BudgetPolicy,
    ) -> Result<(), RunError> {
        if let Some(loaded) = &self.loaded_config {
            if let Some(config) = &self.dispatch {
                let (mut webhook_routing, self_update) =
                    config.configure_from_loaded(loaded, &mut self.planning, budget)?;
                webhook_routing.default_webhook.clone_from(&self.webhook);
                webhook_routing.config_dir.clone_from(&self.config_dir);
                self.webhook_routing = webhook_routing;
                self.self_update = self_update;
            } else {
                if let Some(limit) = loaded.max_grok_bot_usage_percent() {
                    *budget = budget
                        .with_max_grok_bot_usage_percent(limit)
                        .map_err(RunError::Budget)?;
                }
                self.self_update = loaded
                    .self_update()
                    .filter(|config| config.enabled)
                    .cloned();
                merge_provider_pools(&mut self.planning.provider_pools, loaded.provider_pools());
            }
        } else if let Some(config) = &self.dispatch {
            let (mut webhook_routing, self_update) =
                config.configure_all_policies(&mut self.planning, budget)?;
            webhook_routing.default_webhook.clone_from(&self.webhook);
            webhook_routing.config_dir.clone_from(&self.config_dir);
            self.webhook_routing = webhook_routing;
            self.self_update = self_update;
        }
        Ok(())
    }

    /// Collects the repositories and worktree roots configured for the active supervisor contexts.
    #[must_use]
    pub fn blocked_scope(&self) -> BlockedScope {
        let mut scope = BlockedScope::default();
        for repo in self.github_repos.iter().chain(&self.bitbucket_repos) {
            if let Ok(parsed) = RepositoryId::parse(repo) {
                scope.repositories.insert(parsed);
            }
        }
        for (repo, rule) in &self.planning.repositories {
            if rule.policy != RepositoryPolicy::Observe || self.active_contexts.is_empty() {
                scope.repositories.insert(repo.clone());
            }
        }
        scope
            .repositories
            .extend(self.planning.workflow_resolutions.keys().cloned());
        for targets in self.planning.linear_targets.values() {
            scope.repositories.extend(targets.iter().cloned());
        }
        if let Some(dispatch) = &self.dispatch {
            let mut dispatch_contexts = BTreeSet::new();
            for (repo, entry) in &dispatch.repositories {
                scope.repositories.insert(repo.clone());
                scope.worktrees.insert(entry.checkout.clone());
                dispatch_contexts.insert(entry.context.as_str());
            }
            for context in dispatch_contexts {
                for contexts in [&self.contexts, &self.webhook_routing.contexts] {
                    if let Some(forges) = contexts.get(context) {
                        for source_scope in forges.values() {
                            for repo in &source_scope.repos {
                                if let Ok(parsed) = RepositoryId::parse(repo) {
                                    scope.repositories.insert(parsed);
                                }
                            }
                            scope
                                .worktrees
                                .extend(source_scope.worktrees.iter().cloned());
                        }
                    }
                }
            }
        }
        scope
    }
}

struct ExtractedRepositories {
    github_repos: Vec<String>,
    bitbucket_repos: Vec<String>,
    planning_repos: BTreeMap<RepositoryId, RepositoryRule>,
    dispatch_repos: BTreeMap<RepositoryId, DispatchRepository>,
    active_contexts: BTreeSet<String>,
}

fn extract_context_repositories(
    loaded: &WorkflowConfig,
) -> Result<ExtractedRepositories, RunError> {
    let doc = loaded.document();
    let effective_caps = doc.effective_caps();
    let mut github_repos = Vec::new();
    let mut bitbucket_repos = Vec::new();
    let mut planning_repos = BTreeMap::new();
    let mut dispatch_repos = BTreeMap::new();
    let mut active_contexts = BTreeSet::new();

    for (context_name, context) in &doc.contexts {
        let mut context_active = false;
        for (repo_name, repo) in &context.repositories {
            let repo_id = RepositoryId::parse(repo_name).map_err(RunError::Validation)?;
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
