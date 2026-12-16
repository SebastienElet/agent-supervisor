use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::Args;

use crate::{
    budget::{
        BudgetPolicy, DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT, PLAN_WAKEUP_COST_HIGH_PERCENT,
    },
    digest::{
        DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, GhCliTransport,
        GithubRepo, now_utc_timestamp,
    },
    herdr::HerdrSnapshotReader,
    route::SystemCodexbarRunner,
    store::{RunMode, StateStore},
};

use super::{
    BlockedConfig, DEFAULT_BLOCKED_THRESHOLD_SECS, GithubAdapterSource, RunError, RunPolicies,
    RunReport, RunStatus, WakeupPolicy, run_pass_with_budget,
};

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    #[arg(
        long = "repo",
        required_unless_present = "linear_team",
        conflicts_with = "linear_team",
        value_name = "OWNER/NAME"
    )]
    pub repos: Vec<String>,

    #[arg(long, value_name = "KEY")]
    pub linear_team: Option<String>,

    #[arg(long, requires = "linear_team", value_name = "SLUG")]
    pub linear_workspace: Option<String>,

    #[arg(long, requires = "linear_team", value_name = "ID")]
    pub linear_assignee_id: Option<String>,

    #[arg(
        long,
        help = "Evaluate against dry-run/state.json without sending webhooks"
    )]
    pub dry_run: bool,

    #[arg(long, help = "Emit the run report as JSON")]
    pub json: bool,

    #[arg(long, value_name = "PATH", help = "Override the state root directory")]
    pub state_dir: Option<PathBuf>,

    #[arg(long, conflicts_with = "linear_team", default_value_t = DEFAULT_MIN_REMAINING_PERCENT, value_name = "PERCENT")]
    pub min_remaining_percent: u8,

    #[arg(long, conflicts_with = "linear_team")]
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
    let budget_policy = BudgetPolicy::default()
        .with_average_wakeup_cost_percent(args.wakeup_cost_percent)
        .map_err(RunError::Budget)?
        .with_weekly_morning_reports_cost_percent(args.morning_reports_cost_percent)
        .map_err(RunError::Budget)?;

    let adapter: Box<dyn super::AdapterSource> = if let Some(team) = &args.linear_team {
        let mut config =
            crate::linear::LinearConfig::new(team.clone()).map_err(RunError::Linear)?;
        if let Some(workspace) = &args.linear_workspace {
            config = config
                .with_workspace(workspace.clone())
                .map_err(RunError::Linear)?;
        }
        if let Some(assignee) = &args.linear_assignee_id {
            config = config
                .with_assignee_id(assignee.clone())
                .map_err(RunError::Linear)?;
        }
        Box::new(crate::linear::LinearAdapterSource::new(
            config,
            crate::linear::LinearCliTransport::new(Duration::from_secs(args.timeout_secs)),
        ))
    } else {
        let repos = args
            .repos
            .iter()
            .map(|raw| GithubRepo::parse(raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Digest)?;
        let config = DigestConfig::new(repos)
            .map_err(RunError::Digest)?
            .with_include_issues(!args.no_issues)
            .with_min_remaining_percent(args.min_remaining_percent)
            .map_err(RunError::Digest)?;
        Box::new(GithubAdapterSource::new(
            config,
            GhCliTransport::new(Duration::from_secs(args.timeout_secs)),
        ))
    };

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
    let codexbar = SystemCodexbarRunner::new();
    let dispatcher = crate::webhook::EnvWebhookDispatcher::from_env_for_mode(
        mode,
        Duration::from_secs(args.timeout_secs),
    )
    .map_err(|err| RunError::WakeupDispatch {
        message: err.to_string(),
    })?;

    let policies = RunPolicies {
        wakeup: WakeupPolicy::default(),
        budget: budget_policy,
        blocked: blocked_config,
    };
    let report = run_pass_with_budget(
        &store,
        now,
        &herdr,
        adapter.as_ref(),
        &codexbar,
        &dispatcher,
        &policies,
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
