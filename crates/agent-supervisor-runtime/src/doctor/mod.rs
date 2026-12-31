mod checks_checkouts;
mod checks_config;
mod checks_env;
mod checks_scheduler;
mod checks_storage;
mod checks_tools;
mod checks_webhooks;
mod model;
pub mod probes;
#[cfg(test)]
mod tests;

pub use model::{
    CheckCategory, CheckStatus, DEFAULT_DOCTOR_TIMEOUT, DoctorCheck, DoctorOptions, DoctorReport,
    DoctorSummary,
};
pub use probes::{DoctorProbe, SystemProbe};

/// Runs the full prerequisite and environment diagnostic suite against the host system.
#[must_use]
pub fn run_doctor(options: &DoctorOptions) -> DoctorReport {
    let probe = SystemProbe::new(options.timeout);
    run_doctor_with_probe(options, &probe)
}

/// Runs the full prerequisite and environment diagnostic suite using an injected [`DoctorProbe`].
#[must_use]
pub fn run_doctor_with_probe(options: &DoctorOptions, probe: &dyn DoctorProbe) -> DoctorReport {
    let mut checks = Vec::new();

    let env_result = checks_env::check_environment(probe);
    checks.extend(env_result.checks);

    let (config_checks, loaded_config) = checks_config::check_configuration(probe, options);
    checks.extend(config_checks);

    checks.extend(checks_storage::check_storage(probe, options));

    let mut tools_result = checks_tools::check_tools(probe, loaded_config.as_ref());
    if let Some(self_bin) = &env_result.self_binary
        && let Some(parent) = self_bin.parent()
        && !parent.as_os_str().is_empty()
    {
        tools_result.required_tool_dirs.insert(parent.to_path_buf());
    }
    checks.extend(tools_result.checks);

    checks.extend(checks_checkouts::check_checkouts(
        probe,
        loaded_config.as_ref(),
    ));
    checks.extend(checks_webhooks::check_webhooks(
        probe,
        loaded_config.as_ref(),
    ));
    checks.extend(checks_scheduler::check_scheduler(
        probe,
        &tools_result.required_tool_dirs,
    ));

    DoctorReport::from_checks(checks)
}
