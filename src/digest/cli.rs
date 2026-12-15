use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::Args;

use crate::state::{AdapterResult, ApiConsumption};

use super::{
    DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, DigestError,
    GhCliTransport, GithubRepo, digest_github, is_rate_limit_skipped, now_utc_timestamp,
};

#[derive(Debug, Clone, Args)]
pub struct DigestArgs {
    #[arg(long = "repo", required = true, value_name = "OWNER/NAME")]
    pub repos: Vec<String>,

    #[arg(long)]
    pub json: bool,

    #[arg(long, value_name = "PATH")]
    pub previous_state: Option<PathBuf>,

    #[arg(long, default_value_t = DEFAULT_MIN_REMAINING_PERCENT, value_name = "PERCENT")]
    pub min_remaining_percent: u8,

    #[arg(long)]
    pub no_issues: bool,

    #[arg(long, default_value_t = DEFAULT_GH_TIMEOUT_SECS, value_name = "SECONDS")]
    pub timeout_secs: u64,
}

#[must_use]
pub fn run_cli(args: &DigestArgs) -> ExitCode {
    match execute_cli(args) {
        Ok(output) => {
            if let Err(err) = writeln!(io::stdout().lock(), "{output}") {
                let _ = writeln!(io::stderr().lock(), "digest: failed to write output: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "digest: {err}");
            ExitCode::FAILURE
        }
    }
}

fn execute_cli(args: &DigestArgs) -> Result<String, DigestError> {
    if args.timeout_secs == 0 {
        return Err(DigestError::InvalidConfig {
            reason: "timeout_secs must be >= 1",
        });
    }
    let repos = args
        .repos
        .iter()
        .map(|raw| GithubRepo::parse(raw))
        .collect::<Result<Vec<_>, _>>()?;
    let config = DigestConfig::new(repos)?
        .with_include_issues(!args.no_issues)
        .with_min_remaining_percent(args.min_remaining_percent)?;

    let previous_consumption = args
        .previous_state
        .as_deref()
        .map(load_previous_consumption)
        .transpose()?;

    let collected_at = now_utc_timestamp()?;
    let transport = GhCliTransport::new(Duration::from_secs(args.timeout_secs));
    let result = digest_github(
        &config,
        previous_consumption.as_ref(),
        collected_at,
        &transport,
    )?;

    if args.json {
        serde_json::to_string(&result).map_err(|err| DigestError::InvalidJson {
            message: format!("failed to serialize AdapterResult: {err}"),
        })
    } else {
        Ok(format_human_summary(&result))
    }
}

fn load_previous_consumption(path: &Path) -> Result<ApiConsumption, DigestError> {
    let raw = fs::read_to_string(path).map_err(|err| DigestError::InvalidPreviousState {
        message: format!("failed to read `{}`: {err}", path.display()),
    })?;
    let previous: AdapterResult =
        serde_json::from_str(&raw).map_err(|err| DigestError::InvalidPreviousState {
            message: format!("invalid AdapterResult in `{}`: {err}", path.display()),
        })?;
    Ok(previous.api_consumption().clone())
}

fn format_human_summary(result: &AdapterResult) -> String {
    let consumption = result.api_consumption();
    let remaining = consumption
        .remaining()
        .map_or_else(|| "unknown".to_owned(), |value| value.to_string());
    let limit = consumption
        .limit()
        .map_or_else(|| "unknown".to_owned(), |value| value.to_string());
    let status = if is_rate_limit_skipped(result) {
        "skipped (rate_limit_low)"
    } else if result.is_partial() {
        "partial"
    } else {
        "ok"
    };
    format!(
        "github digest [{status}]: {} PR(s), {} issue(s), {} partial error(s), cost={} remaining={remaining}/{limit}",
        result.pull_requests().len(),
        result.tickets().len(),
        result.partial_errors().len(),
        consumption.consumed(),
    )
}
