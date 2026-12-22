use std::process::ExitCode;

use agent_supervisor::{
    digest::{DigestArgs, run_cli as run_digest_cli},
    inspect::{StatusArgs, TopArgs, run_status, run_top},
    run::{RunArgs, run_cli as run_supervisor_cli},
};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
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
    DigestLinear(agent_supervisor::linear::LinearArgs),
    #[command(about = "Compare state, produce events and decisions")]
    Run(RunArgs),
    #[command(about = "Simulate one full pass without persisting or dispatching")]
    Tick(RunArgs),
    #[command(about = "Explain planning decisions and resolved workflow fields")]
    Explain(agent_supervisor::inspect::ExplainArgs),
    #[command(about = "Read health and counters from local state")]
    Status(StatusArgs),
    #[command(about = "Release a completed reservation so its work can be evaluated again")]
    ReleaseReservation(agent_supervisor::control::ReleaseReservationArgs),
    #[command(about = "Inspect and control the supervisor in a live terminal UI")]
    Top(TopArgs),
    #[command(about = "Validate trusted TOML workflows, prompts and repository rules")]
    Validate(agent_supervisor::config::ValidateArgs),
    #[command(about = "Run an opted-in review/fix workflow with revision-bound forge gates")]
    PrFix(agent_supervisor::forge::PrFixArgs),
    #[command(about = "Diagnose blocked incidents and publish sanitized harness evidence")]
    Incidents(agent_supervisor::incidents::IncidentArgs),
}

fn main() -> ExitCode {
    match Cli::parse().command {
        SupervisorCommand::Route { json } => agent_supervisor::route::run_cli(json),
        SupervisorCommand::Digest(args) => run_digest_cli(&args),
        SupervisorCommand::DigestLinear(args) => agent_supervisor::linear::run_cli(&args),
        SupervisorCommand::Run(args) => run_supervisor_cli(&args),
        SupervisorCommand::Tick(args) => agent_supervisor::run::run_tick(&args),
        SupervisorCommand::Explain(args) => agent_supervisor::inspect::run_explain(&args),
        SupervisorCommand::Status(args) => run_status(&args),
        SupervisorCommand::ReleaseReservation(args) => {
            agent_supervisor::control::run_release_reservation(&args)
        }
        SupervisorCommand::Top(args) => run_top(&args),
        SupervisorCommand::Validate(args) => agent_supervisor::config::run_validate(&args),
        SupervisorCommand::PrFix(args) => agent_supervisor::forge::run_cli(&args),
        SupervisorCommand::Incidents(args) => agent_supervisor::incidents::run_cli(&args),
    }
}
