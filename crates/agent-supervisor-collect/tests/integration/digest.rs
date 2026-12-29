use std::{cell::RefCell, error::Error};

use agent_supervisor_collect::github::{
    DEFAULT_MIN_REMAINING_PERCENT, DigestConfig, DigestError, DigestSnapshot,
    GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_PARTIAL_CODE, GRAPHQL_TRUNCATED_CODE, GithubRepo,
    GraphqlRequest, GraphqlTransport, RATE_LIMIT_LOW_CODE, RawGraphqlResponse, digest_github,
    is_rate_limit_skipped, parse_graphql_response, parse_http_response, reconcile_snapshot,
    timestamp_from_unix_secs,
};
use agent_supervisor_domain::{
    AdapterResult, ApiConsumption, ConsumptionUnit, ErrorCode, Forge, PartialErrorScope,
    PullRequestNumber, RepositoryId, Timestamp,
};

use crate::github;

pub(crate) const COMPLETE_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_complete.json");
pub(crate) const PARTIAL_ERRORS_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_partial_errors.json");
pub(crate) const PARTIAL_NO_ERRORS_FIXTURE: &str =
    include_str!("../../../../tests/fixtures/github_graphql_partial_no_errors.json");

pub(crate) struct RecordingTransport {
    response: RawGraphqlResponse,
    calls: RefCell<Vec<GraphqlRequest>>,
}

impl RecordingTransport {
    pub(crate) const fn ok_json(body: String) -> Self {
        Self {
            response: RawGraphqlResponse {
                status_code: 200,
                body,
            },
            calls: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn call_count(&self) -> usize {
        self.calls.borrow().len()
    }
}

impl GraphqlTransport for RecordingTransport {
    fn execute(&self, request: &GraphqlRequest) -> Result<RawGraphqlResponse, DigestError> {
        self.calls.borrow_mut().push(request.clone());
        github::response(
            &self.response.body,
            request
                .variables
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        )
    }
}

pub(crate) fn two_repos() -> Result<Vec<GithubRepo>, Box<dyn Error>> {
    Ok(vec![
        GithubRepo::parse("acme/service")?,
        GithubRepo::parse("acme/docs")?,
    ])
}

pub(crate) fn assert_pr_partial_error(
    result: &AdapterResult,
    repo: &str,
    number: u64,
    expected_code: &str,
) -> Result<(), Box<dyn Error>> {
    let scope = PartialErrorScope::PullRequest {
        forge: Forge::Github,
        repository: RepositoryId::parse(repo)?,
        number: PullRequestNumber::new(number)?,
    };
    assert!(
        result
            .partial_errors()
            .iter()
            .any(|e| e.scope() == &scope && e.code().map(ErrorCode::as_str) == Some(expected_code))
    );
    Ok(())
}

mod complete;
mod errors;
mod links;
mod partial;
mod review_requests;
