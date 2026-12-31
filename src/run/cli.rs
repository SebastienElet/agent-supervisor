mod summary;
mod wiring;

use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::Args;

use agent_supervisor_collect::github::{DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT};
use agent_supervisor_domain::now_utc_timestamp;
use agent_supervisor_planning::budget::{
    BudgetPolicy, DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT, PLAN_WAKEUP_COST_HIGH_PERCENT,
};
use agent_supervisor_process::{herdr::CompositeHerdrSnapshotReader, route::SystemCodexbarRunner};
use agent_supervisor_runtime::{
    cleanup::CleanupConfig,
    lifecycle::GithubLifecycleRuntime,
    run::{
        BlockedConfig, DEFAULT_BLOCKED_THRESHOLD_SECS, RunError, RunPassOptions, RunPolicies,
        execute_run_pass_with_lifecycle, preview_pass, sources::RunSources,
    },
    self_update::SelfUpdateReport,
};
use agent_supervisor_store::store::RunMode;

use summary::{format_human_summary, format_self_update};
use wiring::{build_adapters, build_dispatcher, self_update_config, source_overrides, state_store};

#[derive(Debug, Clone, Args)]
pub(crate) struct RunArgs {
    #[arg(long = "repo", value_name = "OWNER/NAME")]
    pub repos: Vec<String>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Config TOML file (default: ~/.config/agent-supervisor/config.toml)"
    )]
    pub config: Option<PathBuf>,

    #[arg(
        long,
        value_name = "WORK_ID",
        help = "Run only this work item, preserving all planning and delivery guards"
    )]
    pub only_work: Option<String>,

    #[command(flatten)]
    pub bitbucket: RunBitbucketArgs,

    #[arg(long, value_name = "KEY")]
    pub linear_team: Option<String>,

    #[arg(long, value_name = "SLUG")]
    pub linear_workspace: Option<String>,

    #[arg(long, value_name = "ID")]
    pub linear_assignee_id: Option<String>,

    #[arg(
        long,
        help = "Evaluate against dry-run/state.json without sending webhooks"
    )]
    pub dry_run: bool,

    #[command(flatten)]
    pub delivery: RunDeliveryArgs,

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

    #[arg(
        long,
        default_value_t = PLAN_WAKEUP_COST_HIGH_PERCENT,
        value_name = "PERCENT",
        help = "Configured average Grok Bot cost per wake-up in percent (plan assumptions: 0.04, 0.06, 0.09)"
    )]
    pub wakeup_cost_percent: f64,

    #[arg(
        long,
        default_value_t = DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT,
        value_name = "PERCENT",
        help = "Weekly Grok Bot cost reserved for the 08:00 weekday health reports in percent"
    )]
    pub morning_reports_cost_percent: f64,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct RunDeliveryArgs {
    #[arg(
        long,
        help = "Collect and persist observations without sending wake-ups"
    )]
    pub observation_only: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct RunBitbucketArgs {
    #[arg(long = "bitbucket-repo", value_name = "WORKSPACE/REPO")]
    pub bitbucket_repos: Vec<String>,

    #[arg(
        long,
        help = "Discover Bitbucket Cloud repositories with open PRs authored by the authenticated user"
    )]
    pub bitbucket_discover: bool,

    #[arg(long, value_name = "NAME")]
    pub bkt_context: Option<String>,

    #[arg(
        long,
        value_name = "SECONDS",
        help = "Minimum interval between combined Bitbucket reads (default: 600)"
    )]
    pub poll_interval_secs: Option<u64>,

    #[arg(
        long,
        value_name = "REQUESTS",
        help = "Combined Bitbucket hourly quota (default: 1000)"
    )]
    pub requests_per_hour: Option<u64>,

    #[arg(
        long,
        value_name = "REQUESTS",
        help = "Combined Bitbucket request budget, including discovery (default: 166)"
    )]
    pub max_requests_per_pass: Option<u64>,
}

struct CliError {
    error: RunError,
    self_update: Option<SelfUpdateReport>,
}

impl From<RunError> for Box<CliError> {
    fn from(error: RunError) -> Self {
        Self::new(CliError {
            error,
            self_update: None,
        })
    }
}

#[must_use]
pub(crate) fn run_cli(args: &RunArgs) -> ExitCode {
    match execute_cli(args, false) {
        Ok(output) => {
            if let Err(err) = writeln!(io::stdout().lock(), "{output}") {
                let _ = writeln!(io::stderr().lock(), "run: failed to write output: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(failure) => {
            let _ = writeln!(io::stderr().lock(), "run: {}", failure.error);
            if let Some(update) = &failure.self_update {
                let _ = writeln!(
                    io::stderr().lock(),
                    "self_update: {}",
                    format_self_update(update)
                );
            }
            ExitCode::FAILURE
        }
    }
}

#[must_use]
pub(crate) fn run_tick(args: &RunArgs) -> ExitCode {
    if !args.dry_run {
        let _ = writeln!(io::stderr().lock(), "tick: --dry-run is required");
        return ExitCode::FAILURE;
    }
    match execute_cli(args, true) {
        Ok(output) if writeln!(io::stdout().lock(), "{output}").is_ok() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(failure) => {
            let _ = writeln!(io::stderr().lock(), "tick: {}", failure.error);
            ExitCode::FAILURE
        }
    }
}

fn execute_cli(args: &RunArgs, preview: bool) -> Result<String, Box<CliError>> {
    if args.timeout_secs == 0 {
        return Err(Box::from(RunError::InvalidConfig {
            reason: "timeout_secs must be >= 1",
        }));
    }
    let blocked_config = BlockedConfig::from_secs(args.blocked_after_secs)?;
    let mut budget_policy = BudgetPolicy::default()
        .with_average_wakeup_cost_percent(args.wakeup_cost_percent)
        .map_err(RunError::Budget)?
        .with_weekly_morning_reports_cost_percent(args.morning_reports_cost_percent)
        .map_err(RunError::Budget)?;

    let mut sources = RunSources::load(&source_overrides(args))?;
    sources.planning.only_work.clone_from(&args.only_work);
    sources.configure_workflow_policies(&mut budget_policy)?;
    let adapters = build_adapters(args, &sources)?;

    let mode = if args.dry_run && !preview {
        RunMode::DryRun
    } else {
        RunMode::Live
    };
    let store = state_store(args, mode)?;

    let now = now_utc_timestamp().map_err(RunError::Validation)?;
    let persisted_state = store.load_state().ok().flatten();
    let (use_tui, use_core) = sources.required_herdr_runtimes(persisted_state.as_ref());
    let herdr = CompositeHerdrSnapshotReader::for_runtimes(use_tui, use_core);
    let codexbar = SystemCodexbarRunner::new();
    let dispatcher = build_dispatcher(args, &sources, mode, preview)?;
    let blocked_scope = sources.blocked_scope();
    let policies = RunPolicies {
        planning: sources.planning.clone(),
        wakeup: sources.planning.wakeup,
        budget: budget_policy,
        blocked: blocked_config,
        blocked_scope,
    };
    let adapter_refs: Vec<_> = adapters.iter().map(AsRef::as_ref).collect();
    let cleanup = CleanupConfig {
        timeout: Duration::from_secs(args.timeout_secs),
    };
    let self_update = sources
        .self_update
        .as_ref()
        .map(|config| self_update_config(args, &sources, config));
    let report = if preview {
        preview_pass(&store, now, &herdr, &adapter_refs, &codexbar, &policies)?
    } else {
        let options = RunPassOptions {
            planning: &policies.planning,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: Some(&policies.budget),
            cleanup: Some(&cleanup),
            self_update: self_update.as_ref(),
        };
        let outcome = execute_run_pass_with_lifecycle(
            &store,
            now,
            &herdr,
            &adapter_refs,
            &codexbar,
            dispatcher.as_ref(),
            None,
            Some(&GithubLifecycleRuntime::from_dispatch_config(
                sources.dispatch.as_ref(),
                mode,
                args.delivery.observation_only,
                args.timeout_secs,
            )),
            options,
        );
        outcome.result.map_err(|error| {
            Box::new(CliError {
                error,
                self_update: outcome.self_update,
            })
        })?
    };

    format_run_output(args.json, &report)
}

fn format_run_output(
    json: bool,
    report: &agent_supervisor_runtime::run::RunReport,
) -> Result<String, Box<CliError>> {
    if json {
        serde_json::to_string(report).map_err(|err| {
            Box::from(RunError::InvalidJson {
                message: format!("failed to serialize RunReport: {err}"),
            })
        })
    } else {
        Ok(format_human_summary(report))
    }
}

#[cfg(test)]
mod tests;
