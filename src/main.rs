use std::{
    io::{self, Write},
    process::ExitCode,
};

use agent_supervisor::digest::{DigestArgs, run_cli as run_digest_cli};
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
    #[command(about = "Collect normalized GitHub pull request and issue activity")]
    Digest(DigestArgs),
    #[command(about = "Evaluate events and decisions (not implemented)")]
    Run,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        SupervisorCommand::Route { json } => agent_supervisor::route::run_cli(json),
        SupervisorCommand::Digest(args) => run_digest_cli(&args),
        SupervisorCommand::Run => {
            let _ = writeln!(io::stderr().lock(), "run: not implemented yet");
            ExitCode::FAILURE
        }
    }
}
