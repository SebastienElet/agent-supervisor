use std::time::Duration;

use crate::{
    polling::{
        POLL_INTERVAL_CODE, RATE_LIMIT_LOW_CODE, is_rate_limit_skipped, should_skip_for_rate_limit,
    },
    state::{
        AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialErrorScope,
        add_duration, timestamp_from_unix_secs,
    },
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

/// Parses a Linear response and records request, complexity and endpoint budgets when supplied.
///
/// # Errors
/// Returns [`LinearError`] for malformed headers, HTTP failures or invalid JSON/state.
pub fn parse_pass(response: &LinearResponse, now: &Timestamp) -> Result<LinearPass, LinearError> {
    let rate_limited = response.status_code == 429;
    if !(200..300).contains(&response.status_code) && !rate_limited {
        return Err(LinearError(format!(
            "Linear returned HTTP {}",
            response.status_code
        )));
    }
    let result = if rate_limited {
        super::result(
            now.clone(),
            Vec::new(),
            vec![partial(
                PartialErrorScope::Adapter,
                "rate_limit_low",
                "Linear rate limit exceeded",
            )?],
        )?
    } else {
        super::parse_response(&response.body, now.clone())?
    };
    let complexity_cost = number(response, "X-Complexity")?;
    let complexity_budget = budget(
        response,
        "Complexity",
        ConsumptionUnit::Points,
        complexity_cost.unwrap_or(0),
    )?;
    let endpoint_budget = budget(response, "Endpoint-Requests", ConsumptionUnit::Requests, 1)?;
    let mut next_poll_at = add_duration(now, Duration::from_secs(120))
        .map_err(|error| LinearError(error.to_string()))?;
    let mut pass = LinearPass {
        result: rebuild(
            &result,
            budget(response, "Requests", ConsumptionUnit::Requests, 1)?,
            now.clone(),
            false,
            "",
        )?,
        complexity: complexity_cost.map(|_| complexity_budget.clone()),
        endpoint_consumption: if endpoint_budget.remaining().is_some()
            || endpoint_budget.limit().is_some()
            || endpoint_budget.reset_at().is_some()
        {
            Some(endpoint_budget)
        } else {
            None
        },
    };
    if let Some(retry) = number(response, "Retry-After")? {
        let retry_at = add_duration(now, Duration::from_secs(retry))
            .map_err(|error| LinearError(error.to_string()))?;
        next_poll_at = next_poll_at.max(retry_at);
    }
    if rate_limited
        || is_low(&pass, now)
        || low_budget(&complexity_budget, now)
        || is_rate_limit_skipped(&pass.result)
    {
        pass.result = rebuild(
            &pass.result,
            pass.result.api_consumption().clone(),
            now.clone(),
            true,
            "rate_limit_low",
        )?;
        for budget in std::iter::once(pass.result.api_consumption())
            .chain(std::iter::once(&complexity_budget))
            .chain(pass.endpoint_consumption.iter())
        {
            if low_budget(budget, now)
                && let Some(reset) = budget.reset_at()
            {
                next_poll_at = next_poll_at.max(reset.clone());
            }
        }
    }
    pass.result = rebuild(
        &pass.result,
        pass.result
            .api_consumption()
            .clone()
            .with_next_poll_at(next_poll_at),
        now.clone(),
        false,
        "",
    )?;
    Ok(pass)
}
