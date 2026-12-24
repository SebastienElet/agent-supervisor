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
        context: &str,
        forge: WorkflowForge,
        repository: &str,
        bot: Option<&str>,
    ) -> Result<super::WorkflowResolution, ConfigError> {
        let scope = self
            .sources
            .contexts
            .get(context)
            .and_then(|forges| forges.get(&forge))
            .ok_or_else(|| ConfigError(format!("unknown context/forge {context:?}/{forge:?}")))?;
        if !scope.repos.iter().any(|repo| repo == repository) {
            return fail(format!(
                "unknown repository {repository:?} in {context}/{forge:?}"
            ));
        }
        if bot.is_some_and(|id| !scope.bots.iter().any(|known| known == id)) {
            return fail(format!(
                "unknown bot identity {bot:?} in {context}/{forge:?}"
            ));
        }
        let webhook = self
            .document
            .contexts
            .get(context)
            .and_then(|settings| settings.webhook.clone());
        let mut resolved = ResolvedWorkflowConfig {
            profiles: self.document.profiles.clone(),
            provider_pools: self.document.provider_pools.clone(),
            webhook: webhook.clone(),
            caps: self.document.global.effective_caps(),
            workflows: self.document.workflows.clone(),
            permissions: Vec::new(),
            review: None,
        };
        let mut fields = super::provenance::initial(
            &resolved,
            &self.document.global.caps,
            &self.document.global.budget,
            self.document.global.self_update.as_ref(),
            &self.document.global.prohibited,
        )?;
        if let Some(destination) = webhook {
            fields.insert(
                "webhook".to_owned(),
                super::FieldResolution {
                    value: serde_json::Value::String(destination),
                    winner: format!("contexts.{context}"),
                },
            );
        }
        let mut selected = Vec::new();
        super::provenance::record(
            &mut fields,
            &self.document.global.defaults,
            "global.defaults",
        )?;
        apply(&mut resolved, &mut selected, &self.document.global.defaults)?;
        let mut rules: Vec<_> = self
            .document
            .rules
            .iter()
            .filter(|rule| {
                rule.context == context
                    && rule.forge == forge
                    && matches_repo(&rule.repo, repository)
                    && rule.bot.as_deref().is_none_or(|id| Some(id) == bot)
            })
            .collect();
        rules.sort_by_key(|rule| rank(&rule.repo));
        for rule in rules {
            let winner = format!(
                "{} / {:?} / {}{}",
                rule.context,
                rule.forge,
                rule.repo,
                rule.bot
                    .as_ref()
                    .map_or_else(String::new, |bot| format!(" / {bot}"))
            );
            super::provenance::record(&mut fields, &rule.config, &winner)?;
            apply(&mut resolved, &mut selected, &rule.config)?;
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

pub fn rank(selector: &str) -> u8 {
    if selector == "*" {
        1
    } else if selector.ends_with("/*") {
        2
    } else {
        3
    }
}

pub fn matches_repo(selector: &str, repo: &str) -> bool {
    selector == "*"
        || selector == repo
        || selector.strip_suffix("/*").is_some_and(|owner| {
            repo.split_once('/')
                .is_some_and(|(candidate, _)| candidate == owner)
        })
}

pub fn apply(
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
