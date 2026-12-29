pub(super) use issues::parse_issue_nodes;
pub(super) use pull_request::{parse_merged_pr_node, parse_pr_nodes};
mod errors;
use errors::classify_errors;
mod pull_request;
use pull_request::{parse_actor, parse_repo_pull_requests};
mod reviewers;
use reviewers::parse_requested_reviewers;
mod ci;
use ci::parse_ci_runs;
mod discussion;
use discussion::{parse_comments, parse_review_threads, parse_reviews, unwrap_connection};
mod issues;
use issues::parse_repo_issues;

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, ErrorCode,
    Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest, RepositoryId,
    SCHEMA_VERSION, Ticket, Timestamp,
};

use super::{
    DigestError, GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, GRAPHQL_PARTIAL_CODE,
    GRAPHQL_TRUNCATED_CODE, GithubRepo, RawGraphqlResponse, query::repo_alias,
};

const DELETED_GITHUB_USER_LOGIN: &str = "ghost";

#[derive(Deserialize)]
struct GraphqlEnvelope {
    data: Option<Map<String, Value>>,
    #[serde(default)]
    errors: Vec<GraphqlErrorEntry>,
}

#[derive(Deserialize)]
struct GraphqlErrorEntry {
    #[serde(rename = "type")]
    kind: Option<String>,
    message: String,
    #[serde(default)]
    path: Option<Vec<PathSegment>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PathSegment {
    Field(String),
    Index(usize),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRateLimit {
    cost: u64,
    remaining: u64,
    limit: u64,
    reset_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPageInfo {
    has_next_page: bool,
}

#[derive(Deserialize)]
struct RawActor {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawComment {
    id: String,
    created_at: String,
    updated_at: String,
    author: Option<RawActor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReview {
    id: String,
    state: String,
    submitted_at: Option<String>,
    author: Option<RawActor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewThread {
    id: String,
    is_resolved: bool,
    is_outdated: bool,
    comments: Option<RawConnection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawConnection {
    page_info: Option<RawPageInfo>,
    nodes: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct RawCommitNode {
    commit: Option<RawCommit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommit {
    oid: String,
    status_check_rollup: Option<RawStatusCheckRollup>,
}

#[derive(Deserialize)]
struct RawStatusCheckRollup {
    contexts: Option<RawConnection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCheckSuite {
    workflow_run: Option<RawWorkflowRun>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowRun {
    run_attempt: u32,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum RawCheckContext {
    #[serde(rename_all = "camelCase")]
    CheckRun {
        id: String,
        database_id: Option<u64>,
        name: String,
        status: String,
        conclusion: Option<String>,
        completed_at: Option<String>,
        started_at: Option<String>,
        check_suite: Option<RawCheckSuite>,
    },
    #[serde(rename_all = "camelCase")]
    StatusContext {
        id: String,
        context: String,
        state: String,
        created_at: Option<String>,
        updated_at: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPullRequest {
    number: u64,
    title: String,
    state: String,
    is_draft: bool,
    head_ref_oid: Option<String>,
    head_ref_name: Option<String>,
    base_ref_name: Option<String>,
    updated_at: Option<String>,
    author: Option<RawActor>,
    commits: Option<RawCommitsConnection>,
    reviews: Option<RawConnection>,
    review_requests: Option<RawConnection>,
    comments: Option<RawConnection>,
    review_threads: Option<RawConnection>,
}

#[derive(Deserialize)]
struct RawCommitsConnection {
    nodes: Option<Vec<Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIssue {
    number: u64,
    title: String,
    state: String,
    updated_at: Option<String>,
    comments: Option<RawConnection>,
    closed_by_pull_requests_references: Option<RawConnection>,
}

#[derive(Default)]
pub(super) struct TaintIndex {
    pub unlocalized: Vec<String>,
    pub whole_repo: BTreeMap<usize, Vec<String>>,
    pub repo_prs: BTreeMap<usize, Vec<String>>,
    pub pr_nodes: BTreeMap<(usize, usize), Vec<(&'static str, String)>>,
    pub repo_issues: BTreeMap<usize, Vec<String>>,
    pub issue_nodes: BTreeMap<(usize, usize), Vec<String>>,
}

struct EntityFailure {
    code: &'static str,
    message: String,
}

/// Parses a GitHub GraphQL HTTP response into a strictly validated [`AdapterResult`].
///
/// On HTTP 200 with GraphQL `errors` or partial/truncated data, affected pull requests,
/// repositories, or tickets are omitted from the result and reported in `partial_errors`
/// so downstream consumers emit zero events for them and keep their previous state.
///
/// # Errors
/// Returns [`DigestError`] on non-200 HTTP status, invalid JSON, total GraphQL failure
/// without `data`, missing `rateLimit`, or invalid normalized state.
pub fn parse_graphql_response(
    repos: &[GithubRepo],
    response: &RawGraphqlResponse,
    collected_at: Timestamp,
) -> Result<AdapterResult, DigestError> {
    if repos.is_empty() {
        return Err(DigestError::InvalidConfig {
            reason: "at least one GitHub repository is required",
        });
    }
    let page = decode(repos, response)?;
    normalize(repos, page, collected_at)
}

pub(super) struct Response {
    pub data: Map<String, Value>,
    pub taint: TaintIndex,
    pub api_consumption: ApiConsumption,
    pub rate_limited: bool,
}

pub(super) fn decode(
    repos: &[GithubRepo],
    response: &RawGraphqlResponse,
) -> Result<Response, DigestError> {
    if response.status_code != 200 {
        return Err(DigestError::HttpStatus {
            status: response.status_code,
            body: response.body.clone(),
        });
    }

    let envelope: GraphqlEnvelope =
        serde_json::from_str(&response.body).map_err(|err| DigestError::InvalidJson {
            message: format!("failed to parse GraphQL JSON: {err}"),
        })?;

    let Some(data) = envelope.data else {
        if !envelope.errors.is_empty() {
            return Err(DigestError::GraphqlFailure {
                messages: envelope.errors.into_iter().map(|e| e.message).collect(),
            });
        }
        return Err(DigestError::InvalidJson {
            message: "GraphQL response is missing `data`".to_owned(),
        });
    };

    let api_consumption = parse_rate_limit(&data)?;
    let rate_limited = envelope.errors.iter().any(|entry| {
        entry.kind.as_deref() == Some("RATE_LIMITED")
            || entry
                .message
                .to_ascii_lowercase()
                .contains("secondary rate limit")
    });
    Ok(Response {
        data,
        taint: classify_errors(repos, &envelope.errors),
        api_consumption,
        rate_limited,
    })
}

fn normalize(
    repos: &[GithubRepo],
    page: Response,
    collected_at: Timestamp,
) -> Result<AdapterResult, DigestError> {
    let Response {
        data,
        taint,
        api_consumption,
        ..
    } = page;
    if !taint.unlocalized.is_empty() {
        let partial_errors = taint
            .unlocalized
            .iter()
            .map(|msg| make_partial_error(PartialErrorScope::Adapter, GRAPHQL_PARTIAL_CODE, msg))
            .collect::<Result<Vec<_>, _>>()?;
        return AdapterResult::new(AdapterResultInput {
            schema_version: SCHEMA_VERSION,
            adapter: AdapterId::Github,
            collected_at,
            api_consumption,
            pull_requests: Vec::new(),
            tickets: Vec::new(),
            partial_errors,
        })
        .map_err(DigestError::Validation);
    }

    let mut pull_requests = Vec::new();
    let mut tickets = Vec::new();
    let mut partial_errors = Vec::new();

    for (repo_idx, repo) in repos.iter().enumerate() {
        parse_repository_entry(
            repo_idx,
            repo,
            &data,
            &taint,
            &mut pull_requests,
            &mut tickets,
            &mut partial_errors,
        )?;
    }

    AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at,
        api_consumption,
        pull_requests,
        tickets,
        partial_errors,
    })
    .map_err(DigestError::Validation)
}

fn parse_repository_entry(
    repo_idx: usize,
    repo: &GithubRepo,
    data: &Map<String, Value>,
    taint: &TaintIndex,
    pull_requests: &mut Vec<PullRequest>,
    tickets: &mut Vec<Ticket>,
    partial_errors: &mut Vec<PartialError>,
) -> Result<(), DigestError> {
    let alias = repo_alias(repo_idx);
    let repo_value = data.get(&alias);
    let repository_id = resolve_repository_id(repo_value, repo);

    if let Some(messages) = taint.whole_repo.get(&repo_idx) {
        for message in messages {
            partial_errors.push(make_partial_error(
                PartialErrorScope::Repository {
                    forge: Forge::Github,
                    repository: repository_id.clone(),
                },
                GRAPHQL_PARTIAL_CODE,
                message,
            )?);
        }
        return Ok(());
    }

    let Some(repo_obj) = repo_value.and_then(Value::as_object) else {
        partial_errors.push(make_partial_error(
            PartialErrorScope::Repository {
                forge: Forge::Github,
                repository: repository_id,
            },
            GRAPHQL_PARTIAL_CODE,
            &format!(
                "repository `{}` was null or missing in GraphQL response",
                repo.repository_id()
            ),
        )?);
        return Ok(());
    };

    parse_repo_pull_requests(
        repo_idx,
        &repository_id,
        repo_obj,
        taint,
        pull_requests,
        partial_errors,
    )?;
    parse_repo_issues(
        repo_idx,
        &repository_id,
        repo_obj,
        taint,
        tickets,
        partial_errors,
    )
}

fn parse_rate_limit(data: &Map<String, Value>) -> Result<ApiConsumption, DigestError> {
    let Some(raw_val) = data.get("rateLimit").filter(|v| !v.is_null()) else {
        return Err(DigestError::MissingRateLimit);
    };
    let raw: RawRateLimit =
        serde_json::from_value(raw_val.clone()).map_err(|err| DigestError::InvalidJson {
            message: format!("invalid `rateLimit` object: {err}"),
        })?;
    let reset_at = Timestamp::parse(raw.reset_at).map_err(DigestError::Validation)?;
    ApiConsumption::new(
        ConsumptionUnit::Points,
        raw.cost,
        Some(raw.remaining),
        Some(raw.limit),
        Some(reset_at),
    )
    .map_err(DigestError::Validation)
}

fn resolve_repository_id(repo_value: Option<&Value>, requested: &GithubRepo) -> RepositoryId {
    repo_value
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("nameWithOwner"))
        .and_then(Value::as_str)
        .and_then(|raw| RepositoryId::parse(raw).ok())
        .unwrap_or_else(|| requested.repository_id().clone())
}

pub(super) fn make_partial_error(
    scope: PartialErrorScope,
    code: &str,
    raw_message: &str,
) -> Result<PartialError, DigestError> {
    let error_code = ErrorCode::parse(code).map_err(DigestError::Validation)?;
    let sanitized = sanitize_diagnostic_message(raw_message);
    let message = NonEmptyText::parse(sanitized).map_err(DigestError::Validation)?;
    Ok(PartialError::new(scope, Some(error_code), message))
}

fn sanitize_diagnostic_message(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "unspecified GraphQL partial error".to_owned()
    } else {
        trimmed.to_owned()
    }
}
