use std::collections::BTreeSet;

use serde_json::Value;

use super::{
    DigestConfig, DigestError, GraphqlRequest, GraphqlTransport, RawGraphqlResponse,
    parse_graphql_response, should_skip_for_rate_limit,
};
use crate::state::Timestamp;

pub(super) fn collect(
    config: &DigestConfig,
    request: &GraphqlRequest,
    response: RawGraphqlResponse,
    now: &Timestamp,
    transport: &impl GraphqlTransport,
) -> Result<RawGraphqlResponse, DigestError> {
    if response.status_code != 200 {
        return Ok(response);
    }
    let mut combined: Value =
        serde_json::from_str(&response.body).map_err(|error| DigestError::InvalidJson {
            message: error.to_string(),
        })?;
    let mut cursors = BTreeSet::new();
    for _ in 0..100 {
        if combined
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| !errors.is_empty())
        {
            break;
        }
        let pending: Vec<_> = (0..config.repositories.len())
            .filter_map(|index| {
                let page = combined.pointer(&format!("/data/r{index}/issues/pageInfo"))?;
                if page.get("hasNextPage").and_then(Value::as_bool) != Some(true) {
                    return None;
                }
                Some((
                    index,
                    page.get("endCursor").and_then(Value::as_str)?.to_owned(),
                ))
            })
            .collect();
        if pending.is_empty() {
            break;
        }
        let parsed = parse_graphql_response(
            &config.repositories,
            &RawGraphqlResponse {
                status_code: 200,
                body: combined.to_string(),
            },
            now.clone(),
        )?;
        if should_skip_for_rate_limit(parsed.api_consumption(), now, config.min_remaining_percent)
            .is_some()
        {
            break;
        }
        let mut next_request = request.clone();
        for (index, cursor) in &pending {
            if !cursors.insert((*index, cursor.clone())) {
                return Err(DigestError::MalformedHttpResponse {
                    reason: "issue pagination cursor did not advance",
                });
            }
            next_request.variables.insert(
                format!("issuesCursor{index}"),
                Value::String(cursor.clone()),
            );
        }
        let next = transport.execute(&next_request)?;
        if next.status_code != 200 {
            return Err(DigestError::HttpStatus {
                status: next.status_code,
                body: next.body,
            });
        }
        let next: Value =
            serde_json::from_str(&next.body).map_err(|error| DigestError::InvalidJson {
                message: error.to_string(),
            })?;
        if next
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| !errors.is_empty())
        {
            break;
        }
        merge_issue_pages(&mut combined, &next, &pending)?;
    }
    Ok(RawGraphqlResponse {
        status_code: 200,
        body: combined.to_string(),
    })
}

fn merge_issue_pages(
    combined: &mut Value,
    next: &Value,
    pending: &[(usize, String)],
) -> Result<(), DigestError> {
    for (index, _) in pending {
        let path = format!("/data/r{index}/issues");
        let Some(next_connection) = next.pointer(&path) else {
            continue;
        };
        let Some(next_nodes) = next_connection.get("nodes").and_then(Value::as_array) else {
            continue;
        };
        let Some(current) = combined.pointer_mut(&path).and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(nodes) = current.get_mut("nodes").and_then(Value::as_array_mut) else {
            continue;
        };
        nodes.extend(next_nodes.iter().cloned());
        if let Some(page) = next_connection.get("pageInfo") {
            current.insert("pageInfo".to_owned(), page.clone());
        }
    }
    let total_cost = combined
        .pointer("/data/rateLimit/cost")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .checked_add(
            next.pointer("/data/rateLimit/cost")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .ok_or(DigestError::MalformedHttpResponse {
            reason: "pagination rate-limit cost overflow",
        })?;
    let next_rate = next
        .pointer("/data/rateLimit")
        .ok_or(DigestError::MissingRateLimit)?;
    if let Some(rate) = combined.pointer_mut("/data/rateLimit") {
        *rate = next_rate.clone();
        if let Some(rate) = rate.as_object_mut() {
            rate.insert("cost".to_owned(), total_cost.into());
        }
    }
    Ok(())
}
