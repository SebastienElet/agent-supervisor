use std::{collections::BTreeSet, path::PathBuf};

use agent_supervisor_config::HerdrRuntime;
use serde_json::Value;

use super::{
    super::{
        checks_config::LoadedConfigContext,
        model::{CheckCategory, DoctorCheck},
        probes::{DoctorProbe, query_tool_version},
    },
    record_tool_dir,
};

pub(super) fn required_herdr_runtimes(loaded: Option<&LoadedConfigContext>) -> (bool, bool) {
    let Some(loaded) = loaded else {
        return (true, false);
    };
    let runtimes = loaded.config.herdr_runtimes();
    if runtimes.is_empty() {
        return (true, false);
    }
    let use_tui = runtimes.values().any(HerdrRuntime::is_tui);
    let use_core = runtimes.values().any(HerdrRuntime::is_core);
    (use_tui, use_core)
}

pub(super) fn check_herdr_core(
    probe: &dyn DoctorProbe,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    check_hc(probe, checks, required_tool_dirs);
    check_herdr_app(probe, checks, required_tool_dirs);
}

fn check_hc(
    probe: &dyn DoctorProbe,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(path) = probe.resolve_executable("hc") else {
        checks.push(DoctorCheck::fail(
            "tools.hc",
            CheckCategory::Tools,
            "hc (Herdr Core)",
            "hc executable not found on PATH (required for herdr_runtime = \"core\")",
            "Install Herdr Core and ensure `hc` is on PATH",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    match probe.run_command(&path, &["server", "status", "--json"], &[]) {
        Ok(output) if output.exit_code == Some(0) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(&output.stdout) {
                let version = parsed
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let live = parsed.get("live").and_then(Value::as_u64).unwrap_or(0);
                checks.push(DoctorCheck::pass(
                    "tools.hc",
                    CheckCategory::Tools,
                    "hc (Herdr Core)",
                    format!("v{version} ({live} live terminal(s)) at {}", path.display()),
                ));
            } else {
                checks.push(DoctorCheck::fail(
                    "tools.hc",
                    CheckCategory::Tools,
                    "hc (Herdr Core)",
                    "hc server status --json returned invalid JSON",
                    "Verify `hc server status --json` succeeds locally",
                ));
            }
        }
        Ok(output) => {
            let detail = output
                .stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("non-zero exit");
            checks.push(DoctorCheck::fail(
                "tools.hc",
                CheckCategory::Tools,
                "hc (Herdr Core)",
                format!("hc server status failed: {detail}"),
                "Start Herdr Core and verify `hc server status --json` succeeds",
            ));
        }
        Err(err) => checks.push(DoctorCheck::fail(
            "tools.hc",
            CheckCategory::Tools,
            "hc (Herdr Core)",
            format!("hc server status failed: {err}"),
            "Start Herdr Core and verify `hc server status --json` succeeds",
        )),
    }
}

fn check_herdr_app(
    probe: &dyn DoctorProbe,
    checks: &mut Vec<DoctorCheck>,
    required_tool_dirs: &mut BTreeSet<PathBuf>,
) {
    let Some(path) = probe.resolve_executable("herdr-app") else {
        checks.push(DoctorCheck::fail(
            "tools.herdr_app",
            CheckCategory::Tools,
            "herdr-app (Herdr App)",
            "herdr-app executable not found on PATH (required for herdr_runtime = \"core\")",
            "Install Herdr App and ensure `herdr-app` is on PATH",
        ));
        return;
    };
    record_tool_dir(&path, required_tool_dirs);
    let version = query_tool_version(probe, &path);
    match probe.run_command(&path, &["status"], &[]) {
        Ok(output) if output.exit_code == Some(0) => {
            let label = version.map_or_else(
                || format!("Running window reachable ({})", path.display()),
                |ver| format!("{ver} ({})", path.display()),
            );
            checks.push(DoctorCheck::pass(
                "tools.herdr_app",
                CheckCategory::Tools,
                "herdr-app (Herdr App)",
                label,
            ));
        }
        Ok(output) => {
            let detail = output
                .stderr
                .lines()
                .chain(output.stdout.lines())
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("non-zero exit");
            checks.push(DoctorCheck::fail(
                "tools.herdr_app",
                CheckCategory::Tools,
                "herdr-app (Herdr App)",
                format!("herdr-app status failed: {detail}"),
                "Open Herdr App and verify `herdr-app status` succeeds",
            ));
        }
        Err(err) => checks.push(DoctorCheck::fail(
            "tools.herdr_app",
            CheckCategory::Tools,
            "herdr-app (Herdr App)",
            format!("herdr-app status failed: {err}"),
            "Open Herdr App and verify `herdr-app status` succeeds",
        )),
    }
}
