use agent_supervisor_collect::linear::{
    LinearCliTransport, LinearConfig, LinearError, LinearPass, digest_linear,
};
use agent_supervisor_domain::now_utc_timestamp;
use clap::Args;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

#[derive(Debug, Clone, Args)]
pub(crate) struct LinearArgs {
    #[arg(long, value_name = "KEY")]
    pub team: String,
    #[arg(long, value_name = "SLUG")]
    pub workspace: Option<String>,
    #[arg(long, value_name = "ID")]
    pub assignee_id: Option<String>,
    #[arg(long)]
    pub json: bool,
    #[arg(long, value_name = "PATH")]
    pub previous_state: Option<PathBuf>,
    #[arg(long, default_value_t = 20)]
    pub timeout_secs: u64,
}

fn execute(args: &LinearArgs) -> Result<LinearPass, LinearError> {
    let mut config = LinearConfig::new(args.team.clone())?;
    if let Some(workspace) = &args.workspace {
        config = config.with_workspace(workspace.clone())?;
    }
    if let Some(assignee) = &args.assignee_id {
        config = config.with_assignee_id(assignee.clone())?;
    }
    let previous = args
        .previous_state
        .as_ref()
        .map(|path| {
            let body = fs::read_to_string(path).map_err(|error| {
                LinearError::new(format!("failed to read previous Linear pass: {error}"))
            })?;
            Ok::<LinearPass, LinearError>(serde_json::from_str(&body)?)
        })
        .transpose()?;
    let now = now_utc_timestamp().map_err(|error| LinearError::new(error.to_string()))?;
    digest_linear(
        &config,
        previous.as_ref(),
        now,
        &LinearCliTransport::new(Duration::from_secs(args.timeout_secs)),
    )
}

#[must_use]
pub(crate) fn run_cli(args: &LinearArgs) -> ExitCode {
    let result = execute(args).and_then(|pass| {
        let output = if args.json {
            serde_json::to_string(&pass)?
        } else {
            format!(
                "linear digest: {} ticket(s), {} partial error(s), requests={}, complexity={}",
                pass.result.tickets().len(),
                pass.result.partial_errors().len(),
                pass.result.api_consumption().consumed(),
                pass.complexity.as_ref().map_or_else(
                    || "unknown".to_owned(),
                    |usage| usage.consumed().to_string()
                )
            )
        };
        writeln!(io::stdout().lock(), "{output}")
            .map_err(|error| LinearError::new(format!("failed to write Linear digest: {error}")))
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "digest-linear: {error}");
            ExitCode::FAILURE
        }
    }
}
