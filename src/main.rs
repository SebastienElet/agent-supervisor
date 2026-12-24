mod config;
mod digest;
mod events;
mod experiment;
mod forge;
mod incidents;
mod inspect;
mod linear;
mod route;
mod run;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::{
    digest::{DigestArgs, run_cli as run_digest_cli},
    inspect::{StatusArgs, TopArgs, run_status, run_top},
    run::{RunArgs, run_cli as run_supervisor_cli},
};

#[derive(Parser)]
#[command(version = agent_supervisor_domain::CLI_VERSION, about)]
struct Cli {
    #[command(subcommand)]
    command: SupervisorCommand,
}

#[derive(Subcommand)]
enum SupervisorCommand {
    #[command(about = "Choose an agent from available quotas")]
    Route {
        #[arg(long, help = "Emit the routing decision as JSON")]
        json: bool,
    },
    #[command(about = "Collect normalized GitHub or Bitbucket repository activity")]
    Digest(DigestArgs),
    #[command(about = "Collect normalized Linear ticket activity through the local CLI")]
    DigestLinear(linear::LinearArgs),
    #[command(about = "Compare state, produce events and decisions")]
    Run(RunArgs),
    #[command(about = "Simulate one full pass without persisting or dispatching")]
    Tick(RunArgs),
    #[command(about = "Explain planning decisions and resolved workflow fields")]
    Explain(inspect::ExplainArgs),
    #[command(about = "Read health and counters from local state")]
    Status(StatusArgs),
    #[command(about = "Inspect and control the supervisor in a live terminal UI")]
    Top(TopArgs),
    #[command(
        about = "Validate trusted TOML configuration, webhook secrets, workflows and prompts"
    )]
    Validate(config::ValidateArgs),
    #[command(about = "Migrate legacy JSON and loose webhook configuration files to TOML")]
    Migrate(config::MigrateArgs),
    #[command(about = "Run an opted-in review workflow with revision-bound forge gates")]
    Review(forge::ReviewArgs),
    #[command(about = "Diagnose blocked incidents and publish sanitized harness evidence")]
    Incidents(incidents::IncidentArgs),
    #[command(about = "Ingest optional native coding-agent session events")]
    Events(events::EventsArgs),
    #[command(about = "Run opt-in isolated adapter comparison experiments")]
    Experiment(experiment::ExperimentArgs),
}

fn main() -> ExitCode {
    match Cli::parse().command {
        SupervisorCommand::Route { json } => route::run_cli(json),
        SupervisorCommand::Digest(args) => run_digest_cli(&args),
        SupervisorCommand::DigestLinear(args) => linear::run_cli(&args),
        SupervisorCommand::Run(args) => run_supervisor_cli(&args),
        SupervisorCommand::Tick(args) => run::run_tick(&args),
        SupervisorCommand::Explain(args) => inspect::run_explain(&args),
        SupervisorCommand::Status(args) => run_status(&args),
        SupervisorCommand::Top(args) => run_top(&args),
        SupervisorCommand::Validate(args) => config::run_validate(&args),
        SupervisorCommand::Migrate(args) => config::run_migrate(&args),
        SupervisorCommand::Review(args) => forge::run_cli(&args),
        SupervisorCommand::Incidents(args) => incidents::run_cli(&args),
        SupervisorCommand::Events(args) => events::run_cli(&args),
        SupervisorCommand::Experiment(args) => experiment::run_cli(&args),
    }
}
