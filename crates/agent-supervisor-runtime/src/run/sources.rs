mod adapters;
mod extract;

pub use adapters::BitbucketSourceConfig;
pub(crate) use extract::merge_provider_pools;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use agent_supervisor_config::{
    CONFIG_FILE_NAME, LinearSettings, SelfUpdateConfig, SourceContexts, WebhookDestinationConfig,
    WorkflowConfig,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{RepositoryPolicy, budget::BudgetPolicy};

use super::{BlockedScope, RunError, dispatch::DispatchConfig};
use crate::{plan::PlanPolicy, webhook::WebhookRoutingConfig};
use extract::extract_context_repositories;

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

#[derive(Default)]
pub struct RunSources {
    pub github_repos: Vec<String>,
    pub bitbucket_repos: Vec<String>,
    pub bitbucket_discover: bool,
    pub bitbucket: BitbucketSourceConfig,
    pub linear_team: Option<String>,
    pub linear_workspace: Option<String>,
    pub linear_assignee_id: Option<String>,
    linear_settings: LinearSettings,
    pub webhook: Option<WebhookDestinationConfig>,
    pub planning: PlanPolicy,
    pub dispatch: Option<DispatchConfig>,
    pub contexts: SourceContexts,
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
    /// Returns [`RunError`] if `path` cannot be read, contains invalid TOML, or fails
    /// configuration validation.
    pub fn load_file(path: &Path) -> Result<Self, RunError> {
        let loaded = WorkflowConfig::load_file(path).map_err(|error| RunError::SourceConfig {
            message: error.to_string(),
        })?;
        Self::from_loaded(loaded, path.to_path_buf())
    }

    /// Loads source configuration from `config.toml` and applies explicit CLI/caller overrides.
    ///
    /// # Errors
    /// Returns [`RunError`] if configuration files cannot be read or validation fails.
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
                Self {
                    config_dir: Some(dir),
                    ..Self::default()
                }
            }
        };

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
            && !sources.linear_settings.discover
            && sources.linear_team.is_none()
        {
            return Err(RunError::InvalidConfig {
                reason: "select --repo, --bitbucket-repo, --bitbucket-discover or --linear-team, or configure sources",
            });
        }
        if !sources.linear_settings.discover
            && sources.linear_team.is_none()
            && (sources.linear_workspace.is_some() || sources.linear_assignee_id.is_some())
        {
            return Err(RunError::InvalidConfig {
                reason: "Linear workspace and assignee require a Linear team",
            });
        }

        sources.webhook_routing.default_webhook = sources.webhook.clone();
        sources.webhook_routing.config_dir = sources.config_dir.clone();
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
            repository_forges: extracted.repository_forges,
            github_lifecycle_modes: extracted.github_lifecycle_modes,
            herdr_runtimes: extracted.herdr_runtimes,
            caps: doc.effective_caps(),
            provider_pools: doc.provider_pools.clone(),
            step_scores: doc.step_scores,
            workflow_resolutions: BTreeMap::new(),
            workflow_priorities: BTreeMap::new(),
            linear_targets: doc
                .linear
                .as_ref()
                .map(|linear| linear.targets.clone())
                .unwrap_or_default(),
            linear_team_targets: doc
                .linear
                .as_ref()
                .filter(|linear| linear.discover)
                .map(|linear| linear.team_targets.clone())
                .unwrap_or_default(),
            linear_post_merge_validation_labels: doc
                .linear
                .as_ref()
                .map(|linear| linear.post_merge_validation_labels.clone())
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
            linear_settings: doc.linear.clone().unwrap_or_default(),
            webhook: doc.webhook.clone(),
            planning,
            dispatch,
            contexts: loaded.source_contexts().clone(),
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

    /// Resolves which Herdr runtimes (`(use_tui, use_core)`) must be observed for this pass,
    /// combining configured repositories with any persisted active executions or unclosed cleanups
    /// so rolling back a repository never discards an active Core session.
    #[must_use]
    pub fn required_herdr_runtimes(
        &self,
        persisted_state: Option<&agent_supervisor_store::store::MachineState>,
    ) -> (bool, bool) {
        let (mut use_tui, mut use_core) = self.planning.configured_herdr_runtimes();
        if let Some(state) = persisted_state {
            for execution in state.planning().executions.values() {
                match execution.runtime {
                    agent_supervisor_domain::HerdrRuntime::Tui => use_tui = true,
                    agent_supervisor_domain::HerdrRuntime::Core => use_core = true,
                }
            }
            for (terminal, cleanup) in &state.planning().session_cleanups {
                if cleanup.closed {
                    continue;
                }
                let runtime = cleanup.launch.as_ref().map_or_else(
                    || {
                        agent_supervisor_domain::HerdrId::parse(terminal)
                            .map_or(agent_supervisor_domain::HerdrRuntime::Tui, |id| {
                                id.runtime()
                            })
                    },
                    |launch| launch.runtime,
                );
                match runtime {
                    agent_supervisor_domain::HerdrRuntime::Tui => use_tui = true,
                    agent_supervisor_domain::HerdrRuntime::Core => use_core = true,
                }
            }
        }
        (use_tui, use_core)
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
