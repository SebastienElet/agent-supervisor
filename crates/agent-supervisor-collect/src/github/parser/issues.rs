use super::{
    DigestError, EntityFailure, GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE,
    GRAPHQL_PARTIAL_CODE, RawConnection, RawIssue, TaintIndex, make_partial_error, parse_comments,
};
use agent_supervisor_domain::{
    ExternalId, NonEmptyText, PartialError, PartialErrorScope, PullRequestNumber, RepositoryId,
    Ticket, TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};
use serde_json::{Map, Value};

pub(super) fn parse_repo_issues(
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
                PartialErrorScope::GithubIssues {
                    repository: repository.clone(),
                },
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
            PartialErrorScope::GithubIssues {
                repository: repository.clone(),
            },
            GRAPHQL_ISSUES_PARTIAL_CODE,
            &format!("`issues` connection was null for `{repository}`"),
        )?);
        return Ok(());
    }

    let issues_conn: RawConnection = match serde_json::from_value(issues_val.clone()) {
        Ok(conn) => conn,
        Err(err) => {
            partial_errors.push(make_partial_error(
                PartialErrorScope::GithubIssues {
                    repository: repository.clone(),
                },
                GRAPHQL_ISSUES_PARTIAL_CODE,
                &format!("malformed `issues` connection for `{repository}`: {err}"),
            )?);
            return Ok(());
        }
    };

    if issues_conn
        .page_info
        .as_ref()
        .is_none_or(|p| p.has_next_page)
    {
        partial_errors.push(make_partial_error(
            PartialErrorScope::GithubIssues {
                repository: repository.clone(),
            },
            GRAPHQL_ISSUES_TRUNCATED_CODE,
            &format!(
                "`issues` connection truncated for `{repository}` (missing or nonterminal pageInfo)"
            ),
        )?);
        return Ok(());
    }

    let Some(nodes) = issues_conn.nodes else {
        partial_errors.push(make_partial_error(
            PartialErrorScope::GithubIssues {
                repository: repository.clone(),
            },
            GRAPHQL_ISSUES_PARTIAL_CODE,
            &format!("missing `issues.nodes` for `{repository}`"),
        )?);
        return Ok(());
    };

    parse_issue_nodes(repo_idx, repository, nodes, taint, out, partial_errors)
}

pub(in crate::github) fn parse_issue_nodes(
    repo_idx: usize,
    repository: &RepositoryId,
    nodes: Vec<Value>,
    taint: &TaintIndex,
    out: &mut Vec<Ticket>,
    partial_errors: &mut Vec<PartialError>,
) -> Result<(), DigestError> {
    let Some(ids) = nodes
        .iter()
        .map(extract_issue_id)
        .collect::<Option<Vec<_>>>()
    else {
        partial_errors.push(make_partial_error(
            PartialErrorScope::GithubIssues {
                repository: repository.clone(),
            },
            GRAPHQL_ISSUES_PARTIAL_CODE,
            "missing or invalid issue identity",
        )?);
        return Ok(());
    };
    for (issue_idx, (issue_val, id)) in nodes.into_iter().zip(ids).enumerate() {
        let scope = PartialErrorScope::Ticket {
            tracker: Tracker::GithubIssues,
            id: id.clone(),
        };
        if let Some(messages) = taint.issue_nodes.get(&(repo_idx, issue_idx)) {
            for message in messages {
                partial_errors.push(make_partial_error(
                    scope.clone(),
                    GRAPHQL_PARTIAL_CODE,
                    message,
                )?);
            }
            continue;
        }
        match parse_issue(repository, id, issue_val) {
            Ok(ticket) => out.push(ticket),
            Err(failure) => {
                partial_errors.push(make_partial_error(scope, failure.code, &failure.message)?);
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

fn parse_issue(
    repository: &RepositoryId,
    id: ExternalId,
    node_val: Value,
) -> Result<Ticket, EntityFailure> {
    let mut scheduling = crate::metadata::github_metadata(&node_val);
    let raw: RawIssue = serde_json::from_value(node_val).map_err(|err| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("malformed issue node: {err}"),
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
        scheduling.complete = false;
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
