use agent_supervisor_collect::github::now_utc_timestamp;
use agent_supervisor_config::{WorkflowConfig, WorkflowForge};
use agent_supervisor_forge::{Bitbucket, CodexAgent, ForgePort, Github, Result, Target};
use agent_supervisor_process::command::SystemJsonCommandRunner;
use agent_supervisor_runtime::pr_review::{Outcome, advance};
use agent_supervisor_store::store::{
    MachineState, RunLockAcquisition, RunMode, StateStore, default_state_root,
};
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

fn parse_forge(value: &str) -> Result<WorkflowForge> {
    match value {
        "github" => Ok(WorkflowForge::Github),
        "bitbucket" => Ok(WorkflowForge::Bitbucket),
        _ => Err(format!("unsupported forge {value:?}")),
    }
}

#[derive(Debug, Clone, Args)]
pub struct PrReviewArgs {
    #[arg(long)]
    pub config_dir: PathBuf,
    #[arg(long)]
    pub context: String,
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

fn run(args: &PrReviewArgs) -> Result<Outcome> {
    let root = args
        .state_dir
        .clone()
        .map_or_else(default_state_root, Ok)
        .map_err(|e| e.to_string())?;
    let store = StateStore::new(root, RunMode::Live);
    let RunLockAcquisition::Acquired(lock) =
        store.try_acquire_run_lock().map_err(|e| e.to_string())?
    else {
        return Err("Supervisor is busy".into());
    };
    let now = now_utc_timestamp().map_err(|e| e.to_string())?;
    let mut state = lock
        .load_state()
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| MachineState::empty(RunMode::Live, now));
    if state
        .planning()
        .incidents
        .fix_work
        .contains_key(&format!("{}#{}", args.repo, args.pr))
    {
        return Ok(Outcome::Human("Incident-loop fixes require a regression test and human review; automatic approval and merge are disabled".into()));
    }
    let target = Target {
        context: args.context.clone(),
        forge: args.forge,
        repository: args.repo.clone(),
        number: args.pr,
        bot: args.bot.clone(),
    };
    let key = format!(
        "{}/{:?}/{}/{}#{}",
        target.context, target.forge, target.bot, target.repository, target.number
    );
    let mut progress = state
        .planning()
        .pr_reviews
        .get(&key)
        .cloned()
        .unwrap_or_default();
    let commands = SystemJsonCommandRunner {
        timeout: Duration::from_secs(30),
    };
    let github = Github {
        commands: &commands,
    };
    let bitbucket = Bitbucket {
        commands: &commands,
        context: &args.context,
    };
    let forge: &dyn ForgePort = match args.forge {
        WorkflowForge::Github => &github,
        WorkflowForge::Bitbucket => &bitbucket,
    };
    let coding = CodexAgent {
        timeout: Duration::from_secs(args.timeout_secs),
    };
    for _ in 0..3 {
        let config = WorkflowConfig::load(&args.config_dir).map_err(|e| e.to_string())?;
        let outcome = advance(
            &config,
            &target,
            forge,
            &coding,
            &mut progress,
            &mut |progress| {
                state
                    .planning_mut()
                    .pr_reviews
                    .insert(key.clone(), progress.clone());
                lock.save_state(&state).map_err(|e| e.to_string())
            },
        )?;
        if outcome != Outcome::Reverify {
            return Ok(outcome);
        }
    }
    Ok(Outcome::Reverify)
}

#[must_use]
pub fn run_cli(args: &PrReviewArgs) -> ExitCode {
    match run(args) {
        Ok(outcome) => match serde_json::to_writer(io::stdout().lock(), &outcome) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        Err(failure) => {
            let _ = writeln!(io::stderr().lock(), "pr-review: {failure}");
            ExitCode::FAILURE
        }
    }
}
