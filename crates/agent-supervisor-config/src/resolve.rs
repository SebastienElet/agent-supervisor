use super::{
    ConfigError, ResolvedWorkflowConfig, WorkflowConfig, WorkflowForge, fail, model::Settings,
};

impl WorkflowConfig {
    pub(super) fn resolve_validated(
        &self,
        context: &str,
        forge: WorkflowForge,
        repository: &str,
        bot: Option<&str>,
    ) -> Result<ResolvedWorkflowConfig, ConfigError> {
        Ok(self.resolution(context, forge, repository, bot)?.resolved)
    }

    pub(super) fn resolution(
        &self,
        context_name: &str,
        forge: WorkflowForge,
        repository: &str,
        bot: Option<&str>,
    ) -> Result<super::WorkflowResolution, ConfigError> {
        let context = self
            .document
            .contexts
            .get(context_name)
            .ok_or_else(|| ConfigError(format!("unknown context {context_name:?}")))?;
        let repo = context
            .repositories
            .get(repository)
            .filter(|entry| entry.forge == forge)
            .ok_or_else(|| {
                ConfigError(format!(
                    "unknown repository {repository:?} in {context_name}/{forge:?}"
                ))
            })?;
        let known_bots = context.declared_bots_for(repo);
        if let Some(id) = bot
            && !known_bots.iter().any(|known| known == id)
        {
            return fail(format!(
                "unknown bot identity {bot:?} in {context_name}/{forge:?}"
            ));
        }
        let webhook = context.webhook.clone();
        let mut resolved = ResolvedWorkflowConfig {
            profiles: self.document.profiles.clone(),
            provider_pools: self.document.provider_pools.clone(),
            webhook: webhook.clone(),
            caps: self.document.effective_caps(),
            workflows: self.document.workflows.clone(),
            permissions: Vec::new(),
            review: None,
            forge_account: bot
                .or(repo.bot.as_deref())
                .or(context.bot.as_deref())
                .or(repo.user.as_deref())
                .map(str::to_owned),
            exclude_destination_branches: repo.exclude_destination_branches.clone(),
            ci_fix_only_own_pull_requests: repo.ci_fix_only_own_pull_requests,
            exclude_ci_check_keys: repo.exclude_ci_check_keys.clone(),
            review_yield: repo.review_yield,
        };
        let mut fields = super::provenance::initial(
            &resolved,
            &self.document.caps,
            &self.document.budget,
            self.document.self_update.as_ref(),
            &self.document.prohibited,
        )?;
        if let Some(destination) = webhook {
            fields.insert(
                "webhook".to_owned(),
                super::FieldResolution {
                    value: serde_json::Value::String(destination),
                    winner: format!("contexts.{context_name}"),
                },
            );
        }
        let mut selected = Vec::new();

        let defaults = self.document.defaults.as_settings();
        super::provenance::record(&mut fields, &defaults, "global.defaults")?;
        apply(&mut resolved, &mut selected, &defaults)?;

        let context_settings = context.as_settings();
        let context_winner = format!("contexts.{context_name}");
        super::provenance::record(&mut fields, &context_settings, &context_winner)?;
        apply(&mut resolved, &mut selected, &context_settings)?;

        if let Some((owner, _)) = repository.split_once('/')
            && let Some(owner_override) = context.owners.get(owner)
        {
            let owner_settings = owner_override.as_settings();
            let winner = format!("contexts.{context_name}.owners.{owner}");
            super::provenance::record(&mut fields, &owner_settings, &winner)?;
            apply(&mut resolved, &mut selected, &owner_settings)?;
        }

        let repo_settings = repo.as_settings();
        let repo_winner = format!("contexts.{context_name}.repositories.{repository}");
        record_review_yield(&mut fields, resolved.review_yield, &repo_winner);
        super::provenance::record(&mut fields, &repo_settings, &repo_winner)?;
        apply(&mut resolved, &mut selected, &repo_settings)?;

        if let Some(bot_id) = bot
            && let Some(bot_override) = repo.bots.get(bot_id)
        {
            let bot_settings = bot_override.as_settings();
            let winner = format!("contexts.{context_name}.repositories.{repository}.bots.{bot_id}");
            super::provenance::record(&mut fields, &bot_settings, &winner)?;
            apply(&mut resolved, &mut selected, &bot_settings)?;
        }

        resolved.workflows.retain(|name, _| selected.contains(name));
        super::validation::validate_resolved(self, &resolved)?;
        fields.retain(|field, _| {
            !field.starts_with("steps.")
                || resolved
                    .workflows
                    .keys()
                    .any(|name| field.starts_with(&format!("steps.{name}.")))
        });
        Ok(super::WorkflowResolution { resolved, fields })
    }
}

fn record_review_yield(
    fields: &mut std::collections::BTreeMap<String, super::FieldResolution>,
    policy: super::ReviewYieldPolicy,
    winner: &str,
) {
    if policy.is_enabled() {
        fields.insert(
            "review_yield".to_owned(),
            super::FieldResolution {
                value: serde_json::Value::String(policy.as_str().to_owned()),
                winner: winner.to_owned(),
            },
        );
    }
}

pub(crate) fn apply(
    resolved: &mut ResolvedWorkflowConfig,
    selected: &mut Vec<String>,
    settings: &Settings,
) -> Result<(), ConfigError> {
    settings.caps.apply(&mut resolved.caps);
    if let Some(names) = &settings.workflows {
        selected.clone_from(names);
    }
    if let Some(permissions) = &settings.permissions {
        resolved.permissions.clone_from(permissions);
    }
    if let Some(review) = &settings.review {
        resolved.review = Some(review.clone());
    }
    for (workflow_name, steps) in &settings.steps {
        let workflow = resolved
            .workflows
            .get_mut(workflow_name)
            .ok_or_else(|| ConfigError(format!("unknown workflow reference {workflow_name:?}")))?;
        for (name, patch) in steps {
            let step = workflow.steps.get_mut(name).ok_or_else(|| {
                ConfigError(format!("unknown step reference {workflow_name}.{name}"))
            })?;
            step.apply(patch);
        }
    }
    Ok(())
}
