use std::collections::BTreeMap;

use crate::{
    config::{Forge, WorkflowConfig},
    plan::PlanPolicy,
    run::RunError,
};

use super::{DispatchConfig, error};

impl DispatchConfig {
    /// Applies resolved step priorities and capacity limits to the common queue.
    ///
    /// # Errors
    /// Returns trusted configuration or scope resolution errors.
    pub fn configure_policy(&self, policy: &mut PlanPolicy) -> Result<(), RunError> {
        let loaded =
            WorkflowConfig::load(&self.config_dir).map_err(|failure| error(failure.to_string()))?;
        policy.profile_workflows.clear();
        for repository in self.repositories.keys() {
            let resolution = loaded
                .resolve_with_origins(
                    &self.context,
                    Forge::Github,
                    repository.as_str(),
                    self.bot.as_deref(),
                )
                .map_err(|failure| error(failure.to_string()))?;
            let resolved = &resolution.resolved;
            if resolved
                .workflows
                .values()
                .flat_map(|workflow| workflow.steps.values())
                .any(|step| step.profile.is_some())
            {
                policy
                    .profile_workflows
                    .insert(repository.clone(), resolution.clone());
            }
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
            policy.caps.new_starts_per_pass = 1;
            if let Some(rule) = policy.repositories.get_mut(repository) {
                rule.active_cap = Some(
                    rule.active_cap
                        .unwrap_or(policy.caps.active_per_repo)
                        .min(resolved.caps.active_per_repo),
                );
            }
        }
        Ok(())
    }
}
