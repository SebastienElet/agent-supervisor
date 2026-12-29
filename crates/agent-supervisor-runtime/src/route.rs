use agent_supervisor_config::Step;
use agent_supervisor_process::route::{CodexbarRunner, RouteDecision, route_with_provider_pools};

use crate::plan::PlanPolicy;

#[must_use]
pub(crate) fn route_for_policy(runner: &dyn CodexbarRunner, policy: &PlanPolicy) -> RouteDecision {
    route_with_provider_pools(runner, |pool| {
        policy.workflow_resolutions.values().any(|resolution| {
            resolution
                .resolved
                .workflows
                .values()
                .flat_map(|workflow| workflow.steps.values())
                .flat_map(Step::profile_names)
                .filter_map(|name| resolution.resolved.profiles.get(name))
                .any(|profile| profile.provider_pool == pool)
        })
    })
}
