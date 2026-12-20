use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::state::{
    ActorId, AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, CiConclusion, CiRun,
    CiStatus, Comment, CommentThread, CommitSha, ConsumptionUnit, ErrorCode, ExternalId, Forge,
    NonEmptyText, PartialError, PartialErrorScope, PullRequest, PullRequestInput,
    PullRequestNumber, PullRequestState, RepositoryId, Review, ReviewDecision, SCHEMA_VERSION,
    ThreadStatus, Ticket, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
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
    updated_at: Option<String>,
    author: Option<RawActor>,
    commits: Option<RawCommitsConnection>,
    reviews: Option<RawConnection>,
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
    id: String,
    number: u64,
    title: String,
    state: String,
    updated_at: Option<String>,
    comments: Option<RawConnection>,
    closed_by_pull_requests_references: Option<RawConnection>,
}

#[derive(Default)]
struct TaintIndex {
    unlocalized: Vec<String>,
    whole_repo: BTreeMap<usize, Vec<String>>,
    repo_prs: BTreeMap<usize, Vec<String>>,
    pr_nodes: BTreeMap<(usize, usize), Vec<String>>,
    repo_issues: BTreeMap<usize, Vec<String>>,
    issue_nodes: BTreeMap<(usize, usize), Vec<String>>,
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
    let taint = classify_errors(repos, &envelope.errors);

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

fn classify_errors(repos: &[GithubRepo], errors: &[GraphqlErrorEntry]) -> TaintIndex {
    let alias_to_idx: BTreeMap<String, usize> =
        (0..repos.len()).map(|idx| (repo_alias(idx), idx)).collect();
    let mut taint = TaintIndex::default();

    for entry in errors {
        let Some(path) = entry.path.as_deref() else {
            taint.unlocalized.push(entry.message.clone());
            continue;
        };
        let Some(PathSegment::Field(root)) = path.first() else {
            taint.unlocalized.push(entry.message.clone());
            continue;
        };
        let Some(&repo_idx) = alias_to_idx.get(root) else {
            taint.unlocalized.push(entry.message.clone());
            continue;
        };

        match path.get(1) {
            Some(PathSegment::Field(field)) if field == "pullRequests" => {
                if let (Some(PathSegment::Field(nodes_field)), Some(PathSegment::Index(node_idx))) =
                    (path.get(2), path.get(3))
                    && nodes_field == "nodes"
                {
                    taint
                        .pr_nodes
                        .entry((repo_idx, *node_idx))
                        .or_default()
                        .push(entry.message.clone());
                } else {
                    taint
                        .repo_prs
                        .entry(repo_idx)
                        .or_default()
                        .push(entry.message.clone());
                }
            }
            Some(PathSegment::Field(field)) if field == "issues" => {
                if let (Some(PathSegment::Field(nodes_field)), Some(PathSegment::Index(node_idx))) =
                    (path.get(2), path.get(3))
                    && nodes_field == "nodes"
                {
                    taint
                        .issue_nodes
                        .entry((repo_idx, *node_idx))
                        .or_default()
                        .push(entry.message.clone());
                } else {
                    taint
                        .repo_issues
                        .entry(repo_idx)
                        .or_default()
                        .push(entry.message.clone());
                }
            }
            None | Some(PathSegment::Field(_) | PathSegment::Index(_)) => {
                taint
                    .whole_repo
                    .entry(repo_idx)
                    .or_default()
                    .push(entry.message.clone());
            }
        }
    }

    taint
}

fn parse_repo_pull_requests(
    repo_idx: usize,
    repository: &RepositoryId,
    repo_obj: &Map<String, Value>,
    taint: &TaintIndex,
    out: &mut Vec<PullRequest>,
    partial_errors: &mut Vec<PartialError>,
) -> Result<(), DigestError> {
    if let Some(messages) = taint.repo_prs.get(&repo_idx) {
        for message in messages {
            partial_errors.push(make_partial_error(
                PartialErrorScope::Repository {
                    forge: Forge::Github,
                    repository: repository.clone(),
                },
                GRAPHQL_PARTIAL_CODE,
                message,
            )?);
        }
        return Ok(());
    }

    let Some(nodes) = extract_pr_connection_nodes(repository, repo_obj, partial_errors)? else {
        return Ok(());
    };

    for (node_idx, node_val) in nodes.into_iter().enumerate() {
        let maybe_number = extract_pr_number(&node_val);

        if let Some(messages) = taint.pr_nodes.get(&(repo_idx, node_idx)) {
            let scope = maybe_number.map_or(PartialErrorScope::Adapter, |number| {
                PartialErrorScope::PullRequest {
                    forge: Forge::Github,
                    repository: repository.clone(),
                    number,
                }
            });
            for message in messages {
                partial_errors.push(make_partial_error(
                    scope.clone(),
                    GRAPHQL_PARTIAL_CODE,
                    message,
                )?);
            }
            continue;
        }

        if node_val.is_null() {
            partial_errors.push(make_partial_error(
                PartialErrorScope::Adapter,
                GRAPHQL_PARTIAL_CODE,
                &format!("null pull request node at `{repository}` index {node_idx}"),
            )?);
            continue;
        }

        match parse_pull_request(repository, node_val) {
            Ok(pr) => out.push(pr),
            Err(failure) => {
                let scope = maybe_number.map_or(PartialErrorScope::Adapter, |number| {
                    PartialErrorScope::PullRequest {
                        forge: Forge::Github,
                        repository: repository.clone(),
                        number,
                    }
                });
                partial_errors.push(make_partial_error(scope, failure.code, &failure.message)?);
            }
        }
    }

    Ok(())
}

fn extract_pr_connection_nodes(
    repository: &RepositoryId,
    repo_obj: &Map<String, Value>,
    partial_errors: &mut Vec<PartialError>,
) -> Result<Option<Vec<Value>>, DigestError> {
    let repo_scope = || PartialErrorScope::Repository {
        forge: Forge::Github,
        repository: repository.clone(),
    };
    let Some(pr_conn_val) = repo_obj.get("pullRequests").filter(|v| !v.is_null()) else {
        partial_errors.push(make_partial_error(
            repo_scope(),
            GRAPHQL_PARTIAL_CODE,
            "missing `pullRequests` connection in GraphQL response",
        )?);
        return Ok(None);
    };

    let pr_conn: RawConnection = match serde_json::from_value(pr_conn_val.clone()) {
        Ok(conn) => conn,
        Err(err) => {
            partial_errors.push(make_partial_error(
                repo_scope(),
                GRAPHQL_PARTIAL_CODE,
                &format!("malformed `pullRequests` connection: {err}"),
            )?);
            return Ok(None);
        }
    };

    if pr_conn.page_info.as_ref().is_some_and(|p| p.has_next_page) {
        partial_errors.push(make_partial_error(
            repo_scope(),
            GRAPHQL_TRUNCATED_CODE,
            "pullRequests connection truncated (`hasNextPage = true`)",
        )?);
        return Ok(None);
    }

    if let Some(nodes) = pr_conn.nodes {
        Ok(Some(nodes))
    } else {
        partial_errors.push(make_partial_error(
            repo_scope(),
            GRAPHQL_PARTIAL_CODE,
            "missing `pullRequests.nodes` in GraphQL response",
        )?);
        Ok(None)
    }
}

fn extract_pr_number(val: &Value) -> Option<PullRequestNumber> {
    val.as_object()
        .and_then(|obj| obj.get("number"))
        .and_then(Value::as_u64)
        .and_then(|n| PullRequestNumber::new(n).ok())
}

fn parse_pull_request(
    repository: &RepositoryId,
    node_val: Value,
) -> Result<PullRequest, EntityFailure> {
    let raw: RawPullRequest = serde_json::from_value(node_val).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("malformed pull request node: {err}"),
    })?;

    let number = PullRequestNumber::new(raw.number).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: err.to_string(),
    })?;
    let title = NonEmptyText::parse(raw.title).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid pull request title: {err}"),
    })?;
    let state = parse_pr_state(&raw.state)?;
    let head_sha_raw = raw.head_ref_oid.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `headRefOid` on pull request".to_owned(),
    })?;
    let head_sha = CommitSha::parse(head_sha_raw).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid `headRefOid`: {err}"),
    })?;
    let updated_at_raw = raw.updated_at.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `updatedAt` on pull request".to_owned(),
    })?;
    let updated_at = Timestamp::parse(updated_at_raw).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid `updatedAt`: {err}"),
    })?;
    let author = parse_actor(raw.author)?;

    let ci_runs = parse_ci_runs(raw.commits, &head_sha)?;
    let reviews = parse_reviews(raw.reviews)?;
    let comments = parse_comments(raw.comments, "pull request comments")?;
    let threads = parse_review_threads(raw.review_threads)?;

    PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: repository.clone(),
        number,
        title,
        state,
        is_draft: raw.is_draft,
        head_sha,
        author,
        updated_at,
        ci_runs,
        reviews,
        comments,
        threads,
        tasks: Vec::new(),
    })
    .map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid normalized pull request: {err}"),
    })
}

fn parse_pr_state(raw: &str) -> Result<PullRequestState, EntityFailure> {
    match raw {
        "OPEN" => Ok(PullRequestState::Open),
        "CLOSED" => Ok(PullRequestState::Closed),
        "MERGED" => Ok(PullRequestState::Merged),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub pull request state `{other}`"),
        }),
    }
}

fn parse_actor(actor: Option<RawActor>) -> Result<ActorId, EntityFailure> {
    let login = actor.map_or_else(|| DELETED_GITHUB_USER_LOGIN.to_owned(), |a| a.login);
    ActorId::parse(login).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid actor login: {err}"),
    })
}

fn parse_ci_runs(
    commits: Option<RawCommitsConnection>,
    expected_head_sha: &CommitSha,
) -> Result<Vec<CiRun>, EntityFailure> {
    let commits = commits.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `commits` on pull request".to_owned(),
    })?;
    let commit_nodes = commits.nodes.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `commits.nodes` on pull request".to_owned(),
    })?;

    let Some(first_node_val) = commit_nodes.into_iter().next() else {
        return Ok(Vec::new());
    };
    if first_node_val.is_null() {
        return Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: "null commit node on pull request".to_owned(),
        });
    }
    let commit_node: RawCommitNode =
        serde_json::from_value(first_node_val).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("malformed commit node: {err}"),
        })?;
    let commit = commit_node.commit.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `commit` inside `commits.nodes[0]`".to_owned(),
    })?;
    if commit.oid != expected_head_sha.as_str() {
        return Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!(
                "latest commit oid `{}` does not match headRefOid `{expected_head_sha}`",
                commit.oid
            ),
        });
    }

    let Some(rollup) = commit.status_check_rollup else {
        return Ok(Vec::new());
    };
    let contexts = rollup.contexts.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `statusCheckRollup.contexts`".to_owned(),
    })?;
    let context_nodes = unwrap_connection(contexts, "statusCheckRollup.contexts")?;

    let mut runs = Vec::with_capacity(context_nodes.len());
    for node_val in context_nodes {
        if node_val.is_null() {
            return Err(EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: "null check context node in `statusCheckRollup.contexts`".to_owned(),
            });
        }
        let ctx: RawCheckContext =
            serde_json::from_value(node_val).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("malformed check context node: {err}"),
            })?;
        runs.push(map_check_context(ctx)?);
    }
    Ok(runs)
}

fn map_check_context(ctx: RawCheckContext) -> Result<CiRun, EntityFailure> {
    match ctx {
        RawCheckContext::CheckRun {
            id,
            database_id,
            name,
            status,
            conclusion,
            completed_at,
            started_at,
            check_suite,
        } => {
            let run_id_raw = database_id.map_or(id, |db_id| db_id.to_string());
            let run_id = ExternalId::parse(run_id_raw).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid CheckRun id: {err}"),
            })?;
            let run_name = NonEmptyText::parse(name).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid CheckRun name: {err}"),
            })?;
            let attempt = check_suite
                .and_then(|suite| suite.workflow_run)
                .map_or(1, |workflow_run| workflow_run.run_attempt);
            let mapped_status = parse_check_status(&status)?;
            let mapped_conclusion = conclusion
                .as_deref()
                .map(parse_check_conclusion)
                .transpose()?;
            let updated_at = completed_at
                .or(started_at)
                .map(Timestamp::parse)
                .transpose()
                .map_err(|err| EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("invalid CheckRun timestamp: {err}"),
                })?;

            CiRun::new(
                run_id,
                run_name,
                attempt,
                mapped_status,
                mapped_conclusion,
                updated_at,
            )
            .map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("inconsistent CheckRun state: {err}"),
            })
        }
        RawCheckContext::StatusContext {
            id,
            context,
            state,
            created_at,
            updated_at,
        } => {
            let run_id = ExternalId::parse(id).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid StatusContext id: {err}"),
            })?;
            let run_name = NonEmptyText::parse(context).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid StatusContext name: {err}"),
            })?;
            let (mapped_status, mapped_conclusion) = parse_status_context_state(&state)?;
            let ts = updated_at
                .or(created_at)
                .map(Timestamp::parse)
                .transpose()
                .map_err(|err| EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("invalid StatusContext timestamp: {err}"),
                })?;

            CiRun::new(run_id, run_name, 1, mapped_status, mapped_conclusion, ts).map_err(|err| {
                EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("inconsistent StatusContext state: {err}"),
                }
            })
        }
    }
}

fn parse_check_status(raw: &str) -> Result<CiStatus, EntityFailure> {
    match raw {
        "QUEUED" | "REQUESTED" | "WAITING" | "PENDING" => Ok(CiStatus::Queued),
        "IN_PROGRESS" => Ok(CiStatus::InProgress),
        "COMPLETED" => Ok(CiStatus::Completed),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub CheckStatusState `{other}`"),
        }),
    }
}

fn parse_check_conclusion(raw: &str) -> Result<CiConclusion, EntityFailure> {
    match raw {
        "SUCCESS" => Ok(CiConclusion::Success),
        "FAILURE" | "STARTUP_FAILURE" => Ok(CiConclusion::Failure),
        "CANCELLED" => Ok(CiConclusion::Cancelled),
        "TIMED_OUT" => Ok(CiConclusion::TimedOut),
        "NEUTRAL" => Ok(CiConclusion::Neutral),
        "SKIPPED" => Ok(CiConclusion::Skipped),
        "ACTION_REQUIRED" => Ok(CiConclusion::ActionRequired),
        "STALE" => Ok(CiConclusion::Stale),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub CheckConclusionState `{other}`"),
        }),
    }
}

fn parse_status_context_state(
    raw: &str,
) -> Result<(CiStatus, Option<CiConclusion>), EntityFailure> {
    match raw {
        "EXPECTED" => Ok((CiStatus::Queued, None)),
        "PENDING" => Ok((CiStatus::InProgress, None)),
        "SUCCESS" => Ok((CiStatus::Completed, Some(CiConclusion::Success))),
        "FAILURE" | "ERROR" => Ok((CiStatus::Completed, Some(CiConclusion::Failure))),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub StatusState `{other}`"),
        }),
    }
}

fn parse_reviews(conn: Option<RawConnection>) -> Result<Vec<Review>, EntityFailure> {
    let nodes = unwrap_optional_connection(conn, "reviews")?;
    let mut reviews = Vec::with_capacity(nodes.len());
    for node_val in nodes {
        if node_val.is_null() {
            return Err(EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: "null review node".to_owned(),
            });
        }
        let raw: RawReview = serde_json::from_value(node_val).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("malformed review node: {err}"),
        })?;
        let id = ExternalId::parse(raw.id).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("invalid review id: {err}"),
        })?;
        let author = parse_actor(raw.author)?;
        let decision = parse_review_decision(&raw.state)?;
        let submitted_at = raw
            .submitted_at
            .map(Timestamp::parse)
            .transpose()
            .map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("invalid review submittedAt: {err}"),
            })?;
        reviews.push(
            Review::new(id, author, decision, submitted_at).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("inconsistent review: {err}"),
            })?,
        );
    }
    Ok(reviews)
}

fn parse_review_decision(raw: &str) -> Result<ReviewDecision, EntityFailure> {
    match raw {
        "APPROVED" => Ok(ReviewDecision::Approved),
        "CHANGES_REQUESTED" => Ok(ReviewDecision::ChangesRequested),
        "COMMENTED" => Ok(ReviewDecision::Commented),
        "DISMISSED" => Ok(ReviewDecision::Dismissed),
        "PENDING" => Ok(ReviewDecision::Pending),
        other => Err(EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("unknown GitHub PullRequestReviewState `{other}`"),
        }),
    }
}

fn parse_comments(conn: Option<RawConnection>, label: &str) -> Result<Vec<Comment>, EntityFailure> {
    let nodes = unwrap_optional_connection(conn, label)?;
    let mut comments = Vec::with_capacity(nodes.len());
    for node_val in nodes {
        if node_val.is_null() {
            return Err(EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("null comment node in `{label}`"),
            });
        }
        let raw: RawComment = serde_json::from_value(node_val).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("malformed comment node in `{label}`: {err}"),
        })?;
        let id = ExternalId::parse(raw.id).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("invalid comment id: {err}"),
        })?;
        let author = parse_actor(raw.author)?;
        let created_at = Timestamp::parse(raw.created_at).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("invalid comment createdAt: {err}"),
        })?;
        let updated_at = Timestamp::parse(raw.updated_at).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("invalid comment updatedAt: {err}"),
        })?;
        comments.push(
            Comment::new(id, author, created_at, updated_at).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("inconsistent comment timestamps: {err}"),
            })?,
        );
    }
    Ok(comments)
}

fn parse_review_threads(conn: Option<RawConnection>) -> Result<Vec<CommentThread>, EntityFailure> {
    let nodes = unwrap_optional_connection(conn, "reviewThreads")?;
    let mut threads = Vec::with_capacity(nodes.len());
    for node_val in nodes {
        if node_val.is_null() {
            return Err(EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: "null reviewThread node".to_owned(),
            });
        }
        let raw: RawReviewThread =
            serde_json::from_value(node_val).map_err(|err| EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("malformed reviewThread node: {err}"),
            })?;
        let id = ExternalId::parse(raw.id).map_err(|err| EntityFailure {
            code: GRAPHQL_PARTIAL_CODE,
            message: format!("invalid reviewThread id: {err}"),
        })?;
        let status = if raw.is_resolved {
            ThreadStatus::Resolved
        } else {
            ThreadStatus::Unresolved
        };
        let comments = parse_comments(raw.comments, "reviewThread.comments")?;
        threads.push(
            CommentThread::new(id, status, raw.is_outdated, comments).map_err(|err| {
                EntityFailure {
                    code: GRAPHQL_PARTIAL_CODE,
                    message: format!("invalid reviewThread: {err}"),
                }
            })?,
        );
    }
    Ok(threads)
}

fn unwrap_optional_connection(
    conn: Option<RawConnection>,
    label: &str,
) -> Result<Vec<Value>, EntityFailure> {
    let conn = conn.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("missing `{label}` connection"),
    })?;
    unwrap_connection(conn, label)
}

fn unwrap_connection(conn: RawConnection, label: &str) -> Result<Vec<Value>, EntityFailure> {
    if conn.page_info.as_ref().is_some_and(|p| p.has_next_page) {
        return Err(EntityFailure {
            code: GRAPHQL_TRUNCATED_CODE,
            message: format!("`{label}` connection truncated (`hasNextPage = true`)"),
        });
    }
    conn.nodes.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("missing `{label}.nodes`"),
    })
}

fn parse_repo_issues(
    repo_idx: usize,
    repository: &RepositoryId,
    repo_obj: &Map<String, Value>,
    taint: &TaintIndex,
    out: &mut Vec<Ticket>,
    partial_errors: &mut Vec<PartialError>,
) -> Result<(), DigestError> {
    if let Some(messages) = taint.repo_issues.get(&repo_idx) {
        for message in messages {
            partial_errors.push(make_partial_error(
                PartialErrorScope::Adapter,
                GRAPHQL_ISSUES_PARTIAL_CODE,
                message,
            )?);
        }
        return Ok(());
    }

    let Some(issues_val) = repo_obj.get("issues") else {
        return Ok(());
    };
    if issues_val.is_null() {
        partial_errors.push(make_partial_error(
            PartialErrorScope::Adapter,
            GRAPHQL_ISSUES_PARTIAL_CODE,
            &format!("`issues` connection was null for `{repository}`"),
        )?);
        return Ok(());
    }

    let issues_conn: RawConnection = match serde_json::from_value(issues_val.clone()) {
        Ok(conn) => conn,
        Err(err) => {
            partial_errors.push(make_partial_error(
                PartialErrorScope::Adapter,
                GRAPHQL_ISSUES_PARTIAL_CODE,
                &format!("malformed `issues` connection for `{repository}`: {err}"),
            )?);
            return Ok(());
        }
    };

    if issues_conn
        .page_info
        .as_ref()
        .is_some_and(|p| p.has_next_page)
    {
        partial_errors.push(make_partial_error(
            PartialErrorScope::Adapter,
            GRAPHQL_ISSUES_TRUNCATED_CODE,
            &format!("`issues` connection truncated for `{repository}` (`hasNextPage = true`)"),
        )?);
    }

    let Some(nodes) = issues_conn.nodes else {
        partial_errors.push(make_partial_error(
            PartialErrorScope::Adapter,
            GRAPHQL_ISSUES_PARTIAL_CODE,
            &format!("missing `issues.nodes` for `{repository}`"),
        )?);
        return Ok(());
    };

    for (issue_idx, issue_val) in nodes.into_iter().enumerate() {
        let maybe_id = extract_issue_id(&issue_val);

        if let Some(messages) = taint.issue_nodes.get(&(repo_idx, issue_idx)) {
            let (scope, code) = maybe_id.map_or(
                (PartialErrorScope::Adapter, GRAPHQL_ISSUES_PARTIAL_CODE),
                |id| {
                    (
                        PartialErrorScope::Ticket {
                            tracker: Tracker::GithubIssues,
                            id,
                        },
                        GRAPHQL_PARTIAL_CODE,
                    )
                },
            );
            for message in messages {
                partial_errors.push(make_partial_error(scope.clone(), code, message)?);
            }
            continue;
        }

        if issue_val.is_null() {
            partial_errors.push(make_partial_error(
                PartialErrorScope::Adapter,
                GRAPHQL_ISSUES_PARTIAL_CODE,
                &format!("null issue node at `{repository}` index {issue_idx}"),
            )?);
            continue;
        }

        match parse_issue(repository, issue_val) {
            Ok(ticket) => out.push(ticket),
            Err(failure) => {
                let (scope, code) = maybe_id.map_or(
                    (PartialErrorScope::Adapter, GRAPHQL_ISSUES_PARTIAL_CODE),
                    |id| {
                        (
                            PartialErrorScope::Ticket {
                                tracker: Tracker::GithubIssues,
                                id,
                            },
                            failure.code,
                        )
                    },
                );
                partial_errors.push(make_partial_error(scope, code, &failure.message)?);
            }
        }
    }

    Ok(())
}

fn extract_issue_id(val: &Value) -> Option<ExternalId> {
    val.as_object()
        .and_then(|obj| obj.get("id"))
        .and_then(Value::as_str)
        .and_then(|raw| ExternalId::parse(raw).ok())
}

fn parse_issue(repository: &RepositoryId, node_val: Value) -> Result<Ticket, EntityFailure> {
    let scheduling = crate::plan::github_metadata(&node_val);
    let raw: RawIssue = serde_json::from_value(node_val).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("malformed issue node: {err}"),
    })?;
    let id = ExternalId::parse(raw.id).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid issue id: {err}"),
    })?;
    let number = PullRequestNumber::new(raw.number).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid issue number: {err}"),
    })?;
    let key = TicketKey::parse(format!("{repository}#{number}")).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid issue key: {err}"),
    })?;
    let title = NonEmptyText::parse(raw.title).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid issue title: {err}"),
    })?;
    let state = match raw.state.as_str() {
        "OPEN" => TicketState::parse("open"),
        "CLOSED" => TicketState::parse("closed"),
        other => {
            return Err(EntityFailure {
                code: GRAPHQL_PARTIAL_CODE,
                message: format!("unknown GitHub IssueState `{other}`"),
            });
        }
    }
    .map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid issue state: {err}"),
    })?;
    let updated_at_raw = raw.updated_at.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: "missing `updatedAt` on issue".to_owned(),
    })?;
    let updated_at = Timestamp::parse(updated_at_raw).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid issue updatedAt: {err}"),
    })?;
    let comments = parse_comments(raw.comments, "issue.comments")?;
    let has_open_pull_request = if let Some(connection) = raw.closed_by_pull_requests_references {
        if connection.page_info.is_none_or(|page| page.has_next_page) {
            return Err(EntityFailure {
                code: GRAPHQL_ISSUES_PARTIAL_CODE,
                message: "Incomplete linked pull requests".to_owned(),
            });
        }
        let nodes = connection.nodes.ok_or_else(|| EntityFailure {
            code: GRAPHQL_ISSUES_PARTIAL_CODE,
            message: "Missing linked pull requests".to_owned(),
        })?;
        let mut open = false;
        for node in nodes {
            match node.get("state").and_then(Value::as_str) {
                Some("OPEN") => open = true,
                Some("CLOSED" | "MERGED") => {}
                _ => {
                    return Err(EntityFailure {
                        code: GRAPHQL_ISSUES_PARTIAL_CODE,
                        message: "Invalid linked pull request state".to_owned(),
                    });
                }
            }
        }
        open
    } else {
        false
    };

    Ticket::new(TicketInput {
        scheduling,
        tracker: Tracker::GithubIssues,
        id,
        key,
        title,
        state,
        updated_at,
        coordinator: None,
        has_open_pull_request,
        comments,
    })
    .map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid normalized ticket: {err}"),
    })
}

pub fn make_partial_error(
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
