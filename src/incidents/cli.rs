use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::{
    Args, Subcommand, ValueEnum,
    builder::{EnumValueParser, TypedValueParser},
};

use agent_supervisor_collect::github::GithubRepo;
use agent_supervisor_domain::RepositoryId;
use agent_supervisor_forge::incidents::GithubIssues;
use agent_supervisor_process::command::SystemJsonCommandRunner;
use agent_supervisor_runtime::{
    incidents::publish_checkpoint as checkpoint,
    run::sources::{RunSources, SourceOverrides},
};
use agent_supervisor_store::{
    incidents::{Evidence, FixScope, ValidatedFix},
    store::{MachineState, RunLockAcquisition, RunMode, StateStore},
};

#[derive(Debug, Args)]
pub struct IncidentArgs {
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    #[arg(long)]
    pub config: Option<PathBuf>,
    #[arg(long)]
    pub dry_run: bool,
    #[command(subcommand)]
    pub command: IncidentCommand,
}

#[derive(Debug, Subcommand)]
pub enum IncidentCommand {
    List,
    Qualify {
        id: String,
        #[arg(value_parser = EnumValueParser::<EvidenceArg>::new().map(Evidence::from))]
        evidence: Evidence,
    },
    BindFix {
        id: String,
        work: String,
    },
    RecordFix(FixArgs),
    Publish,
}

#[derive(Debug, Args)]
pub struct FixArgs {
    id: String,
    pull_request: String,
    #[arg(long)]
    regression_test: String,
    #[arg(long, value_parser = EnumValueParser::<ScopeArg>::new().map(FixScope::from))]
    scope: FixScope,
    #[arg(long)]
    fixed_version: String,
}

fn execute(args: &IncidentArgs) -> Result<String, String> {
    let mode = if args.dry_run {
        RunMode::DryRun
    } else {
        RunMode::Live
    };
    let store = match &args.state_dir {
        Some(root) => StateStore::new(root, mode),
        None => StateStore::default_for_mode(mode).map_err(|error| error.to_string())?,
    };
    let lock = match store
        .try_acquire_run_lock()
        .map_err(|error| error.to_string())?
    {
        RunLockAcquisition::Acquired(lock) => lock,
        RunLockAcquisition::Busy => return Err("Supervisor pass is active".into()),
    };
    let mut state = lock
        .load_state()
        .map_err(|error| error.to_string())?
        .ok_or("Run the supervisor before inspecting incidents")?;
    match &args.command {
        IncidentCommand::List => {}
        IncidentCommand::Qualify { id, evidence } => {
            state.planning_mut().incidents.qualify(id, *evidence)?;
            lock.save_state(&state).map_err(|error| error.to_string())?;
        }
        IncidentCommand::BindFix { id, work } => {
            state.planning_mut().incidents.bind_fix(id, work)?;
            lock.save_state(&state).map_err(|error| error.to_string())?;
        }
        IncidentCommand::RecordFix(fix) => {
            record_fix(&mut state, fix)?;
            lock.save_state(&state).map_err(|error| error.to_string())?;
        }
        IncidentCommand::Publish => {
            if args.dry_run {
                return Err("Dry-run publication is disabled".into());
            }
            let sources = RunSources::load(&SourceOverrides {
                config: args.config.clone(),
                ..SourceOverrides::default()
            })
            .map_err(|error| error.to_string())?;
            let config = sources
                .incidents
                .as_ref()
                .ok_or("Configure incidents.target and incidents.allowed_sources")?;
            checkpoint(
                &lock,
                &mut state,
                config,
                &sources.planning,
                &GithubIssues {
                    commands: &SystemJsonCommandRunner {
                        timeout: Duration::from_secs(20),
                    },
                },
            )?;
        }
    }
    let output = serde_json::to_string_pretty(&state.planning().incidents)
        .map_err(|error| error.to_string())?;
    lock.release().map_err(|error| error.to_string())?;
    Ok(output)
}

fn record_fix(state: &mut MachineState, args: &FixArgs) -> Result<(), String> {
    let FixArgs {
        id,
        pull_request,
        regression_test,
        scope,
        fixed_version,
    } = args;
    let (repo, number) = pull_request
        .rsplit_once('#')
        .ok_or("Fix requires OWNER/REPO#NUMBER")?;
    let repository = RepositoryId::parse(repo).map_err(|_| "Invalid fix repository")?;
    GithubRepo::from_repository_id(&repository).map_err(|_| "Invalid fix repository")?;
    if number.starts_with('0') {
        return Err("Invalid fix PR number".into());
    }
    let number = number
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or("Invalid fix PR number")?;
    let incident = state
        .planning()
        .incidents
        .incidents
        .get(id)
        .ok_or("Unknown incident")?;
    if incident.target.as_ref() != Some(&repository) {
        return Err("Fix repository differs from the original issue target".into());
    }
    let (merged_at, merge_commit) = GithubIssues {
        commands: &SystemJsonCommandRunner {
            timeout: Duration::from_secs(20),
        },
    }
    .verify_merge(&repository, number)?;
    let fix = ValidatedFix {
        fingerprint: incident.fingerprint.clone(),
        step: incident.step.clone(),
        component: incident.evidence.component().into(),
        source: incident.source.clone(),
        repository,
        pull_request: number,
        merged_at,
        merge_commit,
        regression_test: regression_test.clone(),
        scope: *scope,
        fixed_version: fixed_version.clone(),
    };
    state.planning_mut().incidents.record_fix(id, fix)
}

#[must_use]
pub fn run_cli(args: &IncidentArgs) -> ExitCode {
    match execute(args) {
        Ok(output) if writeln!(io::stdout().lock(), "{output}").is_ok() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "incidents: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Clone, ValueEnum)]
enum EvidenceArg {
    Unknown,
    StartUnverified,
    MissingPullRequest,
    FixBlocked,
    InfrastructureUnavailable,
    RegressionFailed,
}

impl From<EvidenceArg> for Evidence {
    fn from(value: EvidenceArg) -> Self {
        match value {
            EvidenceArg::Unknown => Self::Unknown,
            EvidenceArg::StartUnverified => Self::StartUnverified,
            EvidenceArg::MissingPullRequest => Self::MissingPullRequest,
            EvidenceArg::FixBlocked => Self::FixBlocked,
            EvidenceArg::InfrastructureUnavailable => Self::InfrastructureUnavailable,
            EvidenceArg::RegressionFailed => Self::RegressionFailed,
        }
    }
}

#[derive(Clone, ValueEnum)]
enum ScopeArg {
    Harness,
    Repository,
}

impl From<ScopeArg> for FixScope {
    fn from(value: ScopeArg) -> Self {
        match value {
            ScopeArg::Harness => Self::Harness,
            ScopeArg::Repository => Self::Repository,
        }
    }
}
