mod config;
mod digest;
mod doctor;
mod events;
mod forge;
mod inspect;
mod linear;
mod resume_review;
mod route;
mod run;
mod setup;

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
    #[command(about = "Validate trusted config.toml, webhook secrets, workflows and prompts")]
    Validate(config::ValidateArgs),
    #[command(about = "Check runtime prerequisites, configuration, tools, checkouts and scheduler")]
    Doctor(doctor::DoctorArgs),
    #[command(
        about = "Initialize trusted config.toml, state directory, optional scheduler service and run doctor"
    )]
    Setup(setup::SetupArgs),
    #[command(
        about = "Run an opted-in review workflow with revision-bound forge gates",
        long_about = "Run an opted-in review workflow with revision-bound forge gates.\n\nAutomated codex exec reviews run read-only and isolated (--ignore-user-config, --ignore-rules, cleared environment, separate agent_home), so they do not load global AGENTS.md or skills automatically. Supply instruction or criteria Markdown files explicitly via the workflow step's prompt and prompt_files fields in config.toml."
    )]
    Review(forge::ReviewArgs),
    #[command(
        about = "Record local agent decision events (questions, review stops, follow-up dispositions and Linear update slots)"
    )]
    Events(events::EventsArgs),
    #[command(
        about = "Acknowledge a parked direct review question and authorize one bounded continuation"
    )]
    ResumeReview(resume_review::ResumeReviewArgs),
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
        SupervisorCommand::Doctor(args) => doctor::run_cli(&args),
        SupervisorCommand::Setup(args) => setup::run_cli(&args),
        SupervisorCommand::Review(args) => forge::run_cli(&args),
        SupervisorCommand::Events(args) => events::run_cli(&args),
        SupervisorCommand::ResumeReview(args) => resume_review::run_cli(&args),
    }
}
