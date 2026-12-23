use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::Args;

use agent_supervisor_collect::{
    bitbucket::{BitbucketConfig, BktCliTransport},
    github::{
        DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, GhCliTransport,
        GithubRepo, now_utc_timestamp,
    },
    linear::{LinearCliTransport, LinearConfig},
};
use agent_supervisor_domain::{AdapterId, RepositoryId};
use agent_supervisor_planning::budget::{
    BudgetPolicy, DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT, PLAN_WAKEUP_COST_HIGH_PERCENT,
};
use agent_supervisor_process::{herdr::HerdrSnapshotReader, route::SystemCodexbarRunner};
use agent_supervisor_runtime::{
    cleanup::CleanupConfig,
    run::{
        AdapterSource, BitbucketAdapterSource, BlockedConfig, DEFAULT_BLOCKED_THRESHOLD_SECS,
        DisabledWakeupDispatcher, GithubAdapterSource, LinearAdapterSource, RunError,
        RunPassOptions, RunPolicies, RunReport, RunStatus, WakeupDispatcher,
        dispatch::{SystemDispatchCommand, WorkflowDispatcher},
        execute_run_pass, preview_pass,
        sources::{RunSources, SourceOverrides},
    },
    webhook::RoutedWebhookDispatcher,
};
use agent_supervisor_store::store::{RunMode, StateStore};

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    #[arg(
        long = "repo",
        conflicts_with = "linear_team",
        value_name = "OWNER/NAME"
    )]
    pub repos: Vec<String>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Source JSON file (default: ~/.config/agent-supervisor/sources.json)"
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

#[derive(Debug, Clone, Args)]
pub struct RunDeliveryArgs {
    #[arg(
        long,
        help = "Collect and persist observations without sending wake-ups"
    )]
    pub observation_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RunBitbucketArgs {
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
        default_value_t = 600,
        value_name = "SECONDS",
        help = "Minimum interval between combined Bitbucket reads"
    )]
    pub poll_interval_secs: u64,

    #[arg(long, default_value_t = 1000, value_name = "REQUESTS")]
    pub requests_per_hour: u64,

    #[arg(
        long,
        default_value_t = 100,
        value_name = "REQUESTS",
        help = "Combined Bitbucket request budget, including discovery"
    )]
    pub max_requests_per_pass: u64,
}

#[must_use]
pub fn run_cli(args: &RunArgs) -> ExitCode {
    match execute_cli(args, false) {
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

#[must_use]
pub fn run_tick(args: &RunArgs) -> ExitCode {
    if !args.dry_run {
        let _ = writeln!(io::stderr().lock(), "tick: --dry-run is required");
        return ExitCode::FAILURE;
    }
    match execute_cli(args, true) {
        Ok(output) if writeln!(io::stdout().lock(), "{output}").is_ok() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "tick: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute_cli(args: &RunArgs, preview: bool) -> Result<String, RunError> {
    if args.timeout_secs == 0 {
        return Err(RunError::InvalidConfig {
            reason: "timeout_secs must be >= 1",
        });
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

    let now = now_utc_timestamp().map_err(RunError::Digest)?;
    let herdr = HerdrSnapshotReader::new();
    let codexbar = SystemCodexbarRunner::new();
    let dispatcher: Box<dyn WakeupDispatcher> = if preview
        || args.delivery.observation_only
        || !adapters
            .iter()
            .any(|adapter| adapter.adapter_id() == AdapterId::Github)
    {
        Box::new(DisabledWakeupDispatcher)
    } else {
        Box::new(
            RoutedWebhookDispatcher::from_env_for_mode(
                mode,
                Duration::from_secs(args.timeout_secs),
                sources.webhook_routing.clone(),
            )
            .map_err(|err| RunError::WakeupDispatch {
                message: err.to_string(),
            })?,
        )
    };

    let dispatcher: Box<dyn WakeupDispatcher> = if let Some(config) = sources
        .dispatch
        .clone()
        .filter(|_| !preview && !args.delivery.observation_only)
    {
        Box::new(WorkflowDispatcher {
            config,
            commands: SystemDispatchCommand {
                timeout: Duration::from_secs(args.timeout_secs.max(12)),
            },
            notifications: dispatcher,
        })
    } else {
        dispatcher
    };

    let policies = RunPolicies {
        planning: sources.planning.clone(),
        wakeup: sources.planning.wakeup,
        budget: budget_policy,
        blocked: blocked_config,
    };
    let adapter_refs: Vec<_> = adapters.iter().map(AsRef::as_ref).collect();
    let cleanup = CleanupConfig {
        repositories: sources.cleanup_repos,
        timeout: Duration::from_secs(args.timeout_secs),
    };
    let report = if preview {
        preview_pass(&store, now, &herdr, &adapter_refs, &codexbar, &policies)?
    } else {
        execute_run_pass(
            &store,
            now,
            &herdr,
            &adapter_refs,
            &codexbar,
            dispatcher.as_ref(),
            RunPassOptions {
                planning: &policies.planning,
                policy: &policies.wakeup,
                blocked_config: policies.blocked,
                budget_policy: Some(&policies.budget),
                cleanup: Some(&cleanup),
                incidents: sources
                    .incidents
                    .as_ref()
                    .filter(|_| !args.delivery.observation_only),
            },
        )?
    };

    if args.json {
        serde_json::to_string(&report).map_err(|err| RunError::InvalidJson {
            message: format!("failed to serialize RunReport: {err}"),
        })
    } else {
        Ok(format_human_summary(&report))
    }
}

fn build_adapters(
    args: &RunArgs,
    sources: &RunSources,
) -> Result<Vec<Box<dyn AdapterSource>>, RunError> {
    let mut adapters: Vec<Box<dyn AdapterSource>> = Vec::new();
    if let Some(team) = &sources.linear_team {
        let mut config = LinearConfig::new(team.clone()).map_err(RunError::Linear)?;
        if let Some(workspace) = &sources.linear_workspace {
            config = config
                .with_workspace(workspace.clone())
                .map_err(RunError::Linear)?;
        }
        if let Some(assignee) = &sources.linear_assignee_id {
            config = config
                .with_assignee_id(assignee.clone())
                .map_err(RunError::Linear)?;
        }
        adapters.push(Box::new(LinearAdapterSource::new(
            config,
            LinearCliTransport::new(Duration::from_secs(args.timeout_secs)),
        )));
    }
    if !sources.github_repos.is_empty() {
        let repos = sources
            .github_repos
            .iter()
            .map(|raw| GithubRepo::parse(raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Digest)?;
        let config = DigestConfig::new(repos)
            .map_err(RunError::Digest)?
            .with_include_issues(!args.no_issues)
            .with_min_remaining_percent(args.min_remaining_percent)
            .map_err(RunError::Digest)?;
        adapters.push(Box::new(GithubAdapterSource::new(
            config,
            GhCliTransport::new(Duration::from_secs(args.timeout_secs)),
        )));
    }
    if !sources.bitbucket_repos.is_empty() || sources.bitbucket_discover {
        let repositories = sources
            .bitbucket_repos
            .iter()
            .map(|name| RepositoryId::parse(name.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(RunError::Validation)?;
        let config = BitbucketConfig::cloud_sources(repositories, sources.bitbucket_discover)
            .and_then(|config| {
                config.with_polling(
                    args.bitbucket.poll_interval_secs,
                    args.bitbucket.requests_per_hour,
                    args.bitbucket.max_requests_per_pass,
                )
            })
            .map_err(RunError::Bitbucket)?;
        adapters.push(Box::new(BitbucketAdapterSource::new(
            config,
            BktCliTransport::new(
                Duration::from_secs(args.timeout_secs),
                args.bitbucket.bkt_context.clone(),
            ),
        )));
    }

    Ok(adapters)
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
    let label = if report.preview {
        "tick --dry-run"
    } else {
        "run"
    };
    let herdr_agents = report.herdr.map_or(0, |counters| counters.agents);
    let (supervisor_agents, manual_agents) = report.plan.as_ref().map_or((0, 0), |plan| {
        (plan.capacity.active.used, plan.capacity.manual)
    });
    let mut summary = format!(
        "{label} [{} {}]: events_detected={} decisions_needed={} (created={}, obsoleted={}, deferred={}) wakeups={} route={} herdr_agents={herdr_agents} supervisor_agents={supervisor_agents} manual_agents={manual_agents}",
        report.mode,
        report.status,
        report.counters.events_detected,
        report.counters.decisions_needed,
        report.counters.decisions_created,
        report.counters.decisions_obsoleted,
        report.counters.decisions_deferred,
        report.counters.wakeups,
        route_agent,
    );
    if let Some(plan) = &report.plan {
        for item in &plan.items {
            if item.profile.is_some() || !item.skipped_profiles.is_empty() {
                use std::fmt::Write as _;
                let selected = item
                    .profile
                    .as_ref()
                    .map_or_else(|| "no agent available".to_owned(), ToString::to_string);
                let _ = write!(
                    summary,
                    "\n{}: {} · {}",
                    item.candidate.work_id,
                    selected,
                    item.reason.as_str()
                );
                if !item.skipped_profiles.is_empty() {
                    let skipped = item
                        .skipped_profiles
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = write!(summary, " · skipped {skipped}");
                }
            }
        }
    }
    for delivery in &report.webhook_deliveries {
        use std::fmt::Write as _;
        let _ = write!(
            summary,
            "\nwebhook: destination={}",
            delivery.destination_label()
        );
        if let Some(context) = &delivery.context {
            let _ = write!(summary, " context={context}");
        }
        let _ = write!(
            summary,
            " status={} delivery_id={} decisions={}",
            delivery.status_code,
            delivery.delivery_id,
            delivery.decisions.len()
        );
    }
    summary
}

fn source_overrides(args: &RunArgs) -> SourceOverrides {
    SourceOverrides {
        config: args.config.clone(),
        repos: args.repos.clone(),
        bitbucket_repos: args.bitbucket.bitbucket_repos.clone(),
        bitbucket_discover: args.bitbucket.bitbucket_discover,
        linear_team: args.linear_team.clone(),
        linear_workspace: args.linear_workspace.clone(),
        linear_assignee_id: args.linear_assignee_id.clone(),
    }
}

fn state_store(args: &RunArgs, mode: RunMode) -> Result<StateStore, RunError> {
    args.state_dir.as_ref().map_or_else(
        || StateStore::default_for_mode(mode).map_err(RunError::Store),
        |root| Ok(StateStore::new(root, mode)),
    )
}

#[cfg(test)]
mod tests;
