use std::time::Duration;

use agent_supervisor_collect::{
    bitbucket::{
        BitbucketConfig, BktCliTransport, DEFAULT_MAX_REQUESTS_PER_PASS,
        DEFAULT_POLL_INTERVAL_SECS, DEFAULT_REQUESTS_PER_HOUR,
    },
    github::{DigestConfig, GhCliTransport, GithubRepo},
    linear::LinearCliTransport,
};
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_runtime::{
    run::{
        AdapterSource, BitbucketAdapterSource, DisabledWakeupDispatcher, GithubAdapterSource,
        LinearAdapterSource, RunError, WakeupDispatcher,
        dispatch::{SystemDispatchCommand, WorkflowDispatcher},
        sources::{RunSources, SourceOverrides},
    },
    self_update::{DEFAULT_BUILD_TIMEOUT_SECS, SelfUpdateRunConfig},
    webhook::RoutedWebhookDispatcher,
};
use agent_supervisor_store::store::{RunMode, StateStore};

use super::RunArgs;

pub(super) fn build_dispatcher(
    args: &RunArgs,
    sources: &RunSources,
    mode: RunMode,
    preview: bool,
) -> Result<Box<dyn WakeupDispatcher>, RunError> {
    let base: Box<dyn WakeupDispatcher> = if preview || args.delivery.observation_only {
        Box::new(DisabledWakeupDispatcher)
    } else {
        Box::new(
            RoutedWebhookDispatcher::from_env_for_mode(
                mode,
                Duration::from_secs(args.timeout_secs),
                sources.webhook_routing.clone(),
            )
            .map_err(|err| RunError::WakeupDispatch {
                message: err.to_string(),
            })?,
        )
    };
    if let Some(config) = sources
        .dispatch
        .clone()
        .filter(|_| !preview && !args.delivery.observation_only)
    {
        Ok(Box::new(WorkflowDispatcher {
            config,
            commands: SystemDispatchCommand {
                timeout: Duration::from_secs(args.timeout_secs.max(12)),
            },
            notifications: base,
        }))
    } else {
        Ok(base)
    }
}

pub(super) fn self_update_config(
    args: &RunArgs,
    sources: &RunSources,
    config: &agent_supervisor_config::SelfUpdateConfig,
) -> SelfUpdateRunConfig {
    SelfUpdateRunConfig {
        checkout: config.checkout.clone(),
        current_exe: std::env::current_exe().ok(),
        config_dir: sources.config_dir.clone(),
        git_timeout: Duration::from_secs(args.timeout_secs),
        build_timeout: Duration::from_secs(DEFAULT_BUILD_TIMEOUT_SECS),
    }
}

pub(super) fn build_adapters(
    args: &RunArgs,
    sources: &RunSources,
) -> Result<Vec<Box<dyn AdapterSource>>, RunError> {
    let mut adapters: Vec<Box<dyn AdapterSource>> = Vec::new();
    if let Some(config) = sources.linear_config()? {
        adapters.push(Box::new(LinearAdapterSource::new(
            config,
            LinearCliTransport::new(Duration::from_secs(args.timeout_secs))
                .with_bitbucket_context(sources.bitbucket.bkt_context.clone()),
        )));
    }
    if !sources.github_repos.is_empty() {
        let repos = sources
            .github_repos
            .iter()
            .map(|raw| GithubRepo::parse(raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Digest)?;
        let config = DigestConfig::new(repos)
            .map_err(RunError::Digest)?
            .with_include_issues(!args.no_issues)
            .with_min_remaining_percent(args.min_remaining_percent)
            .map_err(RunError::Digest)?;
        adapters.push(Box::new(GithubAdapterSource::new(
            config,
            GhCliTransport::new(Duration::from_secs(args.timeout_secs)),
        )));
    }
    if !sources.bitbucket_repos.is_empty() || sources.bitbucket_discover {
        let repositories = sources
            .bitbucket_repos
            .iter()
            .map(|name| RepositoryId::parse(name.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Validation)?;
        let config = BitbucketConfig::cloud_sources(repositories, sources.bitbucket_discover)
            .and_then(|config| {
                config.with_polling(
                    sources
                        .bitbucket
                        .poll_interval_secs
                        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
                    sources
                        .bitbucket
                        .requests_per_hour
                        .unwrap_or(DEFAULT_REQUESTS_PER_HOUR),
                    sources
                        .bitbucket
                        .max_requests_per_pass
                        .unwrap_or(DEFAULT_MAX_REQUESTS_PER_PASS),
                )
            })
            .map_err(RunError::Bitbucket)?;
        let review_repositories = sources
            .planning
            .repositories
            .keys()
            .filter(|repository| sources.planning.requested_reviewer(repository).is_some())
            .cloned()
            .collect();
        let config = config.with_review_repositories(review_repositories);
        adapters.push(Box::new(BitbucketAdapterSource::new(
            config,
            BktCliTransport::new(
                Duration::from_secs(args.timeout_secs),
                sources.bitbucket.bkt_context.clone(),
            ),
        )));
    }

    Ok(adapters)
}

pub(super) fn source_overrides(args: &RunArgs) -> SourceOverrides {
    SourceOverrides {
        config: args.config.clone(),
        repos: args.repos.clone(),
        bitbucket_repos: args.bitbucket.bitbucket_repos.clone(),
        bitbucket_discover: args.bitbucket.bitbucket_discover,
        bitbucket_bkt_context: args.bitbucket.bkt_context.clone(),
        bitbucket_poll_interval_secs: args.bitbucket.poll_interval_secs,
        bitbucket_requests_per_hour: args.bitbucket.requests_per_hour,
        bitbucket_max_requests_per_pass: args.bitbucket.max_requests_per_pass,
        linear_team: args.linear_team.clone(),
        linear_workspace: args.linear_workspace.clone(),
        linear_assignee_id: args.linear_assignee_id.clone(),
    }
}

pub(super) fn state_store(args: &RunArgs, mode: RunMode) -> Result<StateStore, RunError> {
    args.state_dir.as_ref().map_or_else(
        || StateStore::default_for_mode(mode).map_err(RunError::Store),
        |root| Ok(StateStore::new(root, mode)),
    )
}
