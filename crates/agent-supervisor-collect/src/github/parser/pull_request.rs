use super::{
    DELETED_GITHUB_USER_LOGIN, DigestError, EntityFailure, GRAPHQL_PARTIAL_CODE,
    GRAPHQL_TRUNCATED_CODE, RawActor, RawConnection, RawPullRequest, TaintIndex,
    make_partial_error, parse_ci_runs, parse_comments, parse_review_threads, parse_reviews,
};
use agent_supervisor_domain::{
    ActorId, CommitSha, Forge, NonEmptyText, PartialError, PartialErrorScope, PullRequest,
    PullRequestInput, PullRequestNumber, PullRequestState, RepositoryId, ReviewerAssignment,
    Timestamp,
};
use serde_json::{Map, Value};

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

    let Some(nodes) = extract_pr_connection_nodes(repository, repo_obj, partial_errors)? else {
        return Ok(());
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
            let scope = maybe_number.map_or(PartialErrorScope::Adapter, |number| {
                PartialErrorScope::PullRequest {
                    forge: Forge::Github,
                    repository: repository.clone(),
                    number,
                }
            });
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
    let repo_scope = || PartialErrorScope::GithubPullRequests {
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

    if pr_conn.page_info.as_ref().is_none_or(|p| p.has_next_page) {
        partial_errors.push(make_partial_error(
            repo_scope(),
            GRAPHQL_TRUNCATED_CODE,
            "pullRequests connection incomplete (missing or nonterminal pageInfo)",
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

    let (requested_reviewers, reviewer_assignments) =
        parse_requested_reviewers(raw.review_requests);

    PullRequest::new(PullRequestInput {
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
        is_draft: raw.is_draft,
        head_sha,
        author,
        updated_at,
        ci_runs,
        reviews,
        requested_reviewers,
        reviewer_assignments,
        review_viewer: None,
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

fn parse_requested_reviewers(
    connection: Option<RawConnection>,
) -> (Option<Vec<ActorId>>, Option<Vec<ReviewerAssignment>>) {
    let Some(connection) = connection else {
        return (None, None);
    };
    let Some(page_info) = connection.page_info else {
        return (None, None);
    };
    if page_info.has_next_page {
        return (None, None);
    }
    let Some(nodes) = connection.nodes else {
        return (None, None);
    };
    let mut reviewers = Vec::new();
    let mut assignments = Vec::new();
    for node in nodes {
        let Some(reviewer) = node.get("requestedReviewer").filter(|val| !val.is_null()) else {
            return (None, None);
        };
        let Some(typename) = reviewer.get("__typename").and_then(Value::as_str) else {
            return (None, None);
        };
        match typename {
            "User" => {
                let Some(login) = reviewer
                    .get("login")
                    .and_then(Value::as_str)
                    .and_then(|raw| ActorId::parse(raw).ok())
                else {
                    return (None, None);
                };
                reviewers.push(login.clone());
                let mut aliases = vec![login.clone()];
                if let Some(id) = reviewer
                    .get("databaseId")
                    .and_then(Value::as_u64)
                    .and_then(|id| ActorId::parse(id.to_string()).ok())
                {
                    reviewers.push(id.clone());
                    aliases.push(id);
                }
                assignments.push(ReviewerAssignment {
                    aliases,
                    login: Some(login),
                });
            }
            "Team" => {
                let slug = reviewer
                    .get("slug")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("unknown");
                let Ok(alias) = ActorId::parse(format!("team:{slug}")) else {
                    return (None, None);
                };
                assignments.push(ReviewerAssignment {
                    aliases: vec![alias],
                    login: None,
                });
            }
            "Bot" | "Mannequin" => {
                let label = reviewer
                    .get("login")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("unknown");
                let prefix = typename.to_ascii_lowercase();
                let Ok(alias) = ActorId::parse(format!("{prefix}:{label}")) else {
                    return (None, None);
                };
                assignments.push(ReviewerAssignment {
                    aliases: vec![alias],
                    login: None,
                });
            }
            other => {
                let Ok(alias) = ActorId::parse(format!("reviewer:{other}")) else {
                    return (None, None);
                };
                assignments.push(ReviewerAssignment {
                    aliases: vec![alias],
                    login: None,
                });
            }
        }
    }
    (Some(reviewers), Some(assignments))
}

pub(in crate::github) fn parse_merged_pr_node(
    repository: &RepositoryId,
    node_val: Value,
) -> Option<PullRequest> {
    let raw: RawPullRequest = serde_json::from_value(node_val).ok()?;
    if raw.state != "MERGED" {
        return None;
    }
    PullRequest::new(PullRequestInput {
        forge: Forge::Github,
        repository: repository.clone(),
        number: PullRequestNumber::new(raw.number).ok()?,
        title: NonEmptyText::parse(raw.title).ok()?,
        source_branch: raw
            .head_ref_name
            .and_then(|name| NonEmptyText::parse(name).ok()),
        destination_branch: raw
            .base_ref_name
            .and_then(|name| NonEmptyText::parse(name).ok()),
        state: PullRequestState::Merged,
        is_draft: false,
        head_sha: CommitSha::parse(raw.head_ref_oid?).ok()?,
        author: parse_actor(raw.author).ok()?,
        updated_at: Timestamp::parse(raw.updated_at?).ok()?,
        ci_runs: Vec::new(),
        reviews: Vec::new(),
        requested_reviewers: None,
        reviewer_assignments: None,
        review_viewer: None,
        comments: Vec::new(),
        threads: Vec::new(),
        tasks: Vec::new(),
    })
    .ok()
}

pub(super) fn parse_actor(actor: Option<RawActor>) -> Result<ActorId, EntityFailure> {
    let login = actor.map_or_else(|| DELETED_GITHUB_USER_LOGIN.to_owned(), |a| a.login);
    ActorId::parse(login).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("invalid actor login: {err}"),
    })
}
