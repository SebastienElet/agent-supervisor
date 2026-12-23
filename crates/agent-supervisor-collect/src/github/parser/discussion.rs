use super::{
    EntityFailure, GRAPHQL_PARTIAL_CODE, GRAPHQL_TRUNCATED_CODE, RawComment, RawConnection,
    RawReview, RawReviewThread, parse_actor,
};
use agent_supervisor_domain::{
    Comment, CommentThread, ExternalId, Review, ReviewDecision, ThreadStatus, Timestamp,
};
use serde_json::Value;

pub(super) fn parse_reviews(conn: Option<RawConnection>) -> Result<Vec<Review>, EntityFailure> {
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

pub(super) fn parse_comments(
    conn: Option<RawConnection>,
    label: &str,
) -> Result<Vec<Comment>, EntityFailure> {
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

pub(super) fn parse_review_threads(
    conn: Option<RawConnection>,
) -> Result<Vec<CommentThread>, EntityFailure> {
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

pub(super) fn unwrap_optional_connection(
    conn: Option<RawConnection>,
    label: &str,
) -> Result<Vec<Value>, EntityFailure> {
    let conn = conn.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("missing `{label}` connection"),
    })?;
    unwrap_connection(conn, label)
}

pub(super) fn unwrap_connection(
    conn: RawConnection,
    label: &str,
) -> Result<Vec<Value>, EntityFailure> {
    if conn.page_info.as_ref().is_none_or(|p| p.has_next_page) {
        return Err(EntityFailure {
            code: GRAPHQL_TRUNCATED_CODE,
            message: format!("`{label}` connection incomplete (missing or nonterminal pageInfo)"),
        });
    }
    conn.nodes.ok_or_else(|| EntityFailure {
        code: GRAPHQL_PARTIAL_CODE,
        message: format!("missing `{label}.nodes`"),
    })
}
