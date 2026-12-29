use std::time::Duration;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    PartialErrorScope, SCHEMA_VERSION, Ticket, Timestamp, add_duration,
};

use crate::polling::{RATE_LIMIT_LOW_CODE, is_rate_limit_skipped};

use super::{
    LinearError, LinearPass, LinearResponse,
    limits::{budget, check_status, low_budget, number},
    parser::partial,
};

#[derive(Default)]
struct BudgetMeta {
    remaining: Option<u64>,
    limit: Option<u64>,
    reset_at: Option<Timestamp>,
}

impl BudgetMeta {
    fn from_consumption(budget: &ApiConsumption) -> Self {
        Self {
            remaining: budget.remaining(),
            limit: budget.limit().map(std::num::NonZeroU64::get),
            reset_at: budget.reset_at().cloned(),
        }
    }

    const fn has_any(&self) -> bool {
        self.remaining.is_some() || self.limit.is_some() || self.reset_at.is_some()
    }
}

pub(super) struct PassBudget {
    requests_consumed: u64,
    requests_meta: BudgetMeta,
    complexity_consumed: Option<u64>,
    complexity_meta: BudgetMeta,
    endpoint_seen: bool,
    endpoint_meta: BudgetMeta,
    next_poll_at: Timestamp,
    rate_limited: bool,
}

impl PassBudget {
    pub(super) fn new(now: &Timestamp) -> Result<Self, LinearError> {
        Ok(Self {
            requests_consumed: 0,
            requests_meta: BudgetMeta::default(),
            complexity_consumed: None,
            complexity_meta: BudgetMeta::default(),
            endpoint_seen: false,
            endpoint_meta: BudgetMeta::default(),
            next_poll_at: add_duration(now, Duration::from_secs(120))
                .map_err(|error| LinearError(error.to_string()))?,
            rate_limited: false,
        })
    }

    pub(super) const fn rate_limited(&self) -> bool {
        self.rate_limited
    }

    pub(super) fn record(
        &mut self,
        response: &LinearResponse,
        now: &Timestamp,
        body_rate_limited: bool,
    ) -> Result<bool, LinearError> {
        check_status(response)?;
        let requests_budget = budget(response, "Requests", ConsumptionUnit::Requests, 1)?;
        let complexity_cost = number(response, "X-Complexity")?;
        let complexity_budget = budget(
            response,
            "Complexity",
            ConsumptionUnit::Points,
            complexity_cost.unwrap_or(0),
        )?;
        let endpoint_budget = budget(response, "Endpoint-Requests", ConsumptionUnit::Requests, 1)?;

        let Some(requests) = self.requests_consumed.checked_add(1) else {
            return Err(LinearError("Linear request count overflow".to_owned()));
        };
        self.requests_consumed = requests;
        self.requests_meta = BudgetMeta::from_consumption(&requests_budget);
        if let Some(cost) = complexity_cost {
            let Some(total) = self.complexity_consumed.unwrap_or(0).checked_add(cost) else {
                return Err(LinearError("Linear complexity cost overflow".to_owned()));
            };
            self.complexity_consumed = Some(total);
        }
        self.complexity_meta = BudgetMeta::from_consumption(&complexity_budget);
        let endpoint_meta = BudgetMeta::from_consumption(&endpoint_budget);
        let has_endpoint = endpoint_meta.has_any();
        self.endpoint_seen = has_endpoint;
        self.endpoint_meta = endpoint_meta;

        if let Some(retry) = number(response, "Retry-After")? {
            let retry_at = add_duration(now, Duration::from_secs(retry))
                .map_err(|error| LinearError(error.to_string()))?;
            self.next_poll_at = self.next_poll_at.clone().max(retry_at);
        }

        let observed = [
            Some(&requests_budget),
            Some(&complexity_budget),
            has_endpoint.then_some(&endpoint_budget),
        ];
        let any_low = observed
            .into_iter()
            .flatten()
            .any(|entry| low_budget(entry, now));
        if response.status_code == 429 || body_rate_limited || any_low {
            self.rate_limited = true;
            for entry in observed.into_iter().flatten() {
                if low_budget(entry, now)
                    && let Some(reset) = entry.reset_at()
                {
                    self.next_poll_at = self.next_poll_at.clone().max(reset.clone());
                }
            }
        }
        Ok(self.rate_limited)
    }

    pub(super) fn finish(
        self,
        now: Timestamp,
        tickets: Vec<Ticket>,
        partial_errors: Vec<PartialError>,
    ) -> Result<LinearPass, LinearError> {
        let api_consumption = ApiConsumption::new(
            ConsumptionUnit::Requests,
            self.requests_consumed,
            self.requests_meta.remaining,
            self.requests_meta.limit,
            self.requests_meta.reset_at,
        )?
        .with_next_poll_at(self.next_poll_at);
        let complexity = self
            .complexity_consumed
            .map(|consumed| {
                ApiConsumption::new(
                    ConsumptionUnit::Points,
                    consumed,
                    self.complexity_meta.remaining,
                    self.complexity_meta.limit,
                    self.complexity_meta.reset_at,
                )
            })
            .transpose()?;
        let endpoint_consumption = self
            .endpoint_seen
            .then(|| {
                ApiConsumption::new(
                    ConsumptionUnit::Requests,
                    self.requests_consumed,
                    self.endpoint_meta.remaining,
                    self.endpoint_meta.limit,
                    self.endpoint_meta.reset_at,
                )
            })
            .transpose()?;
        let (final_tickets, final_errors) = if self.rate_limited {
            (
                Vec::new(),
                vec![partial(
                    PartialErrorScope::Adapter,
                    RATE_LIMIT_LOW_CODE,
                    "Linear pass deferred; retain previous tickets",
                )?],
            )
        } else {
            (tickets, partial_errors)
        };
        Ok(LinearPass {
            result: AdapterResult::new(AdapterResultInput {
                schema_version: SCHEMA_VERSION,
                adapter: AdapterId::Linear,
                collected_at: now,
                api_consumption,
                pull_requests: Vec::new(),
                tickets: final_tickets,
                partial_errors: final_errors,
            })?,
            complexity,
            endpoint_consumption,
        })
    }
}

/// Parses a Linear response and records request, complexity and endpoint budgets when supplied.
///
/// # Errors
/// Returns [`LinearError`] for malformed headers, HTTP failures or invalid JSON/state.
pub fn parse_pass(response: &LinearResponse, now: &Timestamp) -> Result<LinearPass, LinearError> {
    check_status(response)?;
    let mut pass_budget = PassBudget::new(now)?;
    if response.status_code == 429 {
        let _ = pass_budget.record(response, now, true)?;
        return pass_budget.finish(now.clone(), Vec::new(), Vec::new());
    }
    let result = super::parse_response(&response.body, now.clone())?;
    let _ = pass_budget.record(response, now, is_rate_limit_skipped(&result))?;
    pass_budget.finish(
        now.clone(),
        result.tickets().to_vec(),
        result.partial_errors().to_vec(),
    )
}
