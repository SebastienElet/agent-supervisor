mod limits;
mod parser;
mod query;
mod transport;

use std::{collections::BTreeMap, error::Error, fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    polling::{POLL_INTERVAL_CODE, RATE_LIMIT_LOW_CODE, is_rate_limit_skipped},
    state::{
        AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit,
        PartialError, SCHEMA_VERSION, Ticket, Timestamp, ValidationError, add_duration,
    },
};

pub use limits::parse_pass;
pub use parser::parse_response;
pub use query::{LinearConfig, LinearRequest};
pub use transport::LinearCliTransport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearError(String);

impl LinearError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for LinearError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for LinearError {}

impl From<ValidationError> for LinearError {
    fn from(error: ValidationError) -> Self {
        Self(error.to_string())
    }
}

impl From<serde_json::Error> for LinearError {
    fn from(error: serde_json::Error) -> Self {
        Self(format!("invalid Linear JSON: {error}"))
    }
}

fn result(
    now: Timestamp,
    tickets: Vec<Ticket>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, LinearError> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: now,
        api_consumption: ApiConsumption::new(ConsumptionUnit::Requests, 1, None, None, None)?,
        pull_requests: Vec::new(),
        tickets,
        partial_errors,
    })?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearResponse {
    pub status_code: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

pub trait LinearTransport {
    /// Executes one read-only GraphQL request without pagination or retries.
    ///
    /// # Errors
    /// Returns [`LinearError`] when CLI execution fails.
    fn execute(&self, request: &LinearRequest) -> Result<LinearResponse, LinearError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinearPass {
    pub result: AdapterResult,
    pub complexity: Option<ApiConsumption>,
    pub endpoint_consumption: Option<ApiConsumption>,
}

/// Collects one filtered Linear page, checking previously observed budgets first.
///
/// # Errors
/// Returns [`LinearError`] on transport or response validation failure.
pub fn digest_linear(
    config: &LinearConfig,
    previous: Option<&LinearPass>,
    now: Timestamp,
    transport: &impl LinearTransport,
) -> Result<LinearPass, LinearError> {
    if let Some(previous) = previous {
        if previous.result.adapter() != AdapterId::Linear {
            return Err(LinearError("previous pass is not from Linear".to_owned()));
        }
        if previous
            .result
            .api_consumption()
            .next_poll_at()
            .is_some_and(|next| &now < next)
            || limits::is_low(previous, &now)
        {
            return limits::skipped(previous, now);
        }
    }
    limits::parse_pass(&transport.execute(&config.request())?, &now)
}

/// Collects a Linear pass using the previous [`AdapterResult`] to honor polling and rate-limit
/// guards without calling the transport early.
///
/// # Errors
/// Returns [`LinearError`] on clock, transport, protocol, or validation failure.
pub fn collect_linear_with_previous(
    config: &LinearConfig,
    previous: Option<&AdapterResult>,
    now: Timestamp,
    transport: &impl LinearTransport,
) -> Result<AdapterResult, LinearError> {
    if let Some(previous) = previous {
        let next_poll = if let Some(deadline) = previous.api_consumption().next_poll_at() {
            deadline.clone()
        } else {
            add_duration(previous.collected_at(), Duration::from_secs(120))
                .map_err(|error| LinearError(error.to_string()))?
        };
        if now < next_poll {
            return limits::rebuild(
                previous,
                limits::zero(previous.api_consumption())?,
                previous.collected_at().clone(),
                true,
                if is_rate_limit_skipped(previous) {
                    RATE_LIMIT_LOW_CODE
                } else {
                    POLL_INTERVAL_CODE
                },
            );
        }
    }
    collect_linear(
        config,
        previous.map(AdapterResult::api_consumption),
        now,
        transport,
    )
}

/// Collects a Linear pass using previously observed [`ApiConsumption`] for rate-limit guarding.
///
/// # Errors
/// Returns [`LinearError`] on transport, protocol, or validation failure.
pub fn collect_linear(
    config: &LinearConfig,
    previous: Option<&ApiConsumption>,
    now: Timestamp,
    transport: &impl LinearTransport,
) -> Result<AdapterResult, LinearError> {
    if let Some(previous) = previous
        && (previous
            .next_poll_at()
            .is_some_and(|deadline| &now < deadline)
            || limits::low_budget(previous, &now))
    {
        let empty = result(now.clone(), Vec::new(), Vec::new())?;
        return limits::rebuild(
            &empty,
            limits::zero(previous)?,
            now,
            true,
            RATE_LIMIT_LOW_CODE,
        );
    }
    digest_linear(config, None, now, transport).map(|pass| pass.result)
}
