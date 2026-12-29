mod collect;
mod enrichment;
mod pages;
mod parser;
mod query;
mod selection;
mod transport;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    num::NonZeroU64,
};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit,
    PartialErrorScope, RepositoryId, SCHEMA_VERSION, Timestamp, ValidationError,
};

use crate::polling::should_skip_for_rate_limit;
pub use crate::polling::{
    DegradedScopes, DigestSnapshot, POLL_INTERVAL_CODE, RATE_LIMIT_LOW_CODE, ReconciledDigest,
    is_rate_limit_skipped, reconcile_snapshot,
};
pub use agent_supervisor_domain::{GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE};
pub use parser::parse_graphql_response;
pub use query::{GithubRepo, GraphqlRequest, build_graphql_request};
pub use transport::{GhCliTransport, GraphqlTransport, RawGraphqlResponse, parse_http_response};

pub const DEFAULT_MIN_REMAINING_PERCENT: u8 = 20;
pub const DEFAULT_GH_TIMEOUT_SECS: u64 = 20;
pub const GRAPHQL_PARTIAL_CODE: &str = "graphql_partial";
pub const GRAPHQL_TRUNCATED_CODE: &str = "graphql_truncated";

/// Converts Unix epoch seconds into a canonical UTC RFC 3339 [`Timestamp`].
///
/// # Errors
/// Returns [`DigestError::Clock`] if the timestamp falls outside the `0000..=9999` year range.
pub fn timestamp_from_unix_secs(unix_secs: u64) -> Result<Timestamp, DigestError> {
    agent_supervisor_domain::timestamp_from_unix_secs(unix_secs).map_err(|error| {
        DigestError::Clock {
            message: error.to_string(),
        }
    })
}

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
pub enum DigestError {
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
    RateLimited {
        retry_after_secs: u64,
        response: RawGraphqlResponse,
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
            Self::RateLimited {
                retry_after_secs, ..
            } => write!(f, "GitHub rate limited the request for {retry_after_secs}s"),
            Self::MissingRateLimit => {
                write!(f, "GitHub GraphQL response omitted `rateLimit`")
            }
            Self::Validation(err) => write!(f, "normalized state validation failed: {err}"),
            Self::Clock { message } => write!(f, "clock error: {message}"),
        }
    }
}

impl Error for DigestError {}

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
    digest_github_with_merge_targets(
        config,
        previous_consumption,
        &BTreeMap::new(),
        collected_at,
        transport,
    )
}

/// Executes a single GitHub digest pass with optional per-repository merged-PR lookup keys
/// for unresolved dependency checks.
///
/// # Errors
/// Returns [`DigestError`] on configuration, transport, protocol, or validation failure.
pub fn digest_github_with_merge_targets(
    config: &DigestConfig,
    previous_consumption: Option<&ApiConsumption>,
    merge_targets: &BTreeMap<RepositoryId, BTreeSet<String>>,
    collected_at: Timestamp,
    transport: &impl GraphqlTransport,
) -> Result<AdapterResult, DigestError> {
    if let Some(previous) = previous_consumption {
        if let Some(retry_at) = previous.next_poll_at().filter(|next| collected_at < **next) {
            return build_skipped_result(
                previous,
                collected_at,
                &format!("GitHub requested a pause until {retry_at}"),
            );
        }
        if let Some(skip) =
            should_skip_for_rate_limit(previous, &collected_at, config.min_remaining_percent)
        {
            return build_skipped_result(
                previous,
                collected_at,
                &format!(
                    "GitHub remaining quota {}/{} is below {}%",
                    skip.remaining, skip.limit, skip.min_remaining_percent
                ),
            );
        }
    }
    collect::collect(config, merge_targets, collected_at, transport)
}

fn build_skipped_result(
    previous: &ApiConsumption,
    collected_at: Timestamp,
    message: &str,
) -> Result<AdapterResult, DigestError> {
    let mut api_consumption = ApiConsumption::new(
        ConsumptionUnit::Points,
        0,
        previous.remaining(),
        previous.limit().map(NonZeroU64::get),
        previous.reset_at().cloned(),
    )
    .map_err(DigestError::Validation)?;
    if let Some(retry_at) = previous.next_poll_at() {
        api_consumption = api_consumption.with_next_poll_at(retry_at.clone());
    }
    let partial_error =
        parser::make_partial_error(PartialErrorScope::Adapter, RATE_LIMIT_LOW_CODE, message)?;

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
