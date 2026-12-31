use std::{
    fmt::Write as _,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use agent_supervisor_runtime::doctor::{
    CheckCategory, CheckStatus, DoctorOptions, DoctorReport, run_doctor,
};
use clap::Args;

#[derive(Debug, Clone, Args)]
pub(crate) struct DoctorArgs {
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "config",
        help = "Trusted configuration directory (default: ~/.config/agent-supervisor)"
    )]
    pub config_dir: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "config_dir",
        help = "Path to a specific config.toml file"
    )]
    pub config: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        help = "Machine-state root directory (default: $XDG_STATE_HOME/agent-supervisor or ~/.local/state/agent-supervisor)"
    )]
    pub state_dir: Option<PathBuf>,
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 15,
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Timeout per external command probe in seconds"
    )]
    pub timeout_secs: u64,
    #[arg(long, help = "Emit the doctor report as JSON")]
    pub json: bool,
}

#[must_use]
pub(crate) fn run_cli(args: &DoctorArgs) -> ExitCode {
    let options = DoctorOptions {
        config_dir: args.config_dir.clone(),
        config_file: args.config.clone(),
        state_dir: args.state_dir.clone(),
        timeout: Duration::from_secs(args.timeout_secs),
    };
    let report = run_doctor(&options);

    let write_result = if args.json {
        write_json_report(&report)
    } else {
        write_human_report(&report)
    };

    if let Err(error) = write_result {
        let _ = writeln!(io::stderr().lock(), "doctor: cannot write report: {error}");
        return ExitCode::FAILURE;
    }

    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn write_json_report(report: &DoctorReport) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, report).map_err(|err| err.to_string())?;
    writeln!(stdout).map_err(|err| err.to_string())
}

fn write_human_report(report: &DoctorReport) -> Result<(), String> {
    let rendered = format_report(report);
    let mut stdout = io::stdout().lock();
    write!(stdout, "{rendered}").map_err(|err| err.to_string())
}

#[must_use]
pub(crate) fn format_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let mut first_group = true;

    for category in CheckCategory::ALL {
        let category_checks: Vec<_> = report
            .checks
            .iter()
            .filter(|check| check.category == category)
            .collect();
        if category_checks.is_empty() {
            continue;
        }
        if !first_group {
            out.push('\n');
        }
        first_group = false;
        let _ = writeln!(out, "{}", category.label());
        for check in category_checks {
            let tag = match check.status {
                CheckStatus::Pass => "[OK]  ",
                CheckStatus::Warn => "[WARN]",
                CheckStatus::Fail => "[FAIL]",
                CheckStatus::Skip => "[SKIP]",
            };
            let _ = writeln!(out, "  {tag} {}: {}", check.label, check.summary);
            if let Some(remediation) = &check.remediation {
                let _ = writeln!(out, "         -> {remediation}");
            }
        }
    }

    if !out.is_empty() {
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "Summary: {} passed, {} warning(s), {} failed, {} skipped",
        report.summary.passed,
        report.summary.warnings,
        report.summary.failed,
        report.summary.skipped
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_supervisor_runtime::doctor::DoctorCheck;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: DoctorArgs,
    }

    #[test]
    fn parses_default_and_custom_flags() -> Result<(), String> {
        let parsed = Wrapper::try_parse_from(["doctor"]).map_err(|err| err.to_string())?;
        assert!(parsed.args.config_dir.is_none());
        assert!(parsed.args.config.is_none());
        assert!(parsed.args.state_dir.is_none());
        assert_eq!(parsed.args.timeout_secs, 15);
        assert!(!parsed.args.json);

        let custom = Wrapper::try_parse_from([
            "doctor",
            "--config",
            "/tmp/config.toml",
            "--state-dir",
            "/tmp/state",
            "--timeout-secs",
            "30",
            "--json",
        ])
        .map_err(|err| err.to_string())?;
        assert_eq!(custom.args.config, Some(PathBuf::from("/tmp/config.toml")));
        assert_eq!(custom.args.state_dir, Some(PathBuf::from("/tmp/state")));
        assert_eq!(custom.args.timeout_secs, 30);
        assert!(custom.args.json);
        Ok(())
    }

    #[test]
    fn rejects_conflicting_config_flags_and_zero_timeout() {
        assert!(
            Wrapper::try_parse_from([
                "doctor",
                "--config-dir",
                "/tmp/a",
                "--config",
                "/tmp/b/config.toml"
            ])
            .is_err()
        );
        assert!(Wrapper::try_parse_from(["doctor", "--timeout-secs", "0"]).is_err());
    }

    #[test]
    fn formats_grouped_report_with_tags_remediation_and_summary() {
        let report = DoctorReport::from_checks(vec![
            DoctorCheck::pass(
                "env.platform",
                CheckCategory::Environment,
                "Platform",
                "macOS",
            ),
            DoctorCheck::warn(
                "env.self_binary",
                CheckCategory::Environment,
                "agent-supervisor on PATH",
                "not found",
                "Add to PATH",
            ),
            DoctorCheck::fail(
                "config.file",
                CheckCategory::Config,
                "Configuration file",
                "missing",
                "Run 'agent-supervisor setup'",
            ),
            DoctorCheck::skip(
                "tools.bkt",
                CheckCategory::Tools,
                "Bitbucket CLI (bkt)",
                "Skipped",
            ),
        ]);

        let rendered = format_report(&report);
        assert!(rendered.contains("Environment\n"));
        assert!(rendered.contains("  [OK]   Platform: macOS\n"));
        assert!(rendered.contains("  [WARN] agent-supervisor on PATH: not found\n"));
        assert!(rendered.contains("         -> Add to PATH\n"));
        assert!(rendered.contains("Configuration\n"));
        assert!(rendered.contains("  [FAIL] Configuration file: missing\n"));
        assert!(rendered.contains("         -> Run 'agent-supervisor setup'\n"));
        assert!(rendered.contains("Tools & Auth\n"));
        assert!(rendered.contains("  [SKIP] Bitbucket CLI (bkt): Skipped\n"));
        assert!(rendered.contains("Summary: 1 passed, 1 warning(s), 1 failed, 1 skipped\n"));
    }
}
