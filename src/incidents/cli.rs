use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::{Args, Parser, Subcommand};

use super::{Evidence, GithubIssues, collect::checkpoint};
use crate::{
    run::{RunArgs, dispatch::SystemDispatchCommand, sources::RunSources},
    store::{RunLockAcquisition, RunMode, StateStore},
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
        #[arg(value_enum)]
        evidence: Evidence,
    },
    BindFix {
        id: String,
        work: String,
    },
    Publish,
}

#[derive(Parser)]
struct RunOptions {
    #[command(flatten)]
    run: RunArgs,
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
        IncidentCommand::Publish => {
            if args.dry_run {
                return Err("Dry-run publication is disabled".into());
            }
            let mut run = RunOptions::try_parse_from(["run"])
                .map_err(|error| error.to_string())?
                .run;
            run.config.clone_from(&args.config);
            let sources = RunSources::load(&run).map_err(|error| error.to_string())?;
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
                    commands: &SystemDispatchCommand {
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
