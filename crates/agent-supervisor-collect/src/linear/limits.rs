use std::time::Duration;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    PartialErrorScope, SCHEMA_VERSION, Ticket, add_duration, timestamp_from_unix_secs,
};

use crate::polling::{
    POLL_INTERVAL_CODE, RATE_LIMIT_LOW_CODE, is_rate_limit_skipped, should_skip_for_rate_limit,
};

use super::{LinearError, LinearPass, LinearResponse, Timestamp, parser::partial};

fn header<'a>(response: &'a LinearResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn number(response: &LinearResponse, name: &str) -> Result<Option<u64>, LinearError> {
    header(response, name)
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| LinearError(format!("invalid Linear {name} header")))
        })
        .transpose()
}

fn budget(
    response: &LinearResponse,
    kind: &str,
    unit: ConsumptionUnit,
    consumed: u64,
) -> Result<ApiConsumption, LinearError> {
    let prefix = format!("X-RateLimit-{kind}");
    let reset_at = number(response, &format!("{prefix}-Reset"))?
        .map(|millis| {
            timestamp_from_unix_secs(millis.div_ceil(1000))
                .map_err(|error| LinearError(error.to_string()))
        })
        .transpose()?;
    Ok(ApiConsumption::new(
        unit,
        consumed,
        number(response, &format!("{prefix}-Remaining"))?,
        number(response, &format!("{prefix}-Limit"))?,
        reset_at,
    )?)
}

pub(super) fn zero(budget: &ApiConsumption) -> Result<ApiConsumption, LinearError> {
    let mut consumption = ApiConsumption::new(
        budget.unit(),
        0,
        budget.remaining(),
        budget.limit().map(std::num::NonZeroU64::get),
        budget.reset_at().cloned(),
    )?;
    if let Some(next_poll_at) = budget.next_poll_at() {
        consumption = consumption.with_next_poll_at(next_poll_at.clone());
    }
    Ok(consumption)
}

pub(super) fn rebuild(
    result: &AdapterResult,
    consumption: ApiConsumption,
    now: Timestamp,
    suppressed: bool,
    code: &str,
) -> Result<AdapterResult, LinearError> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: result.schema_version(),
        adapter: result.adapter(),
        collected_at: now,
        api_consumption: consumption,
        pull_requests: Vec::new(),
        tickets: if suppressed {
            Vec::new()
        } else {
            result.tickets().to_vec()
        },
        partial_errors: if suppressed {
            vec![partial(
                PartialErrorScope::Adapter,
                code,
                "Linear pass deferred; retain previous tickets",
            )?]
        } else {
            result.partial_errors().to_vec()
        },
    })?)
}

pub(super) fn low_budget(budget: &ApiConsumption, now: &Timestamp) -> bool {
    if budget.reset_at().is_some_and(|reset| now >= reset) {
        return false;
    }
    budget.remaining() == Some(0) || should_skip_for_rate_limit(budget, now, 20).is_some()
}

pub(super) fn is_low(pass: &LinearPass, now: &Timestamp) -> bool {
    std::iter::once(pass.result.api_consumption())
        .chain(pass.complexity.iter())
        .chain(pass.endpoint_consumption.iter())
        .any(|budget| low_budget(budget, now))
}

pub(super) fn skipped(previous: &LinearPass, now: Timestamp) -> Result<LinearPass, LinearError> {
    Ok(LinearPass {
        result: rebuild(
            &previous.result,
            zero(previous.result.api_consumption())?,
            now,
            true,
            if is_rate_limit_skipped(&previous.result)
                || is_low(previous, previous.result.collected_at())
            {
                RATE_LIMIT_LOW_CODE
            } else {
                POLL_INTERVAL_CODE
            },
        )?,
        complexity: previous.complexity.as_ref().map(zero).transpose()?,
        endpoint_consumption: previous
            .endpoint_consumption
            .as_ref()
            .map(zero)
            .transpose()?,
    })
}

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

pub(super) fn check_status(response: &LinearResponse) -> Result<(), LinearError> {
    if !(200..300).contains(&response.status_code) && response.status_code != 429 {
        return Err(LinearError(format!(
            "Linear returned HTTP {}",
            response.status_code
        )));
    }
    Ok(())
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

        self.requests_consumed = self
            .requests_consumed
            .checked_add(1)
            .ok_or_else(|| LinearError("Linear request count overflow".to_owned()))?;
        self.requests_meta = BudgetMeta::from_consumption(&requests_budget);
        if let Some(cost) = complexity_cost {
            self.complexity_consumed = Some(
                self.complexity_consumed
                    .unwrap_or(0)
                    .checked_add(cost)
                    .ok_or_else(|| LinearError("Linear complexity cost overflow".to_owned()))?,
            );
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

        let page_limited = response.status_code == 429
            || body_rate_limited
            || low_budget(&requests_budget, now)
            || low_budget(&complexity_budget, now)
            || (has_endpoint && low_budget(&endpoint_budget, now));
        if page_limited {
            self.rate_limited = true;
            for observed in [&requests_budget, &complexity_budget]
                .into_iter()
                .chain(has_endpoint.then_some(&endpoint_budget))
            {
                if low_budget(observed, now)
                    && let Some(reset) = observed.reset_at()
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
        let endpoint_consumption = if self.endpoint_seen {
            Some(ApiConsumption::new(
                ConsumptionUnit::Requests,
                self.requests_consumed,
                self.endpoint_meta.remaining,
                self.endpoint_meta.limit,
                self.endpoint_meta.reset_at,
            )?)
        } else {
            None
        };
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
