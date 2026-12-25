use std::{
    fs, io,
    path::{Path, PathBuf},
};

use agent_supervisor_collect::bitbucket::{
    BitbucketConfig, BitbucketEdition, DEFAULT_MAX_REQUESTS_PER_PASS, DEFAULT_POLL_INTERVAL_SECS,
    DEFAULT_REQUESTS_PER_HOUR,
};
use agent_supervisor_config::{
    SelfUpdateConfig, SourceCatalog, SourceContexts, WebhookDestinationConfig, WorkflowConfig,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_planning::{RepositoryPolicy, budget::BudgetPolicy};
use agent_supervisor_store::{
    incidents::PublicationConfig, loop_detection::LoopDetectionConfig,
    outcome_metrics::OutcomeMetricsConfig, session_events::SessionEventConfig,
};
use serde::Deserialize;

use super::{BlockedScope, RunError, dispatch::DispatchConfig};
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BitbucketSourceConfig {
    pub bkt_context: Option<String>,
    pub poll_interval_secs: Option<u64>,
    pub requests_per_hour: Option<u64>,
    pub max_requests_per_pass: Option<u64>,
}

impl BitbucketSourceConfig {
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

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
    #[serde(skip)]
    pub cleanup_repos: Vec<String>,
    #[serde(skip)]
    pub config_dir: Option<PathBuf>,
    #[serde(skip)]
    pub webhook_routing: WebhookRoutingConfig,
    #[serde(skip)]
    pub self_update: Option<SelfUpdateConfig>,
}

impl RunSources {
    /// Parses and validates a single `sources.toml` file without requiring a non-empty source
    /// selection or applying CLI overrides.
    ///
    /// # Errors
    /// Returns [`RunError`] if `path` is a legacy JSON file, cannot be read, contains invalid
    /// TOML, or fails configuration validation.
    pub fn load_file(path: &Path) -> Result<Self, RunError> {
        if is_json_config_path(path) {
            return Err(RunError::SourceConfig {
                message: format!(
                    "legacy JSON configuration {} is no longer supported; run `agent-supervisor migrate` to convert to sources.toml",
                    path.display()
                ),
            });
        }
        let body = fs::read_to_string(path).map_err(|error| RunError::SourceConfig {
            message: format!("cannot read {}: {error}", path.display()),
        })?;
        let mut sources = parse_sources_toml(path, &body)?;
        sources.config_dir = parent_dir(path);
        sources.validate_loaded()?;
        Ok(sources)
    }

    /// Loads source configuration and applies explicit CLI/caller overrides.
    ///
    /// # Errors
    /// Returns [`RunError`] if configuration files cannot be read or fail validation.
    pub fn load(overrides: &SourceOverrides) -> Result<Self, RunError> {
        let path = overrides.config.clone().map_or_else(
            || {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".config/agent-supervisor/sources.toml"))
                    .ok_or_else(|| RunError::SourceConfig {
                        message: "HOME is unavailable; supply --config PATH".to_owned(),
                    })
            },
            Ok,
        )?;
        let mut sources = if overrides.config.is_some() {
            Self::load_file(&path)?
        } else {
            match fs::read_to_string(&path) {
                Ok(body) => parse_sources_toml(&path, &body)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let legacy_json = path.with_extension("json");
                    if fs::symlink_metadata(&legacy_json).is_ok() {
                        return Err(RunError::SourceConfig {
                            message: format!(
                                "legacy {} found without sources.toml; JSON configuration is no longer supported. Run `agent-supervisor migrate` to convert to TOML",
                                legacy_json.display()
                            ),
                        });
                    }
                    Self::default()
                }
                Err(error) => {
                    return Err(RunError::SourceConfig {
                        message: format!("cannot read {}: {error}", path.display()),
                    });
                }
            }
        };
        sources.config_dir = parent_dir(&path);
        sources.cleanup_repos.clone_from(&sources.github_repos);
        sources.github_repos.extend(overrides.repos.iter().cloned());
        sources
            .bitbucket_repos
            .extend(overrides.bitbucket_repos.iter().cloned());
        sources.bitbucket_discover |= overrides.bitbucket_discover;
        sources.bitbucket.apply_overrides(overrides);
        sources.linear_team = overrides.linear_team.clone().or(sources.linear_team);
        sources.linear_workspace = overrides
            .linear_workspace
            .clone()
            .or(sources.linear_workspace);
        sources.linear_assignee_id = overrides
            .linear_assignee_id
            .clone()
            .or(sources.linear_assignee_id);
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
        sources.validate_loaded()?;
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

    pub(crate) fn validate_loaded(&self) -> Result<(), RunError> {
        let caps = self.planning.caps;
        if [
            caps.active_agents,
            caps.open_tasks,
            caps.active_per_repo,
            caps.new_starts_per_pass,
        ]
        .contains(&0)
            || self.planning.repositories.values().any(|rule| {
                rule.active_cap == Some(0)
                    || rule.policy != RepositoryPolicy::Observe
                        && rule.user.as_ref().is_none_or(|user| user.trim().is_empty())
            })
        {
            return Err(RunError::SourceConfig {
                message: "planning caps must be positive and dispatch policies require a user"
                    .to_owned(),
            });
        }
        self.bitbucket.validate()?;
        if self.linear_team.is_none()
            && (self.linear_workspace.is_some() || self.linear_assignee_id.is_some())
        {
            return Err(RunError::InvalidConfig {
                reason: "Linear workspace and assignee require a Linear team",
            });
        }
        for (pool, pool_policy) in &self.planning.provider_pools {
            agent_supervisor_domain::validate_pool_policy(
                pool,
                pool_policy,
                Some(self.planning.caps.active_agents),
            )
            .map_err(|message| RunError::SourceConfig { message })?;
        }
        if let Some(webhook) = &self.webhook {
            webhook
                .validate_definition("webhook")
                .map_err(|error| RunError::SourceConfig {
                    message: error.to_string(),
                })?;
        }
        if !self.contexts.is_empty() {
            SourceCatalog {
                contexts: self.contexts.clone(),
                planning: None,
            }
            .validate()
            .map_err(|error| RunError::SourceConfig {
                message: error.to_string(),
            })?;
        }
        self.session_events
            .validate()
            .map_err(|error| RunError::SourceConfig {
                message: error.to_string(),
            })?;
        if let Some(overlaps) = &self.worktree_overlaps {
            overlaps
                .validate()
                .map_err(|message| RunError::SourceConfig { message })?;
        }
        if let Some(loop_detection) = self.loop_detection {
            loop_detection
                .validate()
                .map_err(|error| RunError::SourceConfig {
                    message: error.to_string(),
                })?;
        }
        if let Some(outcome_metrics) = self.outcome_metrics {
            outcome_metrics
                .validate()
                .map_err(|error| RunError::SourceConfig {
                    message: error.to_string(),
                })?;
        }
        Ok(())
    }

    /// Resolves trusted workflow policies and optional Grok Bot budget limits into `self.planning`
    /// and `budget`.
    ///
    /// # Errors
    /// Returns [`RunError`] if `workflows.toml` cannot be read or fails validation.
    pub fn configure_workflow_policies(
        &mut self,
        budget: &mut BudgetPolicy,
    ) -> Result<(), RunError> {
        if let Some(config) = &self.dispatch {
            let (mut webhook_routing, self_update) =
                config.configure_all_policies(&mut self.planning, budget)?;
            webhook_routing.default_webhook.clone_from(&self.webhook);
            webhook_routing.config_dir.clone_from(&self.config_dir);
            self.webhook_routing = webhook_routing;
            self.self_update = self_update;
        } else if let Some(config_dir) = self.config_dir.as_deref() {
            let (mut webhook_routing, self_update, provider_pools) =
                load_optional_workflow_config(config_dir, budget)?;
            webhook_routing.default_webhook.clone_from(&self.webhook);
            webhook_routing.config_dir.clone_from(&self.config_dir);
            self.webhook_routing = webhook_routing;
            self.self_update = self_update;
            merge_provider_pools(&mut self.planning.provider_pools, &provider_pools);
        }
        Ok(())
    }

    /// Collects the repositories and worktree roots configured for the active supervisor context.
    #[must_use]
    pub fn blocked_scope(&self) -> BlockedScope {
        let mut scope = BlockedScope::default();
        for repo in self.github_repos.iter().chain(&self.bitbucket_repos) {
            if let Ok(parsed) = RepositoryId::parse(repo) {
                scope.repositories.insert(parsed);
            }
        }
        scope
            .repositories
            .extend(self.planning.repositories.keys().cloned());
        scope
            .repositories
            .extend(self.planning.workflow_resolutions.keys().cloned());
        for targets in self.planning.linear_targets.values() {
            scope.repositories.extend(targets.iter().cloned());
        }
        if let Some(dispatch) = &self.dispatch {
            for (repo, checkout) in &dispatch.repositories {
                scope.repositories.insert(repo.clone());
                scope.worktrees.insert(checkout.clone());
            }
        }
        let active_context = self
            .dispatch
            .as_ref()
            .map(|dispatch| dispatch.context.as_str())
            .or(self.webhook_routing.active_context.as_deref());
        if let Some(context) = active_context {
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
        scope
    }
}

fn parse_sources_toml(path: &Path, body: &str) -> Result<RunSources, RunError> {
    let mut sources: RunSources = toml::from_str(body).map_err(|error| RunError::SourceConfig {
        message: format!("{}: {error}", path.display()),
    })?;
    if has_explicit_new_starts_per_pass(body) {
        sources.planning.new_starts_per_pass_origin = Some("planning.caps".to_owned());
    }
    Ok(sources)
}

fn has_explicit_new_starts_per_pass(body: &str) -> bool {
    toml::from_str::<toml::Value>(body).is_ok_and(|value| {
        value
            .get("planning")
            .and_then(|planning| planning.get("caps"))
            .and_then(|caps| caps.get("new_starts_per_pass"))
            .is_some()
    })
}

fn is_json_config_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
}

fn parent_dir(path: &Path) -> Option<PathBuf> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            parent.to_path_buf()
        }
    })
}

type OptionalWorkflowLoad = (
    WebhookRoutingConfig,
    Option<SelfUpdateConfig>,
    std::collections::BTreeMap<String, agent_supervisor_domain::ProviderPoolPolicy>,
);

pub(super) fn merge_provider_pools(
    target: &mut std::collections::BTreeMap<String, agent_supervisor_domain::ProviderPoolPolicy>,
    source: &std::collections::BTreeMap<String, agent_supervisor_domain::ProviderPoolPolicy>,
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
                if incoming.quota == agent_supervisor_domain::ProviderPoolQuota::None {
                    existing.quota = incoming.quota;
                }
            }
            None => {
                target.insert(pool.clone(), *incoming);
            }
        }
    }
}

fn load_optional_workflow_config(
    config_dir: &Path,
    budget: &mut BudgetPolicy,
) -> Result<OptionalWorkflowLoad, RunError> {
    let workflow_path = config_dir.join("workflows.toml");
    match fs::symlink_metadata(&workflow_path) {
        Ok(_) => {
            let loaded =
                WorkflowConfig::load(config_dir).map_err(|failure| RunError::SourceConfig {
                    message: failure.to_string(),
                })?;
            if let Some(limit) = loaded.max_grok_bot_usage_percent() {
                *budget = budget
                    .with_max_grok_bot_usage_percent(limit)
                    .map_err(RunError::Budget)?;
            }
            let self_update = loaded
                .self_update()
                .filter(|config| config.enabled)
                .cloned();
            Ok((
                WebhookRoutingConfig::from_workflow_config(&loaded, None)
                    .with_workflow_config_dir(config_dir.to_path_buf()),
                self_update,
                loaded.provider_pools().clone(),
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((
            WebhookRoutingConfig::default(),
            None,
            std::collections::BTreeMap::new(),
        )),
        Err(error) => Err(RunError::SourceConfig {
            message: format!("cannot inspect {}: {error}", workflow_path.display()),
        }),
    }
}
