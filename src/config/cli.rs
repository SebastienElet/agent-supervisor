use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use clap::Args;

use super::{ConfigError, WorkflowConfig};

#[derive(Debug, Clone, Args)]
pub struct ValidateArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Trusted directory (default: ~/.config/agent-supervisor)"
    )]
    pub config_dir: Option<PathBuf>,
}

#[must_use]
pub fn run_validate(args: &ValidateArgs) -> ExitCode {
    let result = args
        .config_dir
        .clone()
        .map_or_else(
            || {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".config/agent-supervisor"))
                    .ok_or_else(|| {
                        ConfigError("HOME is unavailable; supply --config-dir PATH".to_owned())
                    })
            },
            Ok,
        )
        .and_then(|path| WorkflowConfig::load(&path));
    match result {
        Ok(_) => match writeln!(io::stdout().lock(), "Workflow configuration is valid") {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "validate: cannot write result: {error}"
                );
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "validate: {error}");
            ExitCode::FAILURE
        }
    }
}
