use std::collections::BTreeMap;

use agent_supervisor_config::{SelfUpdateConfig, WorkflowConfig, WorkflowForge};
use agent_supervisor_planning::budget::BudgetPolicy;

use crate::{plan::PlanPolicy, run::RunError, webhook::WebhookRoutingConfig};

use super::{DispatchConfig, error};

impl DispatchConfig {
    /// Applies resolved step priorities and capacity limits to the common queue.
    ///
    /// # Errors
    /// Returns trusted configuration or scope resolution errors.
    pub fn configure_policy(&self, policy: &mut PlanPolicy) -> Result<(), RunError> {
        let loaded = self.load_config()?;
        self.apply_policy(&loaded, policy)
    }

    /// Applies resolved planning policy and optional global budget settings from `config.toml`.
    ///
    /// # Errors
    /// Returns trusted configuration, scope resolution or budget validation errors.
    pub fn configure_policies(
        &self,
        policy: &mut PlanPolicy,
        budget: &mut BudgetPolicy,
    ) -> Result<WebhookRoutingConfig, RunError> {
        self.configure_all_policies(policy, budget)
            .map(|(webhook_routing, _)| webhook_routing)
    }

    pub(crate) fn configure_all_policies(
        &self,
        policy: &mut PlanPolicy,
        budget: &mut BudgetPolicy,
    ) -> Result<(WebhookRoutingConfig, Option<SelfUpdateConfig>), RunError> {
        let loaded = self.load_config()?;
        self.configure_from_loaded(&loaded, policy, budget)
    }

    pub(crate) fn configure_from_loaded(
        &self,
        loaded: &WorkflowConfig,
        policy: &mut PlanPolicy,
        budget: &mut BudgetPolicy,
    ) -> Result<(WebhookRoutingConfig, Option<SelfUpdateConfig>), RunError> {
        self.apply_policy(loaded, policy)?;
        if let Some(limit) = loaded.max_grok_bot_usage_percent() {
            *budget = budget
                .with_max_grok_bot_usage_percent(limit)
                .map_err(RunError::Budget)?;
        }
        let self_update = loaded
            .self_update()
            .filter(|config| config.enabled)
            .cloned();
        let active_context = single_context(&self.repositories);
        Ok((
            WebhookRoutingConfig::from_workflow_config(loaded, active_context)
                .with_workflow_config_dir(self.config_dir.clone()),
            self_update,
        ))
    }

    pub(crate) fn apply_policy(
        &self,
        loaded: &WorkflowConfig,
        policy: &mut PlanPolicy,
    ) -> Result<(), RunError> {
        policy.workflow_resolutions.clear();
        crate::run::sources::merge_provider_pools(
            &mut policy.provider_pools,
            loaded.provider_pools(),
        );
        let planning_cap = policy.explicit_planning_new_starts_per_pass();
        let mut workflow_cap: Option<(usize, String)> = None;
        for (repository, entry) in &self.repositories {
            let resolution = loaded
                .resolve_with_origins(
                    &entry.context,
                    WorkflowForge::Github,
                    repository.as_str(),
                    entry.bot.as_deref(),
                )
                .map_err(|failure| error(failure.to_string()))?;
            let resolved = &resolution.resolved;
            policy
                .workflow_resolutions
                .insert(repository.clone(), resolution.clone());
            let mut priorities = BTreeMap::<String, i64>::new();
            for step in resolved
                .workflows
                .values()
                .flat_map(|workflow| workflow.steps.values())
            {
                for trigger in step.on.iter().flatten() {
                    let priority = priorities.entry(trigger.clone()).or_insert(i64::MIN);
                    *priority = (*priority).max(step.priority.unwrap_or(0));
                }
            }
            for workflow in resolved.workflows.values() {
                for step in workflow.steps.values() {
                    for (event, target) in &step.next {
                        if let Some(destination) = workflow.steps.get(target) {
                            let priority = priorities.entry(event.clone()).or_insert(i64::MIN);
                            *priority = (*priority).max(destination.priority.unwrap_or(0));
                        }
                    }
                }
            }
            policy
                .workflow_priorities
                .insert(repository.clone(), priorities);
            policy.caps.active_agents = policy.caps.active_agents.min(resolved.caps.active_agents);
            policy.caps.open_tasks = policy.caps.open_tasks.min(resolved.caps.open_tasks);
            if let Some(field) = resolution.fields.get("caps.new_starts_per_pass")
                && field.winner != "default"
            {
                let value = resolved.caps.new_starts_per_pass;
                if workflow_cap
                    .as_ref()
                    .is_none_or(|(current, _)| value < *current)
                {
                    workflow_cap = Some((value, field.winner.clone()));
                }
            }
            if let Some(rule) = policy.repositories.get_mut(repository) {
                rule.active_cap = Some(
                    rule.active_cap
                        .unwrap_or(policy.caps.active_per_repo)
                        .min(resolved.caps.active_per_repo),
                );
            }
        }
        let resolved_cap = crate::plan::resolve_new_starts_per_pass(
            planning_cap,
            workflow_cap
                .as_ref()
                .map(|(value, origin)| (*value, origin.as_str())),
        );
        policy.caps.new_starts_per_pass = resolved_cap.value;
        policy.new_starts_per_pass_origin = Some(resolved_cap.origin);
        Ok(())
    }
}

fn single_context(
    repositories: &BTreeMap<agent_supervisor_domain::RepositoryId, super::DispatchRepository>,
) -> Option<String> {
    let mut contexts = repositories.values().map(|entry| entry.context.as_str());
    let first = contexts.next()?;
    contexts.all(|ctx| ctx == first).then(|| first.to_owned())
}
