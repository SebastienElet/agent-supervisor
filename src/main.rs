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
    #[command(about = "Choose an agent from available quotas (not implemented)")]
    Route,
    #[command(about = "Summarize repository activity (not implemented)")]
    Digest,
    #[command(about = "Evaluate events and decisions (not implemented)")]
    Run,
}

fn main() -> ExitCode {
    let command = match Cli::parse().command {
        SupervisorCommand::Route => "route",
        SupervisorCommand::Digest => "digest",
        SupervisorCommand::Run => "run",
    };
    let _ = writeln!(io::stderr().lock(), "{command}: not implemented yet");
    ExitCode::FAILURE
}
