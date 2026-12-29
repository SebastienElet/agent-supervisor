use std::borrow::Cow;

use super::{
    DELETED_GITHUB_USER_LOGIN, DigestError, EntityFailure, GRAPHQL_PARTIAL_CODE,
    GRAPHQL_TRUNCATED_CODE, RawActor, RawConnection, RawPullRequest, TaintIndex,
    make_partial_error, parse_ci_runs, parse_comments, parse_requested_reviewers,
    parse_review_threads, parse_reviews,
};
use agent_supervisor_domain::{
    ActorId, CommitSha, Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, Timestamp,
};
use serde_json::{Map, Value};

fn partial_failure(message: impl Into<String>) -> EntityFailure {
    EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: message.into(),
    }
}

fn pr_scope(repository: &RepositoryId, number: Option<PullRequestNumber>) -> PartialErrorScope {
    number.map_or(PartialErrorScope::Adapter, |number| {
        PartialErrorScope::PullRequest {
            forge: Forge::Github,
            repository: repository.clone(),
            number,
        }
    })
}

pub(super) fn parse_repo_pull_requests(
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
                PartialErrorScope::GithubPullRequests {
                    repository: repository.clone(),
                },
                GRAPHQL_PARTIAL_CODE,
                message,
            )?);
        }
        return Ok(());
    }

    let nodes = match unwrap_pr_connection(repo_obj) {
        Ok(nodes) => nodes,
        Err((code, message)) => {
            partial_errors.push(make_partial_error(
                PartialErrorScope::GithubPullRequests {
                    repository: repository.clone(),
                },
                code,
                &message,
            )?);
            return Ok(());
        }
    };

    parse_pr_nodes(repo_idx, repository, nodes, taint, out, partial_errors)
}

pub(in crate::github) fn parse_pr_nodes(
    repo_idx: usize,
    repository: &RepositoryId,
    nodes: Vec<Value>,
    taint: &TaintIndex,
    out: &mut Vec<PullRequest>,
    partial_errors: &mut Vec<PartialError>,
) -> Result<(), DigestError> {
    for (node_idx, node_val) in nodes.into_iter().enumerate() {
        let maybe_number = extract_pr_number(&node_val);

        if let Some(messages) = taint.pr_nodes.get(&(repo_idx, node_idx)) {
            let scope = pr_scope(repository, maybe_number);
            for (code, message) in messages {
                partial_errors.push(make_partial_error(scope.clone(), code, message)?);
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
                let scope = pr_scope(repository, maybe_number);
                partial_errors.push(make_partial_error(scope, failure.code, &failure.message)?);
            }
        }
    }

    Ok(())
}

fn unwrap_pr_connection(
    repo_obj: &Map<String, Value>,
) -> Result<Vec<Value>, (&'static str, String)> {
    let Some(pr_conn_val) = repo_obj.get("pullRequests").filter(|v| !v.is_null()) else {
        return Err((
            GRAPHQL_PARTIAL_CODE,
            "missing `pullRequests` connection in GraphQL response".to_owned(),
        ));
    };

    let pr_conn: RawConnection = match serde_json::from_value(pr_conn_val.clone()) {
        Ok(conn) => conn,
        Err(err) => {
            return Err((
                GRAPHQL_PARTIAL_CODE,
                format!("malformed `pullRequests` connection: {err}"),
            ));
        }
    };

    if pr_conn.page_info.as_ref().is_none_or(|p| p.has_next_page) {
        return Err((
            GRAPHQL_TRUNCATED_CODE,
            "pullRequests connection incomplete (missing or nonterminal pageInfo)".to_owned(),
        ));
    }

    let Some(nodes) = pr_conn.nodes else {
        return Err((
            GRAPHQL_PARTIAL_CODE,
            "missing `pullRequests.nodes` in GraphQL response".to_owned(),
        ));
    };
    Ok(nodes)
}

fn extract_pr_number(val: &Value) -> Option<PullRequestNumber> {
    val.as_object()
        .and_then(|obj| obj.get("number"))
        .and_then(Value::as_u64)
        .and_then(|n| PullRequestNumber::new(n).ok())
}

fn build_pr_input(
    repository: &RepositoryId,
    raw: RawPullRequest,
    state: PullRequestState,
    is_draft: bool,
) -> Result<PullRequestInput, EntityFailure> {
    let number =
        PullRequestNumber::new(raw.number).map_err(|err| partial_failure(err.to_string()))?;
    let title = NonEmptyText::parse(raw.title)
        .map_err(|err| partial_failure(format!("invalid pull request title: {err}")))?;
    let Some(head_sha_raw) = raw.head_ref_oid else {
        return Err(partial_failure("missing `headRefOid` on pull request"));
    };
    let head_sha = CommitSha::parse(head_sha_raw)
        .map_err(|err| partial_failure(format!("invalid `headRefOid`: {err}")))?;
    let Some(updated_at_raw) = raw.updated_at else {
        return Err(partial_failure("missing `updatedAt` on pull request"));
    };
    let updated_at = Timestamp::parse(updated_at_raw)
        .map_err(|err| partial_failure(format!("invalid `updatedAt`: {err}")))?;
    let author = parse_actor(raw.author)?;

    Ok(PullRequestInput {
        forge: Forge::Github,
        repository: repository.clone(),
        number,
        title,
        source_branch: raw
            .head_ref_name
            .and_then(|name| NonEmptyText::parse(name).ok()),
        destination_branch: raw
            .base_ref_name
            .and_then(|name| NonEmptyText::parse(name).ok()),
        state,
        is_draft,
        head_sha,
        merge_commit_sha: None,
        author,
        updated_at,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })
}

fn parse_pull_request(
    repository: &RepositoryId,
    node_val: Value,
) -> Result<PullRequest, EntityFailure> {
    let mut raw: RawPullRequest = serde_json::from_value(node_val)
        .map_err(|err| partial_failure(format!("malformed pull request node: {err}")))?;

    let state = parse_pr_state(&raw.state)?;
    let is_draft = raw.is_draft;
    let commits = raw.commits.take();
    let reviews_conn = raw.reviews.take();
    let comments_conn = raw.comments.take();
    let threads_conn = raw.review_threads.take();
    let requests_conn = raw.review_requests.take();

    let mut input = build_pr_input(repository, raw, state, is_draft)?;
    input.ci_runs = parse_ci_runs(commits, &input.head_sha)?;
    input.reviews = parse_reviews(reviews_conn)?;
    input.comments = parse_comments(comments_conn, "pull request comments")?;
    input.threads = parse_review_threads(threads_conn)?;
    let (requested_reviewers, reviewer_assignments) = parse_requested_reviewers(requests_conn);
    input.requested_reviewers = requested_reviewers;
    input.reviewer_assignments = reviewer_assignments;

    PullRequest::new(input)
        .map_err(|err| partial_failure(format!("invalid normalized pull request: {err}")))
}

fn parse_pr_state(raw: &str) -> Result<PullRequestState, EntityFailure> {
    match raw {
        "OPEN" => Ok(PullRequestState::Open),
        "CLOSED" => Ok(PullRequestState::Closed),
        "MERGED" => Ok(PullRequestState::Merged),
        other => Err(partial_failure(format!(
            "unknown GitHub pull request state `{other}`"
        ))),
    }
}

pub(in crate::github) fn parse_merged_pr_node(
    repository: &RepositoryId,
    node_val: Value,
) -> Option<PullRequest> {
    let raw: RawPullRequest = serde_json::from_value(node_val).ok()?;
    if raw.state != "MERGED" {
        return None;
    }
    let input = build_pr_input(repository, raw, PullRequestState::Merged, false).ok()?;
    PullRequest::new(input).ok()
}

pub(super) fn parse_actor(actor: Option<RawActor>) -> Result<ActorId, EntityFailure> {
    let login = actor.map_or(Cow::Borrowed(DELETED_GITHUB_USER_LOGIN), |a| {
        Cow::Owned(a.login)
    });
    ActorId::parse(login.as_ref())
        .map_err(|err| partial_failure(format!("invalid actor login: {err}")))
}
