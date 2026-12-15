use std::{
    io::{self, Write},
    process::ExitCode,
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
    #[command(about = "Summarize repository activity (not implemented)")]
    Digest,
    #[command(about = "Evaluate events and decisions (not implemented)")]
    Run,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        SupervisorCommand::Route { json } => agent_supervisor::route::run_cli(json),
        SupervisorCommand::Digest => {
            let _ = writeln!(io::stderr().lock(), "digest: not implemented yet");
            ExitCode::FAILURE
        }
        SupervisorCommand::Run => {
            let _ = writeln!(io::stderr().lock(), "run: not implemented yet");
            ExitCode::FAILURE
        }
    }
}
