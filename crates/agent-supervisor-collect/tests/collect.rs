use std::{cell::RefCell, collections::BTreeMap, error::Error};

use agent_supervisor_collect::{
    bitbucket::{
        BitbucketConfig, BitbucketEdition, BitbucketError, BktTransport, digest_bitbucket,
    },
    github::{
        DigestConfig, DigestError, GithubRepo, GraphqlRequest, GraphqlTransport,
        RawGraphqlResponse, build_graphql_request, digest_github,
    },
    linear::{
        LinearConfig, LinearError, LinearRequest, LinearResponse, LinearTransport,
        collect_linear_with_previous, digest_linear,
    },
    polling::{DigestSnapshot, is_rate_limit_skipped, reconcile_snapshot},
};
use agent_supervisor_domain::{
    AdapterId, ApiConsumption, ConsumptionUnit, RepositoryId, Timestamp, Tracker,
};
use graphql_parser::query::{Definition, OperationDefinition, parse_query};
use serde_json::json;

type TestResult = Result<(), Box<dyn Error>>;

struct StaticGithubTransport {
    response: RawGraphqlResponse,
    calls: RefCell<usize>,
}

impl GraphqlTransport for StaticGithubTransport {
    fn execute(&self, _request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        *self.calls.borrow_mut() += 1;
        Ok(self.response.clone())
    }
}

struct StaticBitbucketTransport {
    responses: BTreeMap<String, String>,
    calls: RefCell<usize>,
}

impl BktTransport for StaticBitbucketTransport {
    fn get(&self, path: &str) -> Result<String, BitbucketError> {
        *self.calls.borrow_mut() += 1;
        self.responses
            .get(path)
            .cloned()
            .ok_or_else(|| BitbucketError::Transport(format!("unexpected path: {path}")))
    }
}

struct StaticLinearTransport {
    response: LinearResponse,
    calls: RefCell<usize>,
}

impl LinearTransport for StaticLinearTransport {
    fn execute(&self, _request: &LinearRequest) -> Result<LinearResponse, LinearError> {
        *self.calls.borrow_mut() += 1;
        Ok(self.response.clone())
    }
}

#[test]
fn github_query_parses_and_rate_limit_guard_skips_without_transport_call() -> TestResult {
    let repo = GithubRepo::parse("acme/service")?;
    let request = build_graphql_request(std::slice::from_ref(&repo), true)?;
    let parsed = parse_query::<String>(&request.query)?;
    assert!(matches!(
        parsed.definitions.as_slice(),
        [Definition::Operation(OperationDefinition::Query(_))]
    ));

    let config = DigestConfig::new(vec![repo])?;
    let previous = ApiConsumption::new(
        ConsumptionUnit::Points,
        10,
        Some(100),
        Some(5000),
        Some(Timestamp::parse("2026-12-15T15:00:00Z")?),
    )?;
    let transport = StaticGithubTransport {
        response: RawGraphqlResponse {
            status_code: 200,
            body: "{}".to_owned(),
        },
        calls: RefCell::new(0),
    };
    let result = digest_github(
        &config,
        Some(&previous),
        Timestamp::parse("2026-12-15T14:30:00Z")?,
        &transport,
    )?;
    assert_eq!(*transport.calls.borrow(), 0);
    assert!(is_rate_limit_skipped(&result));
    let reconciled = reconcile_snapshot(&DigestSnapshot::empty(), &result);
    assert!(reconciled.skipped);
    Ok(())
}

#[test]
fn bitbucket_rejects_malformed_response_as_partial_and_enforces_poll_interval() -> TestResult {
    let config = BitbucketConfig::new(
        vec![RepositoryId::parse("acme/service")?],
        BitbucketEdition::Cloud,
    )?
    .with_polling(600, 1000, 100)?;
    let transport = StaticBitbucketTransport {
        responses: BTreeMap::from([(
            "/repositories/acme/service/pullrequests?state=OPEN&pagelen=100".to_owned(),
            "{not valid json".to_owned(),
        )]),
        calls: RefCell::new(0),
    };
    let t0 = Timestamp::parse("2026-12-16T12:00:00Z")?;
    let first = digest_bitbucket(&config, None, t0, &transport)?;
    assert_eq!(first.adapter(), AdapterId::Bitbucket);
    assert!(first.is_partial());
    assert_eq!(*transport.calls.borrow(), 1);

    let t1 = Timestamp::parse("2026-12-16T12:05:00Z")?;
    let skipped = digest_bitbucket(&config, Some(&first), t1, &transport)?;
    assert_eq!(*transport.calls.borrow(), 1);
    assert_eq!(skipped.api_consumption().consumed(), 0);
    let reconciled = reconcile_snapshot(&DigestSnapshot::empty(), &skipped);
    assert!(reconciled.skipped);
    Ok(())
}

#[test]
fn linear_normalizes_excludes_dot_and_respects_polling_interval() -> TestResult {
    let body = json!({
        "data": {
            "issues": {
                "pageInfo": { "hasNextPage": false },
                "nodes": [
                    {
                        "id": "lin-1",
                        "identifier": "ENG-1",
                        "title": "Tracked task",
                        "updatedAt": "2026-12-01T10:00:00Z",
                        "createdAt": "2026-12-01T09:00:00Z",
                        "priority": 1,
                        "creator": { "id": "user-1" },
                        "assignee": { "id": "user-2" },
                        "state": { "type": "started" },
                        "labels": { "nodes": [{ "name": "coord:supervisor" }], "pageInfo": { "hasNextPage": false } },
                        "comments": { "nodes": [], "pageInfo": { "hasNextPage": false } }
                    },
                    {
                        "id": "lin-2",
                        "identifier": "ENG-2",
                        "title": "Delegated to DOT",
                        "updatedAt": "2026-12-01T10:00:00Z",
                        "createdAt": "2026-12-01T09:00:00Z",
                        "priority": 2,
                        "creator": { "id": "user-1" },
                        "assignee": null,
                        "state": { "type": "unstarted" },
                        "labels": { "nodes": [{ "name": "coord:DOT" }], "pageInfo": { "hasNextPage": false } },
                        "comments": { "nodes": [], "pageInfo": { "hasNextPage": false } }
                    }
                ]
            }
        }
    })
    .to_string();
    let transport = StaticLinearTransport {
        response: LinearResponse {
            status_code: 200,
            headers: BTreeMap::new(),
            body,
        },
        calls: RefCell::new(0),
    };
    let config = LinearConfig::new("ENG".to_owned())?;
    let t0 = Timestamp::parse("2026-12-01T10:01:00Z")?;
    let pass = digest_linear(&config, None, t0, &transport)?;
    assert_eq!(pass.result.tickets().len(), 1);
    assert_eq!(
        pass.result
            .tickets()
            .first()
            .map(agent_supervisor_domain::Ticket::tracker),
        Some(Tracker::Linear)
    );
    assert_eq!(*transport.calls.borrow(), 1);

    let t1 = Timestamp::parse("2026-12-01T10:02:00Z")?;
    let skipped = collect_linear_with_previous(&config, Some(&pass.result), t1, &transport)?;
    assert_eq!(*transport.calls.borrow(), 1);
    assert_eq!(skipped.api_consumption().consumed(), 0);

    let t2 = Timestamp::parse("2026-12-01T10:03:00Z")?;
    let resumed = collect_linear_with_previous(&config, Some(&skipped), t2, &transport)?;
    assert_eq!(*transport.calls.borrow(), 2);
    assert_eq!(resumed.tickets().len(), 1);
    Ok(())
}
