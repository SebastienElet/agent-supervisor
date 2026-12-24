use std::{collections::BTreeSet, path::Component};

use agent_supervisor_planning::{CapacityCaps, budget::BudgetPolicy};

use super::{
    ConfigError, ResolvedWorkflowConfig, WorkflowConfig, fail,
    model::Settings,
    resolve::{apply, matches_repo},
    sources::{exact_repo, identifier},
};

pub fn validate(config: &WorkflowConfig) -> Result<(), ConfigError> {
    let document = &config.document;
    if document.version != 1 {
        return fail(format!(
            "unsupported workflow version {}; expected 1",
            document.version
        ));
    }
    let global_caps = document.global.effective_caps();
    validate_caps(global_caps, global_caps)?;
    if let Some(limit) = document.global.budget.max_grok_bot_usage_percent {
        BudgetPolicy::default()
            .with_max_grok_bot_usage_percent(limit)
            .map_err(|error| ConfigError(format!("workflows.toml: {error}")))?;
    }
    if let Some(checkout) = document
        .global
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
            "workflows.toml: self_update.checkout must be an absolute path without parent traversal",
        );
    }
    unique(&document.skills, "skill")?;
    unique(&document.global.prohibited, "prohibition")?;
    if document.workflows.is_empty() {
        return fail("declare at least one workflow");
    }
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
    super::webhook::validate(config)?;
    for (name, workflow) in &document.workflows {
        if !identifier(name) {
            return fail(format!("invalid workflow identity {name:?}"));
        }
        super::workflow::validate(config, name, workflow)?;
    }
    validate_settings(config, &document.global.defaults, false)?;
    for (index, rule) in document.rules.iter().enumerate() {
        let scope = config
            .sources
            .contexts
            .get(&rule.context)
            .and_then(|forges| forges.get(&rule.forge))
            .ok_or_else(|| {
                ConfigError(format!(
                    "unknown context/forge {:?}/{:?}",
                    rule.context, rule.forge
                ))
            })?;
        let valid_selector = rule.repo == "*"
            || exact_repo(&rule.repo)
            || rule.repo.strip_suffix("/*").is_some_and(identifier);
        if !valid_selector {
            return fail(format!(
                "invalid repository wildcard/identity {:?}; use *, org/* or org/repo",
                rule.repo
            ));
        }
        if !scope
            .repos
            .iter()
            .any(|repo| matches_repo(&rule.repo, repo))
        {
            return fail(format!(
                "unknown repository reference {:?} in {}",
                rule.repo, rule.context
            ));
        }
        if rule
            .bot
            .as_ref()
            .is_some_and(|bot| !scope.bots.contains(bot))
        {
            return fail(format!("unknown bot identity {:?}", rule.bot));
        }
        for previous in document.rules.iter().take(index) {
            if previous.context == rule.context
                && previous.forge == rule.forge
                && previous.repo == rule.repo
                && (previous.bot.is_none() || rule.bot.is_none() || previous.bot == rule.bot)
            {
                return fail(format!(
                    "competing definitions at the same rank for {}/{:?}/{}",
                    rule.context, rule.forge, rule.repo
                ));
            }
        }
        validate_settings(
            config,
            &rule.config,
            exact_repo(&rule.repo) && rule.bot.is_some(),
        )?;
    }
    for (context, forges) in &config.sources.contexts {
        for (forge, scope) in forges {
            for repo in &scope.repos {
                config.resolve_validated(context, *forge, repo, None)?;
                for bot in &scope.bots {
                    config.resolve_validated(context, *forge, repo, Some(bot))?;
                }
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
            if config.document.global.prohibited.contains(permission) {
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
        caps: config.document.global.effective_caps(),
        workflows: config.document.workflows.clone(),
        permissions: Vec::new(),
        review: None,
    };
    apply(&mut resolved, &mut Vec::new(), settings)?;
    validate_resolved(config, &resolved)
}

pub fn validate_resolved(
    config: &WorkflowConfig,
    resolved: &ResolvedWorkflowConfig,
) -> Result<(), ConfigError> {
    validate_caps(resolved.caps, config.document.global.effective_caps())?;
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
