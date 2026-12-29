use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::now_utc_timestamp;
use agent_supervisor_forge::{Bitbucket, CodexAgent, ForgePort, Github, Result, Target};
use agent_supervisor_process::command::SystemJsonCommandRunner;
use agent_supervisor_runtime::review::{Outcome, advance_unlocked};
use agent_supervisor_store::store::{RunMode, StateStore, default_state_root};
use clap::{
    Args,
    builder::{PossibleValuesParser, TypedValueParser as _},
};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

const REVIEW_RUN_LOCK_WAIT_SECS: u64 = 5;

fn parse_forge(value: &str) -> Result<WorkflowForge> {
    match value {
        "github" => Ok(WorkflowForge::Github),
        "bitbucket" => Ok(WorkflowForge::Bitbucket),
        _ => Err(format!("unsupported forge {value:?}")),
    }
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReviewArgs {
    #[arg(long, required_unless_present = "config", conflicts_with = "config")]
    pub config_dir: Option<PathBuf>,
    #[arg(
        long,
        required_unless_present = "config_dir",
        conflicts_with = "config_dir"
    )]
    pub config: Option<PathBuf>,
    #[arg(long)]
    pub context: String,
    #[arg(long)]
    pub bkt_context: Option<String>,
    #[arg(
        long,
        default_value = "github",
        value_parser = PossibleValuesParser::new(["github", "bitbucket"]).try_map(|value| parse_forge(&value))
    )]
    pub forge: WorkflowForge,
    #[arg(long)]
    pub repo: String,
    #[arg(long)]
    pub bot: String,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub pr: u64,
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_secs: u64,
}

fn run(args: &ReviewArgs) -> Result<Outcome> {
    let root = args
        .state_dir
        .clone()
        .map_or_else(default_state_root, Ok)
        .map_err(|e| e.to_string())?;
    let store = StateStore::new(root, RunMode::Live);
    let now = now_utc_timestamp().map_err(|e| e.to_string())?;
    let target = Target {
        context: args.context.clone(),
        forge: args.forge,
        repository: args.repo.clone(),
        number: args.pr,
        bot: args.bot.clone(),
    };
    let commands = SystemJsonCommandRunner {
        timeout: Duration::from_secs(30),
    };
    let github = Github {
        commands: &commands,
    };
    let bitbucket = Bitbucket {
        commands: &commands,
        context: args.bkt_context.as_deref().unwrap_or(&args.context),
    };
    let forge: &dyn ForgePort = match args.forge {
        WorkflowForge::Github => &github,
        WorkflowForge::Bitbucket => &bitbucket,
    };
    let coding = CodexAgent {
        timeout: Duration::from_secs(args.timeout_secs),
    };
    let config = match (&args.config, &args.config_dir) {
        (Some(path), None) => WorkflowConfig::load_file(path),
        (None, Some(dir)) => WorkflowConfig::load(dir),
        _ => return Err("Specify either --config or --config-dir".into()),
    }
    .map_err(|error| error.to_string())?;
    advance_unlocked(
        &store,
        &config,
        &target,
        forge,
        &coding,
        &now,
        Duration::from_secs(REVIEW_RUN_LOCK_WAIT_SECS),
    )
}

#[must_use]
pub(crate) fn run_cli(args: &ReviewArgs) -> ExitCode {
    match run(args) {
        Ok(outcome) => match serde_json::to_writer(io::stdout().lock(), &outcome) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Err(failure) => {
            let _ = writeln!(io::stderr().lock(), "review: {failure}");
            ExitCode::FAILURE
        }
    }
}
