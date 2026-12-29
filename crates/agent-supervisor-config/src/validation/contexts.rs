use std::collections::{BTreeMap, BTreeSet};

use agent_supervisor_planning::RepositoryPolicy;

use super::{
    super::{
        ConfigError, ContextDefinition, GithubLifecycleMode, RepositoryConfig, WorkflowConfig,
        WorkflowForge, fail,
        sources::{exact_repo, identifier, valid_bot_id},
    },
    is_valid_checkout_path,
    settings::validate_settings,
};

pub(super) fn validate_contexts(config: &WorkflowConfig) -> Result<(), ConfigError> {
    let document = &config.document;
    let mut seen_repos: BTreeMap<String, &str> = BTreeMap::new();

    for (context_name, context) in &document.contexts {
        validate_context_header(config, context_name, context)?;
        for (repo_name, repo) in &context.repositories {
            validate_repository(config, context_name, repo_name, repo, &mut seen_repos)?;
        }
        validate_context_owners(config, context_name, context)?;
    }

    if let Some(linear) = &document.linear {
        if !linear.discover
            && linear.team.is_none()
            && (linear.workspace.is_some() || linear.assignee_id.is_some())
        {
            return fail("Linear workspace and assignee require a Linear team");
        }
        validate_linear_validation_labels(linear)?;
    }
    Ok(())
}

fn validate_linear_validation_labels(
    linear: &super::super::LinearSettings,
) -> Result<(), ConfigError> {
    let mut seen = BTreeSet::new();
    for label in &linear.post_merge_validation_labels {
        let trimmed = label.trim();
        if trimmed.is_empty() || trimmed != label {
            return fail(format!(
                "linear.post_merge_validation_labels: invalid label {label:?}"
            ));
        }
        let lower = trimmed.to_ascii_lowercase();
        if !seen.insert(lower.clone()) {
            return fail(format!(
                "linear.post_merge_validation_labels: duplicate label {label:?}"
            ));
        }
        if matches!(lower.as_str(), "no-agent" | "needs-design") || lower.starts_with("coord:") {
            return fail(format!(
                "linear.post_merge_validation_labels: reserved label {label:?} cannot request post-merge validation"
            ));
        }
        if linear
            .exclude_labels
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(trimmed))
        {
            return fail(format!(
                "linear.post_merge_validation_labels: label {label:?} conflicts with linear.exclude_labels"
            ));
        }
    }
    Ok(())
}

fn validate_context_header(
    config: &WorkflowConfig,
    context_name: &str,
    context: &ContextDefinition,
) -> Result<(), ConfigError> {
    if !identifier(context_name) {
        return fail(format!("invalid source context {context_name:?}"));
    }
    if context.bot.as_deref().is_some_and(|bot| !valid_bot_id(bot)) {
        return fail(format!(
            "invalid bot identity {:?}",
            context.bot.as_deref().unwrap_or_default()
        ));
    }
    let mut seen_ctx_bots = BTreeSet::new();
    for bot in &context.bots {
        if !valid_bot_id(bot) || !seen_ctx_bots.insert(bot) {
            return fail(format!("invalid or duplicate bot identity {bot:?}"));
        }
    }
    validate_settings(config, &context.as_settings(), false)
}

fn validate_repository<'a>(
    config: &WorkflowConfig,
    context_name: &'a str,
    repo_name: &str,
    repo: &RepositoryConfig,
    seen_repos: &mut BTreeMap<String, &'a str>,
) -> Result<(), ConfigError> {
    if !exact_repo(repo_name) {
        return fail(format!("invalid repository identity {repo_name:?}"));
    }
    if let Some(previous_context) = seen_repos.insert(repo_name.to_ascii_lowercase(), context_name)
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
    if repo
        .checkout
        .as_deref()
        .is_some_and(|checkout| !is_valid_checkout_path(checkout))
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
    Ok(())
}

fn validate_context_owners(
    config: &WorkflowConfig,
    context_name: &str,
    context: &ContextDefinition,
) -> Result<(), ConfigError> {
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
    Ok(())
}

fn validate_repository_lifecycle_mode(
    config: &WorkflowConfig,
    repo_name: &str,
    repo: &RepositoryConfig,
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
