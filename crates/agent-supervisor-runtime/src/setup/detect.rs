use std::{
    collections::BTreeSet,
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::doctor::{
    DoctorOptions,
    probes::{
        DoctorProbe, SystemProbe, check_bkt_auth, check_gh_auth, check_linear_auth,
        inspect_git_checkout,
    },
    run_doctor_with_probe,
};

use super::{
    execute::execute_setup_with_defaults,
    model::{
        DetectedCheckout, DetectedEnvironment, ServiceTarget, SetupDefaults, SetupOutcome,
        SetupRequest,
    },
};

const SERVICE_PATH_TOOLS: &[&str] = &[
    "agent-supervisor",
    "git",
    "herdr",
    "codexbar",
    "gh",
    "bkt",
    "linear",
    "curl",
    "claude",
    "codex",
    "agy",
    "cursor-agent",
    "cargo",
];

/// Probes the host environment using [`SystemProbe`] to populate [`DetectedEnvironment`].
#[must_use]
pub fn detect_environment(req: &SetupRequest, timeout: Duration) -> DetectedEnvironment {
    let probe = SystemProbe::new(timeout);
    let cwd = env::current_dir().ok();
    let current_exe = env::current_exe().ok();
    detect_environment_with_probe(&probe, req, cwd.as_deref(), current_exe.as_deref())
}

/// Probes the environment using an injected [`DoctorProbe`] without duplicating doctor probe logic.
#[must_use]
pub fn detect_environment_with_probe(
    probe: &dyn DoctorProbe,
    req: &SetupRequest,
    cwd: Option<&Path>,
    current_exe: Option<&Path>,
) -> DetectedEnvironment {
    let binary_path = probe
        .resolve_executable("agent-supervisor")
        .or_else(|| current_exe.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("agent-supervisor"));

    let mut seen_dirs = BTreeSet::new();
    let mut tool_dirs = Vec::new();
    let mut record_parent = |path: &Path| {
        if let Some(parent) = path.parent()
            && parent.is_absolute()
            && seen_dirs.insert(parent.to_path_buf())
        {
            tool_dirs.push(parent.to_path_buf());
        }
    };

    record_parent(&binary_path);
    for tool in SERVICE_PATH_TOOLS {
        if let Some(path) = probe.resolve_executable(tool) {
            record_parent(&path);
        }
    }

    let checkout_candidate = req.checkout.as_deref().or(cwd);
    let cwd_checkout = checkout_candidate.and_then(|dir| {
        let info = inspect_git_checkout(probe, dir).ok()?;
        let forge = info.forge?;
        let repo = info.repository?;
        Some(DetectedCheckout {
            forge,
            repo,
            root: info.root,
        })
    });

    let github_user = probe
        .resolve_executable("gh")
        .and_then(|gh| check_gh_auth(probe, &gh).ok());

    let bitbucket_authenticated = probe
        .resolve_executable("bkt")
        .is_some_and(|bkt| check_bkt_auth(probe, &bkt, req.bkt_context.as_deref()).is_ok());

    let linear_authenticated = probe.resolve_executable("linear").is_some_and(|linear| {
        check_linear_auth(probe, &linear, req.linear_workspace.as_deref()).is_ok()
    });

    DetectedEnvironment {
        github_user,
        bitbucket_authenticated,
        linear_authenticated,
        cwd_checkout,
        tool_dirs,
        binary_path,
    }
}

/// Runs environment detection, executes setup, and optionally verifies the result with `doctor`.
///
/// # Errors
/// Returns a human-readable diagnostic if setup itself fails (invalid inputs, untrusted config
/// directory, invalid existing config without `--force`, or filesystem errors). A failing
/// post-setup `doctor` report is attached to the returned [`SetupOutcome`] rather than turning
/// a successful setup into an error.
pub fn run_setup(req: &SetupRequest, timeout: Duration) -> Result<SetupOutcome, String> {
    let probe = SystemProbe::new(timeout);
    let target = ServiceTarget::current();
    let defaults = SetupDefaults::from_env(target);
    let cwd = env::current_dir().ok();
    let current_exe = env::current_exe().ok();
    run_setup_with_probe(
        req,
        &probe,
        target,
        &defaults,
        cwd.as_deref(),
        current_exe.as_deref(),
    )
}

/// Runs environment detection, setup execution, and optional post-setup `doctor` verification
/// using an injected [`DoctorProbe`].
///
/// # Errors
/// Returns a human-readable diagnostic if setup itself fails.
pub fn run_setup_with_probe(
    req: &SetupRequest,
    probe: &dyn DoctorProbe,
    target: ServiceTarget,
    defaults: &SetupDefaults,
    cwd: Option<&Path>,
    current_exe: Option<&Path>,
) -> Result<SetupOutcome, String> {
    let detected = detect_environment_with_probe(probe, req, cwd, current_exe);
    let mut outcome = execute_setup_with_defaults(req, &detected, target, defaults)?;
    if req.run_doctor && !req.dry_run {
        let doctor_options = DoctorOptions {
            config_dir: Some(req.config_dir.clone()),
            config_file: None,
            state_dir: Some(req.state_dir.clone()),
            timeout: probe.timeout(),
        };
        outcome.doctor = Some(run_doctor_with_probe(&doctor_options, probe));
    }
    Ok(outcome)
}
