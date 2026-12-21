mod cli;
mod clock;
mod pages;
mod parser;
mod query;
mod reconcile;
mod transport;

use std::{collections::BTreeSet, error::Error, fmt, num::NonZeroU64};

use crate::state::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    PartialErrorScope, SCHEMA_VERSION, Timestamp, ValidationError,
};

pub use cli::{DigestArgs, DigestForge, run_cli};
pub use clock::{now_utc_timestamp, timestamp_from_unix_secs};
pub use parser::parse_graphql_response;
pub use query::{GithubRepo, GraphqlRequest, build_graphql_request};
pub use reconcile::{DigestSnapshot, ReconciledDigest, reconcile_snapshot};
pub use transport::{GhCliTransport, GraphqlTransport, RawGraphqlResponse, parse_http_response};

pub const DEFAULT_MIN_REMAINING_PERCENT: u8 = 20;
pub const DEFAULT_GH_TIMEOUT_SECS: u64 = 20;
pub const RATE_LIMIT_LOW_CODE: &str = "rate_limit_low";
pub const POLL_INTERVAL_CODE: &str = "poll_interval";
pub const GRAPHQL_PARTIAL_CODE: &str = "graphql_partial";
pub const GRAPHQL_TRUNCATED_CODE: &str = "graphql_truncated";
pub const GRAPHQL_ISSUES_PARTIAL_CODE: &str = "graphql_issues_partial";
pub const GRAPHQL_ISSUES_TRUNCATED_CODE: &str = "graphql_issues_truncated";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestConfig {
    pub repositories: Vec<GithubRepo>,
    pub include_issues: bool,
    pub min_remaining_percent: u8,
}

impl DigestConfig {
    /// Creates a validated digest configuration with default 20% rate-limit guard and issues enabled.
    ///
    /// # Errors
    /// Returns [`DigestError::InvalidConfig`] if `repositories` is empty or contains duplicates.
    pub fn new(repositories: Vec<GithubRepo>) -> Result<Self, DigestError> {
        if repositories.is_empty() {
            return Err(DigestError::InvalidConfig {
                reason: "at least one GitHub repository is required",
            });
        }
        let mut seen = BTreeSet::new();
        for repo in &repositories {
            if !seen.insert(repo.repository_id().as_str().to_ascii_lowercase()) {
                return Err(DigestError::InvalidConfig {
                    reason: "duplicate GitHub repository target",
                });
            }
        }
        Ok(Self {
            repositories,
            include_issues: true,
            min_remaining_percent: DEFAULT_MIN_REMAINING_PERCENT,
        })
    }

    #[must_use]
    pub const fn with_include_issues(mut self, include_issues: bool) -> Self {
        self.include_issues = include_issues;
        self
    }

    /// Sets the minimum remaining GitHub rate-limit percentage required to run a pass.
    ///
    /// # Errors
    /// Returns [`DigestError::InvalidConfig`] if `percent` exceeds `100`.
    pub fn with_min_remaining_percent(mut self, percent: u8) -> Result<Self, DigestError> {
        if percent > 100 {
            return Err(DigestError::InvalidConfig {
                reason: "min_remaining_percent must be between 0 and 100",
            });
        }
        self.min_remaining_percent = percent;
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitSkip {
    pub remaining: u64,
    pub limit: NonZeroU64,
    pub min_remaining_percent: u8,
    pub reset_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestError {
    Bitbucket {
        message: String,
    },
    InvalidConfig {
        reason: &'static str,
    },
    InvalidRepository {
        raw: String,
        reason: &'static str,
    },
    InvalidPreviousState {
        message: String,
    },
    SpawnFailed {
        message: String,
    },
    Timeout {
        timeout_secs: u64,
    },
    CommandFailed {
        exit_code: Option<i32>,
        stderr: String,
    },
    MalformedHttpResponse {
        reason: &'static str,
    },
    HttpStatus {
        status: u16,
        body: String,
    },
    InvalidJson {
        message: String,
    },
    GraphqlFailure {
        messages: Vec<String>,
    },
    MissingRateLimit,
    Validation(ValidationError),
    Clock {
        message: String,
    },
}

impl fmt::Display for DigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bitbucket { message } => write!(f, "{message}"),
            Self::InvalidConfig { reason } => write!(f, "invalid digest configuration: {reason}"),
            Self::InvalidRepository { raw, reason } => {
                write!(f, "invalid GitHub repository `{raw}`: {reason}")
            }
            Self::InvalidPreviousState { message } => {
                write!(f, "invalid previous state: {message}")
            }
            Self::SpawnFailed { message } | Self::InvalidJson { message } => {
                write!(f, "{message}")
            }
            Self::Timeout { timeout_secs } => {
                write!(f, "gh api graphql timed out after {timeout_secs}s")
            }
            Self::CommandFailed { exit_code, stderr } => match exit_code {
                Some(code) => write!(f, "gh exited with code {code}: {stderr}"),
                None => write!(f, "gh terminated abnormally: {stderr}"),
            },
            Self::MalformedHttpResponse { reason } => {
                write!(f, "malformed HTTP response from gh: {reason}")
            }
            Self::HttpStatus { status, body } => {
                write!(f, "GitHub GraphQL returned HTTP {status}: {body}")
            }
            Self::GraphqlFailure { messages } => {
                write!(
                    f,
                    "GitHub GraphQL returned errors without data: {}",
                    messages.join("; ")
                )
            }
            Self::MissingRateLimit => {
                write!(f, "GitHub GraphQL response omitted `rateLimit`")
            }
            Self::Validation(err) => write!(f, "normalized state validation failed: {err}"),
            Self::Clock { message } => write!(f, "clock error: {message}"),
        }
    }
}

impl Error for DigestError {}

/// Checks whether a digest pass must be skipped because remaining GitHub quota is strictly
/// below `min_remaining_percent` and the current rate-limit window has not reset yet.
#[must_use]
pub fn should_skip_for_rate_limit(
    previous: &ApiConsumption,
    now: &Timestamp,
    min_remaining_percent: u8,
) -> Option<RateLimitSkip> {
    if min_remaining_percent == 0 {
        return None;
    }
    let remaining = previous.remaining()?;
    let limit = previous.limit()?;
    if let Some(reset_at) = previous.reset_at()
        && now >= reset_at
    {
        return None;
    }
    let lhs = u128::from(remaining).saturating_mul(100);
    let rhs = u128::from(limit.get()).saturating_mul(u128::from(min_remaining_percent));
    if lhs < rhs {
        Some(RateLimitSkip {
            remaining,
            limit,
            min_remaining_percent,
            reset_at: previous.reset_at().cloned(),
        })
    } else {
        None
    }
}

/// Returns `true` when `result` represents a pass skipped by the GitHub rate-limit guard.
#[must_use]
pub fn is_rate_limit_skipped(result: &AdapterResult) -> bool {
    result.partial_errors().iter().any(|err| {
        err.scope() == &PartialErrorScope::Adapter
            && err.code().map(ErrorCode::as_str) == Some(RATE_LIMIT_LOW_CODE)
    })
}

/// Executes a single GitHub digest pass through `transport`, honoring the rate-limit guard
/// against `previous_consumption` and normalizing the response into [`AdapterResult`].
///
/// # Errors
/// Returns [`DigestError`] on configuration, transport, protocol, or validation failure.
pub fn digest_github(
    config: &DigestConfig,
    previous_consumption: Option<&ApiConsumption>,
    collected_at: Timestamp,
    transport: &impl GraphqlTransport,
) -> Result<AdapterResult, DigestError> {
    if let Some(previous) = previous_consumption
        && let Some(skip) =
            should_skip_for_rate_limit(previous, &collected_at, config.min_remaining_percent)
    {
        return build_skipped_result(&skip, collected_at);
    }

    let batch_size = query::repositories_per_request(config.include_issues);
    if config.repositories.is_empty() || batch_size == 0 {
        return Err(DigestError::InvalidConfig {
            reason: "GitHub repositories must fit the safe GraphQL node budget",
        });
    }
    let mut combined = AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: collected_at.clone(),
        api_consumption: ApiConsumption::new(ConsumptionUnit::Points, 0, None, None, None)
            .map_err(DigestError::Validation)?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    };
    for repositories in config.repositories.chunks(batch_size) {
        if let Some(skip) = should_skip_for_rate_limit(
            &combined.api_consumption,
            &collected_at,
            config.min_remaining_percent,
        ) {
            combined.partial_errors.extend(
                build_skipped_result(&skip, collected_at.clone())?
                    .partial_errors()
                    .iter()
                    .cloned(),
            );
            break;
        }
        let batch = DigestConfig {
            repositories: repositories.to_vec(),
            include_issues: config.include_issues,
            min_remaining_percent: config.min_remaining_percent,
        };
        let request = build_graphql_request(repositories, config.include_issues)?;
        let response = transport.execute(&request)?;
        let response = if config.include_issues {
            pages::collect(&batch, &request, response, &collected_at, transport)?
        } else {
            response
        };
        let result = parse_graphql_response(repositories, &response, collected_at.clone())?;
        let latest = result.api_consumption();
        let total_cost = combined
            .api_consumption
            .consumed()
            .checked_add(latest.consumed())
            .ok_or(DigestError::MalformedHttpResponse {
                reason: "repository batch rate-limit cost overflow",
            })?;
        combined.api_consumption = ApiConsumption::new(
            ConsumptionUnit::Points,
            total_cost,
            latest.remaining(),
            latest.limit().map(NonZeroU64::get),
            latest.reset_at().cloned(),
        )
        .map_err(DigestError::Validation)?;
        combined
            .pull_requests
            .extend_from_slice(result.pull_requests());
        combined.tickets.extend_from_slice(result.tickets());
        combined
            .partial_errors
            .extend_from_slice(result.partial_errors());
    }
    AdapterResult::new(combined).map_err(DigestError::Validation)
}

fn build_skipped_result(
    skip: &RateLimitSkip,
    collected_at: Timestamp,
) -> Result<AdapterResult, DigestError> {
    let api_consumption = ApiConsumption::new(
        ConsumptionUnit::Points,
        0,
        Some(skip.remaining),
        Some(skip.limit.get()),
        skip.reset_at.clone(),
    )
    .map_err(DigestError::Validation)?;

    let message = skip.reset_at.as_ref().map_or_else(
        || {
            format!(
                "skipped pass: GitHub remaining rate limit {}/{} is below {}% threshold",
                skip.remaining, skip.limit, skip.min_remaining_percent
            )
        },
        |reset_at| {
            format!(
                "skipped pass: GitHub remaining rate limit {}/{} is below {}% threshold (resets at {reset_at})",
                skip.remaining, skip.limit, skip.min_remaining_percent
            )
        },
    );

    let partial_error =
        parser::make_partial_error(PartialErrorScope::Adapter, RATE_LIMIT_LOW_CODE, &message)?;

    AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at,
        api_consumption,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: vec![partial_error],
    })
    .map_err(DigestError::Validation)
}
