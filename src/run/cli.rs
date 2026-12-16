use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::Args;

use crate::{
    digest::{
        DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, GhCliTransport,
        GithubRepo, now_utc_timestamp,
    },
    herdr::HerdrSnapshotReader,
    route::SystemCodexbarRunner,
    store::{RunMode, StateStore},
};

use super::{
    BlockedConfig, DEFAULT_BLOCKED_THRESHOLD_SECS, GithubAdapterSource, RunError, RunReport,
    RunStatus, run_pass_with_blocked_config,
};

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    #[arg(long = "repo", required = true, value_name = "OWNER/NAME")]
    pub repos: Vec<String>,

    #[arg(
        long,
        help = "Evaluate against dry-run/state.json without sending webhooks"
    )]
    pub dry_run: bool,

    #[arg(long, help = "Emit the run report as JSON")]
    pub json: bool,

    #[arg(long, value_name = "PATH", help = "Override the state root directory")]
    pub state_dir: Option<PathBuf>,

    #[arg(long, default_value_t = DEFAULT_MIN_REMAINING_PERCENT, value_name = "PERCENT")]
    pub min_remaining_percent: u8,

    #[arg(long)]
    pub no_issues: bool,

    #[arg(long, default_value_t = DEFAULT_GH_TIMEOUT_SECS, value_name = "SECONDS")]
    pub timeout_secs: u64,

    #[arg(
        long,
        default_value_t = DEFAULT_BLOCKED_THRESHOLD_SECS,
        value_name = "SECONDS",
        help = "Declare a work item blocked after this many seconds without progress"
    )]
    pub blocked_after_secs: u64,
}

#[must_use]
pub fn run_cli(args: &RunArgs) -> ExitCode {
    match execute_cli(args) {
        Ok(output) => {
            if let Err(err) = writeln!(io::stdout().lock(), "{output}") {
                let _ = writeln!(io::stderr().lock(), "run: failed to write output: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "run: {err}");
            ExitCode::FAILURE
        }
    }
}

fn execute_cli(args: &RunArgs) -> Result<String, RunError> {
    if args.timeout_secs == 0 {
        return Err(RunError::InvalidConfig {
            reason: "timeout_secs must be >= 1",
        });
    }
    let blocked_config = BlockedConfig::from_secs(args.blocked_after_secs)?;

    let repos = args
        .repos
        .iter()
        .map(|raw| GithubRepo::parse(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(RunError::Digest)?;
    let digest_config = DigestConfig::new(repos)
        .map_err(RunError::Digest)?
        .with_include_issues(!args.no_issues)
        .with_min_remaining_percent(args.min_remaining_percent)
        .map_err(RunError::Digest)?;

    let mode = if args.dry_run {
        RunMode::DryRun
    } else {
        RunMode::Live
    };
    let store = match &args.state_dir {
        Some(root) => StateStore::new(root, mode),
        None => StateStore::default_for_mode(mode).map_err(RunError::Store)?,
    };

    let now = now_utc_timestamp().map_err(RunError::Digest)?;
    let herdr = HerdrSnapshotReader::new();
    let transport = GhCliTransport::new(Duration::from_secs(args.timeout_secs));
    let adapter = GithubAdapterSource::new(digest_config, transport);
    let codexbar = SystemCodexbarRunner::new();
    let dispatcher = crate::webhook::EnvWebhookDispatcher::from_env_for_mode(
        mode,
        Duration::from_secs(args.timeout_secs),
    )
    .map_err(|err| RunError::WakeupDispatch {
        message: err.to_string(),
    })?;

    let report = run_pass_with_blocked_config(
        &store,
        now,
        &herdr,
        &adapter,
        &codexbar,
        &dispatcher,
        blocked_config,
    )?;

    if args.json {
        serde_json::to_string(&report).map_err(|err| RunError::InvalidJson {
            message: format!("failed to serialize RunReport: {err}"),
        })
    } else {
        Ok(format_human_summary(&report))
    }
}

fn format_human_summary(report: &RunReport) -> String {
    if report.status == RunStatus::LockedBusy {
        return format!(
            "run [{}] locked_busy: another pass is already active",
            report.mode
        );
    }
    let route_agent = report
        .route
        .as_ref()
        .map_or("none", |decision| decision.agent.as_str());
    let herdr_agents = report.herdr.map_or(0, |counters| counters.agents);
    format!(
        "run [{} {}]: events_detected={} decisions_needed={} (created={}, obsoleted={}, deferred={}) wakeups={} route={} herdr_agents={herdr_agents}",
        report.mode,
        report.status,
        report.counters.events_detected,
        report.counters.decisions_needed,
        report.counters.decisions_created,
        report.counters.decisions_obsoleted,
        report.counters.decisions_deferred,
        report.counters.wakeups,
        route_agent,
    )
}
