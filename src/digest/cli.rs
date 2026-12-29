use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::{
    Args, ValueEnum,
    builder::{PossibleValuesParser, TypedValueParser as _},
};

use agent_supervisor_collect::{
    bitbucket::{
        BitbucketConfig, BitbucketEdition, BktCliTransport, DEFAULT_MAX_REQUESTS_PER_PASS,
        DEFAULT_POLL_INTERVAL_SECS, DEFAULT_REQUESTS_PER_HOUR, digest_bitbucket,
    },
    github::{
        DEFAULT_GH_TIMEOUT_SECS, DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, DigestError,
        GhCliTransport, GithubRepo, digest_github, is_rate_limit_skipped,
    },
};
use agent_supervisor_domain::{AdapterResult, ApiConsumption, RepositoryId, now_utc_timestamp};

fn parse_bitbucket_edition(value: &str) -> Result<BitbucketEdition, String> {
    match value {
        "cloud" => Ok(BitbucketEdition::Cloud),
        "data-center" => Ok(BitbucketEdition::DataCenter),
        _ => Err(format!("unsupported Bitbucket edition {value:?}")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DigestForge {
    Github,
    Bitbucket,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DigestArgs {
    #[arg(long, value_enum, default_value_t = DigestForge::Github)]
    pub forge: DigestForge,

    #[arg(
        long,
        default_value = "cloud",
        value_parser = PossibleValuesParser::new(["cloud", "data-center"]).try_map(|value| parse_bitbucket_edition(&value))
    )]
    pub bitbucket_edition: BitbucketEdition,

    #[arg(long, value_name = "NAME")]
    pub bkt_context: Option<String>,

    #[arg(
        long,
        default_value_t = DEFAULT_POLL_INTERVAL_SECS,
        value_name = "SECONDS",
        help = "Minimum Bitbucket interval, enforced with --previous-state"
    )]
    pub poll_interval_secs: u64,

    #[arg(
        long,
        default_value_t = DEFAULT_REQUESTS_PER_HOUR,
        value_name = "REQUESTS",
        help = "Bitbucket hourly quota; Data Center is instance-specific"
    )]
    pub requests_per_hour: u64,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_REQUESTS_PER_PASS,
        value_name = "REQUESTS",
        help = "Maximum bkt API calls per pass"
    )]
    pub max_requests_per_pass: u64,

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
pub(crate) fn run_cli(args: &DigestArgs) -> ExitCode {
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

fn execute_cli(args: &DigestArgs) -> Result<String, String> {
    if args.timeout_secs == 0 {
        return Err(DigestError::InvalidConfig {
            reason: "timeout_secs must be >= 1",
        }
        .to_string());
    }
    if args.forge == DigestForge::Bitbucket {
        return execute_bitbucket(args);
    }
    let repos = args
        .repos
        .iter()
        .map(|raw| GithubRepo::parse(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    let config = DigestConfig::new(repos)
        .map_err(|err| err.to_string())?
        .with_include_issues(!args.no_issues)
        .with_min_remaining_percent(args.min_remaining_percent)
        .map_err(|err| err.to_string())?;

    let previous_consumption = args
        .previous_state
        .as_deref()
        .map(load_previous_consumption)
        .transpose()
        .map_err(|err| err.to_string())?;

    let collected_at = now_utc_timestamp().map_err(|err| err.to_string())?;
    let transport = GhCliTransport::new(Duration::from_secs(args.timeout_secs));
    let result = digest_github(
        &config,
        previous_consumption.as_ref(),
        collected_at,
        &transport,
    )
    .map_err(|err| err.to_string())?;

    if args.json {
        serde_json::to_string(&result)
            .map_err(|err| format!("failed to serialize AdapterResult: {err}"))
    } else {
        Ok(format_human_summary(&result))
    }
}

fn execute_bitbucket(args: &DigestArgs) -> Result<String, String> {
    let repositories = args
        .repos
        .iter()
        .map(RepositoryId::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| DigestError::Validation(err).to_string())?;
    let config = BitbucketConfig::new(repositories, args.bitbucket_edition)
        .and_then(|config| {
            config.with_polling(
                args.poll_interval_secs,
                args.requests_per_hour,
                args.max_requests_per_pass,
            )
        })
        .map_err(|err| err.to_string())?;
    let previous = args
        .previous_state
        .as_deref()
        .map(load_previous_result)
        .transpose()
        .map_err(|err| err.to_string())?;
    let transport = BktCliTransport::new(
        Duration::from_secs(args.timeout_secs),
        args.bkt_context.clone(),
    );
    let collected_at = now_utc_timestamp().map_err(|err| err.to_string())?;
    let result = digest_bitbucket(&config, previous.as_ref(), collected_at, &transport)
        .map_err(|err| err.to_string())?;
    if args.json {
        serde_json::to_string(&result).map_err(|error| error.to_string())
    } else {
        Ok(format!(
            "bitbucket digest [{}]: {} PR(s), {} partial error(s), requests={}, poll interval={}s",
            if result.is_partial() { "partial" } else { "ok" },
            result.pull_requests().len(),
            result.partial_errors().len(),
            result.api_consumption().consumed(),
            config.poll_interval_secs()
        ))
    }
}

fn load_previous_consumption(path: &Path) -> Result<ApiConsumption, DigestError> {
    Ok(load_previous_result(path)?.api_consumption().clone())
}

fn load_previous_result(path: &Path) -> Result<AdapterResult, DigestError> {
    let raw = fs::read_to_string(path).map_err(|err| DigestError::InvalidPreviousState {
        message: format!("failed to read `{}`: {err}", path.display()),
    })?;
    let previous: AdapterResult =
        serde_json::from_str(&raw).map_err(|err| DigestError::InvalidPreviousState {
            message: format!("invalid AdapterResult in `{}`: {err}", path.display()),
        })?;
    Ok(previous)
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
