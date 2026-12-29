mod contexts;
mod settings;

use std::{
    collections::BTreeSet,
    path::{Component, Path},
};

use agent_supervisor_planning::{CapacityCaps, budget::BudgetPolicy};

use super::{ConfigError, WorkflowConfig, fail, sources::identifier};

pub use settings::validate_resolved;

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
        && !is_valid_checkout_path(checkout)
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
    settings::validate_settings(config, &document.defaults.as_settings(), false)?;
    contexts::validate_contexts(config)?;
    validate_runtime_sections(config)?;
    validate_all_resolutions(config)
}

fn is_valid_checkout_path(checkout: &Path) -> bool {
    !checkout.as_os_str().is_empty()
        && checkout.is_absolute()
        && !checkout
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

fn validate_runtime_sections(config: &WorkflowConfig) -> Result<(), ConfigError> {
    let Some(bitbucket) = &config.document.bitbucket else {
        return Ok(());
    };
    if bitbucket
        .bkt_context
        .as_deref()
        .is_some_and(|context| context.trim().is_empty())
    {
        return fail("bitbucket.bkt_context must not be empty");
    }
    let has_budget_setting = [
        bitbucket.poll_interval_secs.is_some(),
        bitbucket.requests_per_hour.is_some(),
        bitbucket.max_requests_per_pass.is_some(),
    ]
    .into_iter()
    .any(std::convert::identity);
    if !has_budget_setting {
        return Ok(());
    }
    let interval = bitbucket.poll_interval_secs.unwrap_or(600);
    let requests_per_hour = bitbucket.requests_per_hour.unwrap_or(1000);
    let max_requests_per_pass = bitbucket.max_requests_per_pass.unwrap_or(166);
    let invalid_quota = [
        interval == 0,
        requests_per_hour == 0,
        max_requests_per_pass == 0,
        requests_per_hour > 1000,
        u128::from(max_requests_per_pass) * 3600
            > u128::from(interval) * u128::from(requests_per_hour),
    ]
    .into_iter()
    .any(std::convert::identity);
    if invalid_quota {
        return fail("polling interval and request budget must fit the hourly quota");
    }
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
