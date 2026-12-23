use std::{
    io::{self, Write},
    process::ExitCode,
};

pub use agent_supervisor_process::route::*;

pub(crate) fn route_for_policy(
    runner: &dyn CodexbarRunner,
    policy: &crate::plan::PlanPolicy,
) -> RouteDecision {
    route_with_provider_pools(runner, |pool| {
        policy.workflow_resolutions.values().any(|resolution| {
            resolution
                .resolved
                .workflows
                .values()
                .flat_map(|workflow| workflow.steps.values())
                .flat_map(crate::config::Step::profile_names)
                .filter_map(|name| resolution.resolved.profiles.get(name))
                .any(|profile| profile.provider_pool == pool)
        })
    })
}

#[must_use]
pub fn run_cli(json: bool) -> ExitCode {
    let decision = route_default();
    let mut stdout = io::stdout().lock();
    let write_result = if json {
        match serde_json::to_string(&decision) {
            Ok(serialized) => writeln!(stdout, "{serialized}"),
            Err(err) => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "route: failed to serialize JSON: {err}"
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        writeln!(stdout, "{}", decision.agent)
    };

    if let Err(err) = write_result {
        let _ = writeln!(io::stderr().lock(), "route: failed to write stdout: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
