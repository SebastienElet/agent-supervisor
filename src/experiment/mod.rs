use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    process::ExitCode,
};

use agent_supervisor_process::jcode::PINNED_JCODE_VERSION;
use agent_supervisor_runtime::experiment::{
    ExperimentOptions, ExperimentSpec, run_jcode_experiment,
};
use clap::{Args, Subcommand};

const MAX_SPEC_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Args)]
pub struct ExperimentArgs {
    #[command(subcommand)]
    pub command: ExperimentCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ExperimentCommand {
    #[command(
        about = "Compare opt-in pinned Jcode against default Claude Code on matched isolated tasks"
    )]
    Jcode(JcodeExperimentArgs),
}

#[derive(Debug, Clone, Args)]
pub struct JcodeExperimentArgs {
    #[arg(long, value_name = "PATH", help = "Path to the matched-task JSON spec")]
    pub spec: PathBuf,

    #[arg(
        long,
        value_name = "PATH",
        default_value = "claude",
        help = "Path to the Claude Code baseline executable"
    )]
    pub claude_bin: PathBuf,

    #[arg(
        long,
        value_name = "PATH",
        default_value = "jcode",
        help = "Path to the opt-in Jcode executable"
    )]
    pub jcode_bin: PathBuf,

    #[arg(
        long,
        value_name = "SEMVER",
        default_value = PINNED_JCODE_VERSION,
        help = "Required pinned Jcode semver"
    )]
    pub pinned_jcode_version: String,

    #[arg(
        long,
        help = "Validate spec, commit, and Jcode version without creating worktrees or running agents"
    )]
    pub dry_run: bool,

    #[arg(
        long,
        help = "Enforce observe-only mode: disable worktree creation and agent execution"
    )]
    pub observe_only: bool,

    #[arg(long, help = "Emit the structured comparison report as JSON")]
    pub json: bool,
}

#[must_use]
pub fn run_cli(args: &ExperimentArgs) -> ExitCode {
    match &args.command {
        ExperimentCommand::Jcode(jcode) => match execute_jcode(jcode) {
            Ok(output) => {
                if let Err(err) = writeln!(io::stdout().lock(), "{output}") {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "experiment: failed to write output: {err}"
                    );
                    return ExitCode::FAILURE;
                }
                ExitCode::SUCCESS
            }
            Err(message) => {
                let _ = writeln!(io::stderr().lock(), "experiment: {message}");
                ExitCode::FAILURE
            }
        },
    }
}

fn execute_jcode(args: &JcodeExperimentArgs) -> Result<String, String> {
    let spec = read_spec(&args.spec)?;
    let options = ExperimentOptions {
        claude_bin: args.claude_bin.clone(),
        jcode_bin: args.jcode_bin.clone(),
        pinned_jcode_version: args.pinned_jcode_version.clone(),
        dry_run: args.dry_run,
        observe_only: args.observe_only,
    };
    let report = run_jcode_experiment(&spec, &options)?;
    if args.json {
        serde_json::to_string_pretty(&report)
            .map_err(|err| format!("failed to serialize experiment report: {err}"))
    } else {
        Ok(report.render_human())
    }
}

fn read_spec(path: &Path) -> Result<ExperimentSpec, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| format!("cannot inspect experiment spec {}: {err}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("experiment spec must be a regular non-symlink file".to_owned());
    }
    let file = File::open(path)
        .map_err(|err| format!("cannot open experiment spec {}: {err}", path.display()))?;
    let limit = u64::try_from(MAX_SPEC_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut raw = Vec::new();
    file.take(limit)
        .read_to_end(&mut raw)
        .map_err(|err| format!("failed to read experiment spec: {err}"))?;
    if raw.len() > MAX_SPEC_BYTES {
        return Err(format!(
            "experiment spec exceeds {MAX_SPEC_BYTES}-byte limit"
        ));
    }
    serde_json::from_slice(&raw).map_err(|err| format!("invalid experiment spec JSON: {err}"))
}
