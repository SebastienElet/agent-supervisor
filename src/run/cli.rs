use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::Args;

use agent_supervisor_collect::{
    bitbucket::{
        BitbucketConfig, BktCliTransport, DEFAULT_MAX_REQUESTS_PER_PASS,
        DEFAULT_POLL_INTERVAL_SECS, DEFAULT_REQUESTS_PER_HOUR,
    },
    github::{
        DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, GhCliTransport,
        GithubRepo,
    },
    linear::LinearCliTransport,
};
use agent_supervisor_domain::{RepositoryId, now_utc_timestamp};
use agent_supervisor_planning::budget::{
    BudgetPolicy, DEFAULT_WEEKLY_MORNING_REPORTS_COST_PERCENT, PLAN_WAKEUP_COST_HIGH_PERCENT,
};
use agent_supervisor_process::{herdr::HerdrSnapshotReader, route::SystemCodexbarRunner};
use agent_supervisor_runtime::{
    cleanup::CleanupConfig,
    lifecycle::GithubLifecycleRuntime,
    run::{
        AdapterSource, BitbucketAdapterSource, BlockedConfig, DEFAULT_BLOCKED_THRESHOLD_SECS,
        DisabledWakeupDispatcher, GithubAdapterSource, LinearAdapterSource, RunError,
        RunPassOptions, RunPolicies, WakeupDispatcher,
        dispatch::{SystemDispatchCommand, WorkflowDispatcher},
        execute_run_pass_with_lifecycle, preview_pass_with_session_events,
        sources::{RunSources, SourceOverrides},
    },
    self_update::{DEFAULT_BUILD_TIMEOUT_SECS, SelfUpdateReport, SelfUpdateRunConfig},
    webhook::RoutedWebhookDispatcher,
};
use agent_supervisor_store::store::{RunMode, StateStore};

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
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
pub fn run_cli(args: &RunArgs) -> ExitCode {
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
pub fn run_tick(args: &RunArgs) -> ExitCode {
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
    let herdr = HerdrSnapshotReader::new();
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
        .map(|config| self_update_config(args, config));
    let report = if preview {
        preview_pass_with_session_events(
            &store,
            now,
            &herdr,
            &adapter_refs,
            &codexbar,
            &policies,
            sources.session_events,
        )?
    } else {
        let options = RunPassOptions {
            planning: &policies.planning,
            policy: &policies.wakeup,
            blocked_config: policies.blocked,
            blocked_scope: Some(&policies.blocked_scope),
            budget_policy: Some(&policies.budget),
            cleanup: Some(&cleanup),
            incidents: sources
                .incidents
                .as_ref()
                .filter(|_| !args.delivery.observation_only),
            self_update: self_update.as_ref(),
            session_events: sources.session_events,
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

fn build_dispatcher(
    args: &RunArgs,
    sources: &RunSources,
    mode: RunMode,
    preview: bool,
) -> Result<Box<dyn WakeupDispatcher>, RunError> {
    let base: Box<dyn WakeupDispatcher> = if preview || args.delivery.observation_only {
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
    if let Some(config) = sources
        .dispatch
        .clone()
        .filter(|_| !preview && !args.delivery.observation_only)
    {
        Ok(Box::new(WorkflowDispatcher {
            config,
            commands: SystemDispatchCommand {
                timeout: Duration::from_secs(args.timeout_secs.max(12)),
            },
            notifications: base,
        }))
    } else {
        Ok(base)
    }
}

fn self_update_config(
    args: &RunArgs,
    config: &agent_supervisor_config::SelfUpdateConfig,
) -> SelfUpdateRunConfig {
    SelfUpdateRunConfig {
        checkout: config.checkout.clone(),
        current_exe: std::env::current_exe().ok(),
        git_timeout: Duration::from_secs(args.timeout_secs),
        build_timeout: Duration::from_secs(DEFAULT_BUILD_TIMEOUT_SECS),
    }
}

fn build_adapters(
    args: &RunArgs,
    sources: &RunSources,
) -> Result<Vec<Box<dyn AdapterSource>>, RunError> {
    let mut adapters: Vec<Box<dyn AdapterSource>> = Vec::new();
    if let Some(config) = sources.linear_config()? {
        adapters.push(Box::new(LinearAdapterSource::new(
            config,
            LinearCliTransport::new(Duration::from_secs(args.timeout_secs))
                .with_bitbucket_context(sources.bitbucket.bkt_context.clone()),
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
                    sources
                        .bitbucket
                        .poll_interval_secs
                        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
                    sources
                        .bitbucket
                        .requests_per_hour
                        .unwrap_or(DEFAULT_REQUESTS_PER_HOUR),
                    sources
                        .bitbucket
                        .max_requests_per_pass
                        .unwrap_or(DEFAULT_MAX_REQUESTS_PER_PASS),
                )
            })
            .map_err(RunError::Bitbucket)?;
        let review_repositories = sources
            .planning
            .repositories
            .keys()
            .filter(|repository| sources.planning.requested_reviewer(repository).is_some())
            .cloned()
            .collect();
        let config = config.with_review_repositories(review_repositories);
        adapters.push(Box::new(BitbucketAdapterSource::new(
            config,
            BktCliTransport::new(
                Duration::from_secs(args.timeout_secs),
                sources.bitbucket.bkt_context.clone(),
            ),
        )));
    }

    Ok(adapters)
}

mod summary;
use summary::{format_human_summary, format_self_update};
fn source_overrides(args: &RunArgs) -> SourceOverrides {
    SourceOverrides {
        config: args.config.clone(),
        repos: args.repos.clone(),
        bitbucket_repos: args.bitbucket.bitbucket_repos.clone(),
        bitbucket_discover: args.bitbucket.bitbucket_discover,
        bitbucket_bkt_context: args.bitbucket.bkt_context.clone(),
        bitbucket_poll_interval_secs: args.bitbucket.poll_interval_secs,
        bitbucket_requests_per_hour: args.bitbucket.requests_per_hour,
        bitbucket_max_requests_per_pass: args.bitbucket.max_requests_per_pass,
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
