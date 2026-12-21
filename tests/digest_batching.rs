use std::{cell::RefCell, error::Error};

use agent_supervisor::{
    digest::{
        DigestConfig, DigestError, GithubRepo, GraphqlRequest, GraphqlTransport,
        RawGraphqlResponse, build_graphql_request, digest_github,
    },
    state::{PartialError, PartialErrorScope, Timestamp},
};
use serde_json::{Value, json};

struct Batches {
    requests: RefCell<Vec<GraphqlRequest>>,
    paginate: bool,
    fail_repo: Option<String>,
    remaining: u64,
    overflow: bool,
    fail_call: Option<usize>,
}

impl GraphqlTransport for Batches {
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        self.requests.borrow_mut().push(request.clone());
        let call = self.requests.borrow().len();
        if self.fail_call == Some(call) {
            return Err(DigestError::Timeout { timeout_secs: 20 });
        }
        let mut data = serde_json::Map::new();
        let sequence = u64::try_from(call).unwrap_or(u64::MAX);
        let cost = if self.overflow { u64::MAX } else { sequence };
        data.insert("rateLimit".into(), json!({"cost":cost,"remaining":self.remaining.saturating_sub(sequence),"limit":5000 + sequence,"resetAt":format!("2026-12-15T16:{sequence:02}:00Z")}));
        let fixture: Value = serde_json::from_str(include_str!(
            "fixtures/github_graphql_complete.json"
        ))
        .map_err(|error| DigestError::InvalidJson {
            message: error.to_string(),
        })?;
        let mut errors = Vec::new();
        for index in 0..request.variables.len() {
            let Some(name) = request
                .variables
                .get(&format!("name{index}"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let alias = format!("r{index}");
            let pr = fixture.pointer("/data/r0/pullRequests/nodes/0").ok_or(
                DigestError::InvalidConfig {
                    reason: "missing fixture PR",
                },
            )?;
            let mut repo = serde_json::Map::from_iter([
                ("nameWithOwner".into(), json!(format!("acme-corp/{name}"))),
                (
                    "pullRequests".into(),
                    json!({"nodes":[pr],"pageInfo":{"hasNextPage":false}}),
                ),
            ]);
            if let Some(cursor) = request.variables.get(&format!("issuesCursor{index}")) {
                let next = cursor.is_string();
                let mut ticket = fixture
                    .pointer("/data/r0/issues/nodes/0")
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or(DigestError::InvalidConfig {
                        reason: "missing fixture ticket",
                    })?;
                ticket.insert("id".into(), json!(format!("{name}-{next}")));
                ticket.insert("number".into(), json!(if next { 2 } else { 1 }));
                repo.insert("issues".into(), json!({"nodes":[ticket],"pageInfo":{"hasNextPage":self.paginate && !next,"endCursor":"next"}}));
            }
            let repo = if self.fail_repo.as_deref() == Some(name) {
                errors.push(json!({"message":"repository unavailable","path":[alias]}));
                Value::Null
            } else {
                Value::Object(repo)
            };
            data.insert(alias, repo);
        }
        Ok(RawGraphqlResponse {
            status_code: 200,
            body: json!({"data":data,"errors":errors}).to_string(),
        })
    }
}

fn config(count: usize, issues: bool) -> Result<DigestConfig, DigestError> {
    DigestConfig::new(
        (0..count)
            .map(|index| GithubRepo::parse(&format!("acme-corp/repo-{index}")))
            .collect::<Result<_, _>>()?,
    )
    .map(|config| config.with_include_issues(issues))
}

const fn transport() -> Batches {
    Batches {
        requests: RefCell::new(Vec::new()),
        paginate: false,
        fail_repo: None,
        remaining: 4000,
        overflow: false,
        fail_call: None,
    }
}

#[test]
fn every_digest_request_fits_the_node_budget() -> Result<(), Box<dyn Error>> {
    for issues in [true, false] {
        for count in [1, 8, 9, 11, 25, 51] {
            let transport = transport();
            let result = digest_github(
                &config(count, issues)?,
                None,
                Timestamp::parse("2026-12-15T14:00:00Z")?,
                &transport,
            )?;
            assert_eq!(result.pull_requests().len(), count);
            assert_eq!(result.tickets().len(), if issues { count } else { 0 });
            assert!(
                result.partial_errors().is_empty(),
                "{:?}",
                result.partial_errors()
            );
            let mut seen = Vec::new();
            for request in transport.requests.borrow().iter() {
                let names: Vec<_> = request
                    .variables
                    .iter()
                    .filter(|(key, _)| key.starts_with("name"))
                    .map(|(_, value)| value.clone())
                    .collect();
                let nodes = names.len() * if issues { 61_100 } else { 30_050 };
                assert!(nodes < 500_000, "{count} repos: {nodes} possible nodes");
                assert!(nodes <= 400_000);
                seen.extend(names);
            }
            seen.sort_by_key(Value::to_string);
            seen.dedup();
            assert_eq!(seen.len(), count);
        }
    }
    Ok(())
}

#[test]
fn batches_merge_results_errors_and_latest_quota() -> Result<(), Box<dyn Error>> {
    let transport = Batches {
        fail_repo: Some("repo-7".into()),
        ..transport()
    };
    let result = digest_github(
        &config(11, true)?,
        None,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &transport,
    )?;
    assert_eq!(transport.requests.borrow().len(), 2);
    assert_eq!(result.pull_requests().len(), 10);
    assert_eq!(result.tickets().len(), 10);
    assert_eq!(result.partial_errors().len(), 1);
    assert!(
        matches!(result.partial_errors().first().map(PartialError::scope), Some(PartialErrorScope::Repository { repository, .. }) if repository.as_str() == "acme-corp/repo-7")
    );
    assert_eq!(result.api_consumption().consumed(), 3);
    assert_eq!(result.api_consumption().remaining(), Some(3998));
    assert_eq!(
        result
            .api_consumption()
            .limit()
            .map(std::num::NonZeroU64::get),
        Some(5002)
    );
    assert_eq!(
        result.api_consumption().reset_at(),
        Some(&Timestamp::parse("2026-12-15T16:02:00Z")?)
    );
    Ok(())
}

#[test]
fn pagination_stays_inside_each_repository_batch() -> Result<(), Box<dyn Error>> {
    let transport = Batches {
        paginate: true,
        ..transport()
    };
    let result = digest_github(
        &config(11, true)?,
        None,
        Timestamp::parse("2026-12-15T14:00:00Z")?,
        &transport,
    )?;
    assert_eq!(transport.requests.borrow().len(), 4);
    assert_eq!(result.pull_requests().len(), 11);
    assert_eq!(result.tickets().len(), 22);
    assert!(result.partial_errors().is_empty());
    assert_eq!(result.api_consumption().consumed(), 10);
    assert_eq!(result.api_consumption().remaining(), Some(3996));
    for request in transport.requests.borrow().iter() {
        assert!(
            request
                .variables
                .keys()
                .filter(|key| key.starts_with("name"))
                .count()
                * 61_100
                <= 400_000
        );
    }
    Ok(())
}

#[test]
fn low_quota_stops_before_the_next_batch_or_page() -> Result<(), Box<dyn Error>> {
    for issues in [true, false] {
        let transport = Batches {
            remaining: 999,
            paginate: true,
            ..transport()
        };
        let result = digest_github(
            &config(25, issues)?,
            None,
            Timestamp::parse("2026-12-15T14:00:00Z")?,
            &transport,
        )?;
        assert_eq!(transport.requests.borrow().len(), 1);
        assert!(agent_supervisor::digest::is_rate_limit_skipped(&result));
        assert_eq!(result.api_consumption().consumed(), 1);
        assert_eq!(result.api_consumption().remaining(), Some(998));
        assert_eq!(result.pull_requests().len(), if issues { 6 } else { 13 });
    }
    Ok(())
}

#[test]
fn batch_failures_and_cost_overflow_return_errors() -> Result<(), Box<dyn Error>> {
    for overflow in [false, true] {
        let transport = Batches {
            overflow,
            fail_call: (!overflow).then_some(2),
            ..transport()
        };
        let result = digest_github(
            &config(11, true)?,
            None,
            Timestamp::parse("2026-12-15T14:00:00Z")?,
            &transport,
        );
        if overflow {
            assert!(matches!(
                result,
                Err(DigestError::MalformedHttpResponse {
                    reason: "repository batch rate-limit cost overflow"
                })
            ));
        } else {
            assert!(matches!(result, Err(DigestError::Timeout { .. })));
        }
    }
    Ok(())
}

#[test]
fn single_query_builder_rejects_empty_or_oversized_batches() -> Result<(), Box<dyn Error>> {
    for issues in [true, false] {
        for count in [0, 25] {
            let repositories = (0..count)
                .map(|index| GithubRepo::parse(&format!("acme-corp/repo-{index}")))
                .collect::<Result<Vec<_>, _>>()?;
            assert!(matches!(
                build_graphql_request(&repositories, issues),
                Err(DigestError::InvalidConfig { .. })
            ));
        }
    }
    Ok(())
}
