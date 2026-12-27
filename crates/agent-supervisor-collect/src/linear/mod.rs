mod discovery;
mod limits;
mod parser;
mod query;
mod transport;

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    PartialErrorScope, PullRequestKey, PullRequestState, SCHEMA_VERSION, Ticket, Timestamp,
    ValidationError, add_duration,
};

use crate::polling::{POLL_INTERVAL_CODE, RATE_LIMIT_LOW_CODE, is_rate_limit_skipped};

pub use limits::parse_pass;
pub use parser::parse_response;
pub use query::{ISSUE_PAGE_SIZE, LinearConfig, LinearRequest, MAX_ISSUE_PAGES};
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

    fn pull_request_state(&self, _key: &PullRequestKey) -> Option<PullRequestState> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinearPass {
    pub result: AdapterResult,
    pub complexity: Option<ApiConsumption>,
    pub endpoint_consumption: Option<ApiConsumption>,
}

/// Collects active Linear issues via cursor pagination up to [`MAX_ISSUE_PAGES`] pages,
/// checking previously observed budgets first.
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
    collect_pages(config, now, transport)
}

/// Reads a tracked issue even when its state is outside the active Linear filter.
///
/// # Errors
/// Returns an error on transport or response validation failure.
pub fn read_cleanup_issue(
    config: &LinearConfig,
    identifier: &str,
    transport: &impl LinearTransport,
) -> Result<Option<Ticket>, LinearError> {
    let Some(request) = config.cleanup_issue_request(identifier) else {
        return Ok(None);
    };
    let response = transport.execute(&request)?;
    if response.status_code != 200 {
        return Err(LinearError::new("Linear cleanup issue request failed"));
    }
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    if body
        .get("errors")
        .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
    {
        return Err(LinearError::new(
            "Linear cleanup issue response was partial",
        ));
    }
    let node = body
        .pointer("/data/issue")
        .filter(|issue| !issue.is_null())
        .ok_or_else(|| LinearError::new("Linear cleanup issue response omitted issue"))?;
    Ok(parser::parse_issue(node.clone(), None)?.filter(|ticket| {
        ticket.key().as_str() == identifier && config.includes_cleanup_issue(ticket)
    }))
}

fn finish_adapter_error(
    budget: limits::PassBudget,
    now: Timestamp,
    code: &str,
    message: &str,
) -> Result<LinearPass, LinearError> {
    budget.finish(
        now,
        Vec::new(),
        vec![parser::partial(PartialErrorScope::Adapter, code, message)?],
    )
}

enum CursorDecision {
    Done,
    Continue(String),
    Truncated(String),
}

fn next_cursor(
    page: usize,
    has_next_page: bool,
    end_cursor: Option<String>,
    seen_cursors: &mut BTreeSet<String>,
) -> CursorDecision {
    if !has_next_page {
        return CursorDecision::Done;
    }
    let Some(cursor) = end_cursor.filter(|value| !value.trim().is_empty()) else {
        return CursorDecision::Truncated(
            "Linear pagination omitted endCursor; previous tickets must be retained".to_owned(),
        );
    };
    if !seen_cursors.insert(cursor.clone()) {
        return CursorDecision::Truncated(
            "Linear pagination repeated endCursor; previous tickets must be retained".to_owned(),
        );
    }
    if page == MAX_ISSUE_PAGES {
        return CursorDecision::Truncated(format!(
            "Linear issues exceeded the {MAX_ISSUE_PAGES}-page collection cap; narrow the configured filter"
        ));
    }
    CursorDecision::Continue(cursor)
}

fn collect_pages(
    config: &LinearConfig,
    now: Timestamp,
    transport: &impl LinearTransport,
) -> Result<LinearPass, LinearError> {
    let mut collection = discovery::Collection::new(config, &now, transport)?;
    let mut tickets = Vec::new();
    let mut ticket_errors = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_cursors = BTreeSet::new();
    let mut after: Option<String> = None;

    for page in 1..=MAX_ISSUE_PAGES {
        let Some(raw) = collection.read(&config.request_page(after.as_deref()))? else {
            break;
        };
        let parsed = parser::parse_page(&raw, config.discovers().then_some(&mut collection))?;
        if collection.budget.rate_limited() {
            break;
        }
        match parsed {
            parser::ParsedPage::AdapterError { code, message } => {
                return finish_adapter_error(collection.budget, now, code, &message);
            }
            parser::ParsedPage::Issues {
                node_ids,
                tickets: page_tickets,
                ticket_errors: page_errors,
                has_next_page,
                end_cursor,
            } => {
                let mut page_ids = BTreeSet::new();
                for id in node_ids {
                    if !page_ids.insert(id.clone()) {
                        return Err(LinearError(format!(
                            "duplicate Linear issue identifier `{id}`"
                        )));
                    }
                    if seen_ids.contains(&id) {
                        return finish_adapter_error(
                            collection.budget,
                            now,
                            "graphql_truncated",
                            "Linear pagination returned duplicate issue; previous tickets must be retained",
                        );
                    }
                }
                seen_ids.extend(page_ids);
                tickets.extend(
                    page_tickets
                        .into_iter()
                        .filter(|ticket| config.includes(ticket)),
                );
                ticket_errors.extend(page_errors);
                match next_cursor(page, has_next_page, end_cursor, &mut seen_cursors) {
                    CursorDecision::Done => break,
                    CursorDecision::Continue(cursor) => after = Some(cursor),
                    CursorDecision::Truncated(message) => {
                        return finish_adapter_error(
                            collection.budget,
                            now,
                            "graphql_truncated",
                            &message,
                        );
                    }
                }
            }
        }
    }
    collection.budget.finish(now, tickets, ticket_errors)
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
