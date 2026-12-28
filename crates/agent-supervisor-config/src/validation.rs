use std::{
    collections::{BTreeMap, BTreeSet},
    path::Component,
};

use agent_supervisor_planning::{CapacityCaps, RepositoryPolicy, budget::BudgetPolicy};

use super::{
    ConfigError, GithubLifecycleMode, ResolvedWorkflowConfig, WorkflowConfig, WorkflowForge, fail,
    model::Settings,
    resolve::apply,
    sources::{exact_repo, identifier, valid_bot_id},
};

pub fn validate(config: &WorkflowConfig) -> Result<(), ConfigError> {
    let document = &config.document;
    if document.version != 1 {
        return fail(format!(
            "unsupported config version {}; expected 1",
            document.version
        ));
    }
    let global_caps = document.effective_caps();
    validate_caps(global_caps, global_caps)?;
    if let Some(limit) = document.budget.max_grok_bot_usage_percent {
        BudgetPolicy::default()
            .with_max_grok_bot_usage_percent(limit)
            .map_err(|error| ConfigError(format!("config.toml: {error}")))?;
    }
    if let Some(checkout) = document
        .self_update
        .as_ref()
        .and_then(|self_update| self_update.checkout.as_ref())
        && (checkout.as_os_str().is_empty()
            || !checkout.is_absolute()
            || checkout
                .components()
                .any(|component| matches!(component, Component::ParentDir)))
    {
        return fail(
            "config.toml: self_update.checkout must be an absolute path without parent traversal",
        );
    }
    unique(&document.skills, "skill")?;
    unique(&document.prohibited, "prohibition")?;
    for (name, profile) in &document.profiles {
        super::profile::validate(config, name, profile)?;
    }
    for (name, pool_policy) in &document.provider_pools {
        agent_supervisor_domain::validate_pool_policy(
            name,
            pool_policy,
            Some(global_caps.active_agents),
        )
        .map_err(ConfigError)?;
    }
    super::webhook::validate_definitions(config)?;
    for (name, workflow) in &document.workflows {
        if !identifier(name) {
            return fail(format!("invalid workflow identity {name:?}"));
        }
        super::workflow::validate(config, name, workflow)?;
    }
    validate_settings(config, &document.defaults.as_settings(), false)?;
    validate_contexts(config)?;
    validate_runtime_sections(config)?;
    validate_all_resolutions(config)?;
    Ok(())
}

fn validate_contexts(config: &WorkflowConfig) -> Result<(), ConfigError> {
    let document = &config.document;
    let mut seen_repos: BTreeMap<String, &str> = BTreeMap::new();

    for (context_name, context) in &document.contexts {
        if !identifier(context_name) {
            return fail(format!("invalid source context {context_name:?}"));
        }
        if let Some(bot) = &context.bot
            && !valid_bot_id(bot)
        {
            return fail(format!("invalid bot identity {bot:?}"));
        }
        let mut seen_ctx_bots = BTreeSet::new();
        for bot in &context.bots {
            if !valid_bot_id(bot) || !seen_ctx_bots.insert(bot) {
                return fail(format!("invalid or duplicate bot identity {bot:?}"));
            }
        }
        validate_settings(config, &context.as_settings(), false)?;

        for (repo_name, repo) in &context.repositories {
            if !exact_repo(repo_name) {
                return fail(format!("invalid repository identity {repo_name:?}"));
            }
            if let Some(previous_context) =
                seen_repos.insert(repo_name.to_ascii_lowercase(), context_name.as_str())
            {
                if previous_context == context_name {
                    return fail(format!(
                        "duplicate repository identity {repo_name:?} in context {context_name:?}"
                    ));
                }
                return fail(format!(
                    "duplicate repository identity {repo_name:?} declared in multiple contexts ({previous_context:?} and {context_name:?}); each repository must resolve to exactly one context"
                ));
            }
            if let Some(checkout) = &repo.checkout
                && (checkout.as_os_str().is_empty()
                    || !checkout.is_absolute()
                    || checkout
                        .components()
                        .any(|component| matches!(component, Component::ParentDir)))
            {
                return fail(format!(
                    "repository {repo_name:?}: checkout must be an absolute path without parent traversal"
                ));
            }
            if repo.policy != RepositoryPolicy::Observe
                && repo.user.as_ref().is_none_or(|user| user.trim().is_empty())
            {
                return fail(format!(
                    "repository {repo_name:?}: dispatch policies require a non-empty user"
                ));
            }
            validate_repository_lifecycle_mode(config, repo_name, repo)?;
            if let Some(bot) = &repo.bot
                && !valid_bot_id(bot)
            {
                return fail(format!("invalid bot identity {bot:?}"));
            }
            validate_settings(config, &repo.as_settings(), false)?;
            for (bot_name, bot_override) in &repo.bots {
                if !valid_bot_id(bot_name) {
                    return fail(format!("invalid bot identity {bot_name:?}"));
                }
                validate_settings(config, &bot_override.as_settings(), true)?;
            }
        }

        for (owner, owner_override) in &context.owners {
            if !identifier(owner) {
                return fail(format!("invalid owner identity {owner:?}"));
            }
            let has_match = context.repositories.keys().any(|repo| {
                repo.split_once('/')
                    .is_some_and(|(candidate, _)| candidate == owner)
            });
            if !has_match {
                return fail(format!(
                    "unknown owner reference {owner:?} in context {context_name:?}"
                ));
            }
            validate_settings(config, &owner_override.as_settings(), false)?;
        }
    }

    if let Some(linear) = &document.linear
        && !linear.discover
        && linear.team.is_none()
        && (linear.workspace.is_some() || linear.assignee_id.is_some())
    {
        return fail("Linear workspace and assignee require a Linear team");
    }
    Ok(())
}

fn validate_repository_lifecycle_mode(
    config: &WorkflowConfig,
    repo_name: &str,
    repo: &super::RepositoryConfig,
) -> Result<(), ConfigError> {
    let lifecycle_mode = config.github_lifecycle_mode(repo_name);
    if lifecycle_mode.is_legacy() {
        return Ok(());
    }
    if repo.forge != WorkflowForge::Github {
        return fail(format!(
            "repository {repo_name:?}: lifecycle_mode {:?} is only supported for GitHub repositories",
            lifecycle_mode.as_str()
        ));
    }
    if lifecycle_mode == GithubLifecycleMode::Pilot && repo.checkout.is_none() {
        return fail(format!(
            "repository {repo_name:?}: lifecycle_mode \"pilot\" requires a configured checkout"
        ));
    }
    Ok(())
}

fn validate_runtime_sections(config: &WorkflowConfig) -> Result<(), ConfigError> {
    let document = &config.document;
    if let Some(bitbucket) = &document.bitbucket {
        if let Some(context) = &bitbucket.bkt_context
            && context.trim().is_empty()
        {
            return fail("bitbucket.bkt_context must not be empty");
        }
        if bitbucket.poll_interval_secs.is_some()
            || bitbucket.requests_per_hour.is_some()
            || bitbucket.max_requests_per_pass.is_some()
        {
            let interval = bitbucket.poll_interval_secs.unwrap_or(600);
            let requests_per_hour = bitbucket.requests_per_hour.unwrap_or(1000);
            let max_requests_per_pass = bitbucket.max_requests_per_pass.unwrap_or(166);
            if interval == 0
                || requests_per_hour == 0
                || max_requests_per_pass == 0
                || requests_per_hour > 1000
                || u128::from(max_requests_per_pass) * 3600
                    > u128::from(interval) * u128::from(requests_per_hour)
            {
                return fail("polling interval and request budget must fit the hourly quota");
            }
        }
    }
    document
        .session_events
        .validate()
        .map_err(|error| ConfigError(error.to_string()))?;
    Ok(())
}

fn validate_all_resolutions(config: &WorkflowConfig) -> Result<(), ConfigError> {
    for (context_name, context) in &config.document.contexts {
        for (repo_name, repo) in &context.repositories {
            config.resolve_validated(context_name, repo.forge, repo_name, None)?;
            for bot in context.declared_bots_for(repo) {
                config.resolve_validated(context_name, repo.forge, repo_name, Some(&bot))?;
            }
        }
    }
    Ok(())
}

fn validate_settings(
    config: &WorkflowConfig,
    settings: &Settings,
    exact_bot: bool,
) -> Result<(), ConfigError> {
    if let Some(settings) = &settings.review {
        if !exact_bot {
            return fail("review requires an exact repository and bot opt-in");
        }
        if !config.document.workflows.contains_key(&settings.workflow) {
            return fail(format!(
                "review references unknown workflow {:?}",
                settings.workflow
            ));
        }
        if settings.reviewer.trim().is_empty()
            || !settings.checkout.is_absolute()
            || !settings.agent_home.is_absolute()
            || settings
                .tests
                .first()
                .is_none_or(|command| command.trim().is_empty())
        {
            return fail(
                "review requires a workflow name, reviewer ID, absolute checkout and agent_home, and a test command",
            );
        }
    }
    if let Some(permissions) = &settings.permissions {
        unique(permissions, "permission")?;
        if !permissions.is_empty() && !exact_bot {
            return fail(
                "sensitive permissions require an exact repository and exact declared bot identity; generic grants are forbidden",
            );
        }
        for permission in permissions {
            if config.document.prohibited.contains(permission) {
                return fail(format!("permission {permission:?} is prohibited globally"));
            }
        }
    }
    if let Some(names) = &settings.workflows {
        unique(names, "workflow reference")?;
        for name in names {
            if !config.document.workflows.contains_key(name) {
                return fail(format!("unknown workflow reference {name:?}"));
            }
        }
    }
    for (workflow_name, steps) in &settings.steps {
        for (step_name, patch) in steps {
            super::workflow::validate_step_profiles(
                config,
                &format!("workflow {workflow_name} step {step_name}"),
                patch,
                false,
            )?;
        }
    }
    let mut resolved = ResolvedWorkflowConfig {
        profiles: config.document.profiles.clone(),
        provider_pools: config.document.provider_pools.clone(),
        webhook: None,
        caps: config.document.effective_caps(),
        workflows: config.document.workflows.clone(),
        permissions: Vec::new(),
        review: None,
        forge_account: None,
        exclude_destination_branches: Vec::new(),
        ci_fix_only_own_pull_requests: false,
        exclude_ci_check_keys: Vec::new(),
    };
    apply(&mut resolved, &mut Vec::new(), settings)?;
    validate_resolved(config, &resolved)
}

pub fn validate_resolved(
    config: &WorkflowConfig,
    resolved: &ResolvedWorkflowConfig,
) -> Result<(), ConfigError> {
    validate_caps(resolved.caps, config.document.effective_caps())?;
    for (name, workflow) in &resolved.workflows {
        super::workflow::validate(config, name, workflow)?;
    }
    Ok(())
}

fn validate_caps(caps: CapacityCaps, hard: CapacityCaps) -> Result<(), ConfigError> {
    for (name, value, limit) in [
        ("active_agents", caps.active_agents, hard.active_agents),
        ("open_tasks", caps.open_tasks, hard.open_tasks),
        (
            "active_per_repo",
            caps.active_per_repo,
            hard.active_per_repo,
        ),
        (
            "new_starts_per_pass",
            caps.new_starts_per_pass,
            hard.new_starts_per_pass,
        ),
    ] {
        if value == 0 || value > limit {
            return fail(format!(
                "cap {name} must be positive and cannot exceed global hard cap {limit} (got {value})"
            ));
        }
    }
    Ok(())
}

pub fn unique<T: Ord + std::fmt::Debug>(values: &[T], kind: &str) -> Result<(), ConfigError> {
    let mut seen = BTreeSet::new();
    for value in values {
        if !seen.insert(value) {
            return fail(format!("duplicate {kind} {value:?}"));
        }
    }
    Ok(())
}
