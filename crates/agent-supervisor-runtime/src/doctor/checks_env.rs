use std::path::{Path, PathBuf};

use super::{
    model::{CheckCategory, DoctorCheck},
    probes::DoctorProbe,
};

pub(super) struct EnvironmentProbeResult {
    pub checks: Vec<DoctorCheck>,
    pub self_binary: Option<PathBuf>,
}

pub(super) fn check_environment(probe: &dyn DoctorProbe) -> EnvironmentProbeResult {
    let self_binary = probe.resolve_executable("agent-supervisor");
    let checks = vec![
        check_platform(probe),
        check_home(probe),
        check_path(probe),
        check_self_binary(self_binary.as_deref()),
        check_kill(probe),
    ];
    EnvironmentProbeResult {
        checks,
        self_binary,
    }
}

fn check_platform(probe: &dyn DoctorProbe) -> DoctorCheck {
    let os = probe.os_name();
    if probe.is_unix() {
        let summary = if os == "macos" {
            "macOS (supported release platform)".to_owned()
        } else {
            format!("{os} (Unix supported; release target is macOS arm64)")
        };
        DoctorCheck::pass(
            "env.platform",
            CheckCategory::Environment,
            "Platform",
            summary,
        )
    } else {
        DoctorCheck::fail(
            "env.platform",
            CheckCategory::Environment,
            "Platform",
            format!("Unsupported platform `{os}` (Unix / macOS required)"),
            "Run agent-supervisor on macOS or Linux",
        )
    }
}

fn check_home(probe: &dyn DoctorProbe) -> DoctorCheck {
    match probe.env_var_os("HOME") {
        Some(home) if !home.is_empty() => {
            let home_path = PathBuf::from(&home);
            if home_path.is_absolute() && probe.is_dir(&home_path) {
                DoctorCheck::pass(
                    "env.home",
                    CheckCategory::Environment,
                    "HOME",
                    home_path.display().to_string(),
                )
            } else {
                DoctorCheck::fail(
                    "env.home",
                    CheckCategory::Environment,
                    "HOME",
                    format!(
                        "HOME ({}) is not an existing absolute directory",
                        home_path.display()
                    ),
                    "Set HOME to a valid existing absolute directory",
                )
            }
        }
        _ => DoctorCheck::fail(
            "env.home",
            CheckCategory::Environment,
            "HOME",
            "HOME environment variable is unset or empty",
            "Set HOME before running agent-supervisor",
        ),
    }
}

fn check_path(probe: &dyn DoctorProbe) -> DoctorCheck {
    match probe.env_var_os("PATH") {
        Some(path) if !path.is_empty() => {
            let entries = std::env::split_paths(&path).count();
            DoctorCheck::pass(
                "env.path",
                CheckCategory::Environment,
                "PATH",
                format!("{entries} directory entries configured"),
            )
        }
        _ => DoctorCheck::fail(
            "env.path",
            CheckCategory::Environment,
            "PATH",
            "PATH environment variable is unset or empty",
            "Configure PATH so required CLIs can be resolved",
        ),
    }
}

fn check_self_binary(self_binary: Option<&Path>) -> DoctorCheck {
    self_binary.map_or_else(
        || {
            DoctorCheck::warn(
                "env.self_binary",
                CheckCategory::Environment,
                "agent-supervisor on PATH",
                "agent-supervisor not found on PATH",
                "Add the directory containing agent-supervisor to PATH so dispatched agents can run `agent-supervisor events`",
            )
        },
        |binary_path| {
            DoctorCheck::pass(
                "env.self_binary",
                CheckCategory::Environment,
                "agent-supervisor on PATH",
                binary_path.display().to_string(),
            )
        },
    )
}

fn check_kill(probe: &dyn DoctorProbe) -> DoctorCheck {
    if !probe.is_unix() {
        return DoctorCheck::skip(
            "env.kill",
            CheckCategory::Environment,
            "Process signaling (kill)",
            "Unix /bin/kill check skipped on non-Unix platform",
        );
    }
    let bin_kill = Path::new("/bin/kill");
    if probe.is_file(bin_kill) {
        DoctorCheck::pass(
            "env.kill",
            CheckCategory::Environment,
            "Process signaling (kill)",
            "/bin/kill available",
        )
    } else if let Some(kill_path) = probe.resolve_executable("kill") {
        DoctorCheck::pass(
            "env.kill",
            CheckCategory::Environment,
            "Process signaling (kill)",
            format!("{} available", kill_path.display()),
        )
    } else {
        DoctorCheck::fail(
            "env.kill",
            CheckCategory::Environment,
            "Process signaling (kill)",
            "Neither /bin/kill nor `kill` on PATH was found",
            "Install core system utilities providing /bin/kill",
        )
    }
}
