use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use clap::Args;

use agent_supervisor_runtime::config_tools::validate_config_dir;

#[derive(Debug, Clone, Args)]
pub(crate) struct ValidateArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Trusted directory (default: ~/.config/agent-supervisor)"
    )]
    pub config_dir: Option<PathBuf>,
}

fn resolve_config_dir(config_dir: Option<&PathBuf>) -> Result<PathBuf, String> {
    config_dir.cloned().map_or_else(
        || {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config/agent-supervisor"))
                .ok_or_else(|| "HOME is unavailable; supply --config-dir PATH".to_owned())
        },
        Ok,
    )
}

#[must_use]
pub(crate) fn run_validate(args: &ValidateArgs) -> ExitCode {
    let result =
        resolve_config_dir(args.config_dir.as_ref()).and_then(|path| validate_config_dir(&path));
    match result {
        Ok(()) => match writeln!(io::stdout().lock(), "Configuration is valid") {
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
