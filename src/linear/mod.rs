mod cli;
mod limits;
mod parser;
mod query;
mod transport;

use std::{collections::BTreeMap, error::Error, fmt};

use serde::{Deserialize, Serialize};

use crate::state::{AdapterResult, ApiConsumption, Timestamp, ValidationError};

pub use cli::{LinearArgs, run_cli};
pub use limits::parse_pass;
pub use parser::parse_response;
pub use query::{LinearConfig, LinearRequest};
pub use transport::LinearCliTransport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearError(String);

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
    tickets: Vec<crate::state::Ticket>,
    partial_errors: Vec<crate::state::PartialError>,
) -> Result<AdapterResult, LinearError> {
    use crate::state::{
        AdapterId, AdapterResultInput, ApiConsumption, ConsumptionUnit, SCHEMA_VERSION,
    };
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
        if previous.result.adapter() != crate::state::AdapterId::Linear {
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

#[derive(Debug, Clone)]
pub struct LinearAdapterSource<T: LinearTransport> {
    config: LinearConfig,
    transport: T,
}

impl<T: LinearTransport> LinearAdapterSource<T> {
    #[must_use]
    pub const fn new(config: LinearConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: LinearTransport> crate::run::AdapterSource for LinearAdapterSource<T> {
    fn adapter_id(&self) -> crate::state::AdapterId {
        crate::state::AdapterId::Linear
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        now: Timestamp,
    ) -> Result<AdapterResult, crate::run::RunError> {
        if let Some(previous) = previous {
            let next_poll = if let Some(deadline) = previous.api_consumption().next_poll_at() {
                deadline.clone()
            } else {
                crate::claims::add_duration(
                    previous.collected_at(),
                    std::time::Duration::from_secs(120),
                )
                .map_err(|error| crate::run::RunError::Linear(LinearError(error.to_string())))?
            };
            if now < next_poll {
                return limits::rebuild(
                    previous,
                    limits::zero(previous.api_consumption())
                        .map_err(crate::run::RunError::Linear)?,
                    previous.collected_at().clone(),
                    true,
                    if crate::digest::is_rate_limit_skipped(previous) {
                        "rate_limit_low"
                    } else {
                        "poll_interval"
                    },
                )
                .map_err(crate::run::RunError::Linear);
            }
        }
        self.collect(previous.map(AdapterResult::api_consumption), now)
    }

    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, crate::run::RunError> {
        self.collect_result(previous_consumption, collected_at)
            .map_err(crate::run::RunError::Linear)
    }
}

impl<T: LinearTransport> LinearAdapterSource<T> {
    fn collect_result(
        &self,
        previous: Option<&ApiConsumption>,
        now: Timestamp,
    ) -> Result<AdapterResult, LinearError> {
        if let Some(previous) = previous
            && (previous
                .next_poll_at()
                .is_some_and(|deadline| &now < deadline)
                || limits::low_budget(previous, &now))
        {
            let empty = result(now.clone(), Vec::new(), Vec::new())?;
            return limits::rebuild(&empty, limits::zero(previous)?, now, true, "rate_limit_low");
        }
        digest_linear(&self.config, None, now, &self.transport).map(|pass| pass.result)
    }
}
