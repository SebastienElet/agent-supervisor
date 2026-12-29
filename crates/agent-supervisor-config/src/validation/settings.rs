use super::{
    super::{
        ConfigError, ResolvedWorkflowConfig, ReviewYieldPolicy, WorkflowConfig, fail,
        model::Settings, resolve::apply,
    },
    unique, validate_caps,
};

pub(super) fn validate_settings(
    config: &WorkflowConfig,
    settings: &Settings,
    exact_bot: bool,
) -> Result<(), ConfigError> {
    validate_review_settings(config, settings, exact_bot)?;
    validate_permissions(config, settings, exact_bot)?;
    validate_workflow_references(config, settings)?;
    for (workflow_name, steps) in &settings.steps {
        for (step_name, patch) in steps {
            super::super::workflow::validate_step_profiles(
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
        review_yield: ReviewYieldPolicy::Disabled,
    };
    apply(&mut resolved, &mut Vec::new(), settings)?;
    validate_resolved(config, &resolved)
}

fn validate_review_settings(
    config: &WorkflowConfig,
    settings: &Settings,
    exact_bot: bool,
) -> Result<(), ConfigError> {
    let Some(review) = &settings.review else {
        return Ok(());
    };
    if !exact_bot {
        return fail("review requires an exact repository and bot opt-in");
    }
    if !config.document.workflows.contains_key(&review.workflow) {
        return fail(format!(
            "review references unknown workflow {:?}",
            review.workflow
        ));
    }
    let invalid_review = review.reviewer.trim().is_empty()
        || !review.checkout.is_absolute()
        || !review.agent_home.is_absolute()
        || review
            .tests
            .first()
            .is_none_or(|command| command.trim().is_empty());
    if invalid_review {
        return fail(
            "review requires a workflow name, reviewer ID, absolute checkout and agent_home, and a test command",
        );
    }
    Ok(())
}

fn validate_permissions(
    config: &WorkflowConfig,
    settings: &Settings,
    exact_bot: bool,
) -> Result<(), ConfigError> {
    let Some(permissions) = &settings.permissions else {
        return Ok(());
    };
    unique(permissions, "permission")?;
    if !permissions.is_empty() && !exact_bot {
        return fail(
            "sensitive permissions require an exact repository and exact declared bot identity; generic grants are forbidden",
        );
    }
    if let Some(prohibited) = permissions
        .iter()
        .find(|permission| config.document.prohibited.contains(*permission))
    {
        return fail(format!("permission {prohibited:?} is prohibited globally"));
    }
    Ok(())
}

fn validate_workflow_references(
    config: &WorkflowConfig,
    settings: &Settings,
) -> Result<(), ConfigError> {
    let Some(names) = &settings.workflows else {
        return Ok(());
    };
    unique(names, "workflow reference")?;
    if let Some(unknown) = names
        .iter()
        .find(|name| !config.document.workflows.contains_key(*name))
    {
        return fail(format!("unknown workflow reference {unknown:?}"));
    }
    Ok(())
}

pub(crate) fn validate_resolved(
    config: &WorkflowConfig,
    resolved: &ResolvedWorkflowConfig,
) -> Result<(), ConfigError> {
    validate_caps(resolved.caps, config.document.effective_caps())?;
    for (name, workflow) in &resolved.workflows {
        super::super::workflow::validate(config, name, workflow)?;
    }
    Ok(())
}
