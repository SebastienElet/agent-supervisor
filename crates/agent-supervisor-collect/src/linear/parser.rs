use serde::Deserialize;
use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, AdapterResult, Comment, CoordinatorId, ErrorCode, ExternalId, NonEmptyText,
    PartialError, PartialErrorScope, Ticket, TicketInput, TicketKey, TicketState, Timestamp,
    Tracker,
};

use super::LinearError;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Issue {
    id: ExternalId,
    identifier: TicketKey,
    title: NonEmptyText,
    state: WorkflowState,
    updated_at: Timestamp,
    labels: Connection<Label>,
    comments: Connection<RawComment>,
}

#[derive(Deserialize)]
struct WorkflowState {
    r#type: String,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawComment {
    id: ExternalId,
    user: User,
    created_at: Timestamp,
    updated_at: Timestamp,
}

#[derive(Deserialize)]
struct User {
    id: ActorId,
}

pub(super) fn partial(
    scope: PartialErrorScope,
    code: &str,
    message: &str,
) -> Result<PartialError, LinearError> {
    Ok(PartialError::new(
        scope,
        Some(ErrorCode::parse(code)?),
        NonEmptyText::parse(message)?,
    ))
}

pub(super) enum ParsedPage {
    AdapterError {
        code: &'static str,
        message: String,
    },
    Issues {
        node_ids: Vec<ExternalId>,
        tickets: Vec<Ticket>,
        ticket_errors: Vec<PartialError>,
        has_next_page: bool,
        end_cursor: Option<String>,
    },
}

pub(super) fn parse_page(body: &str) -> Result<ParsedPage, LinearError> {
    let raw: Value = serde_json::from_str(body)?;
    if let Some(errors) = raw.get("errors") {
        let errors = errors
            .as_array()
            .ok_or_else(|| LinearError("errors is not a list".to_owned()))?;
        if !errors.is_empty() {
            let rate_limited = errors.iter().any(|error| {
                error.pointer("/extensions/code").and_then(Value::as_str) == Some("RATELIMITED")
            });
            return Ok(ParsedPage::AdapterError {
                code: if rate_limited {
                    "rate_limit_low"
                } else {
                    "graphql_partial"
                },
                message: "Linear returned GraphQL errors; previous tickets must be retained"
                    .to_owned(),
            });
        }
    }
    let issues: Connection<Value> = serde_json::from_value(
        raw.pointer("/data/issues")
            .cloned()
            .ok_or_else(|| LinearError("Linear response omitted data.issues".to_owned()))?,
    )?;
    let mut node_ids = Vec::new();
    let mut tickets = Vec::new();
    let mut ticket_errors = Vec::new();
    for node in issues.nodes {
        let id = node
            .get("id")
            .cloned()
            .map(serde_json::from_value::<ExternalId>)
            .transpose()?;
        match parse_issue(node) {
            Ok(Some(ticket)) => {
                if let Some(id) = id {
                    node_ids.push(id);
                }
                tickets.push(ticket);
            }
            Ok(None) => {
                if let Some(id) = id {
                    node_ids.push(id);
                }
            }
            Err(error) => {
                let Some(id) = id else {
                    return Ok(ParsedPage::AdapterError {
                        code: "graphql_partial",
                        message: error.to_string(),
                    });
                };
                node_ids.push(id.clone());
                ticket_errors.push(partial(
                    PartialErrorScope::Ticket {
                        tracker: Tracker::Linear,
                        id,
                    },
                    "graphql_partial",
                    &error.to_string(),
                )?);
            }
        }
    }
    Ok(ParsedPage::Issues {
        node_ids,
        tickets,
        ticket_errors,
        has_next_page: issues.page_info.has_next_page,
        end_cursor: issues.page_info.end_cursor,
    })
}

/// Normalizes a recorded Linear GraphQL body, excluding tickets assigned to DOT.
///
/// # Errors
/// Returns [`LinearError`] for malformed JSON or invalid normalized state.
pub fn parse_response(body: &str, now: Timestamp) -> Result<AdapterResult, LinearError> {
    match parse_page(body)? {
        ParsedPage::AdapterError { code, message } => super::result(
            now,
            Vec::new(),
            vec![partial(PartialErrorScope::Adapter, code, &message)?],
        ),
        ParsedPage::Issues {
            has_next_page: true,
            ..
        } => super::result(
            now,
            Vec::new(),
            vec![partial(
                PartialErrorScope::Adapter,
                "graphql_truncated",
                "Linear issues are truncated; narrow the configured filter",
            )?],
        ),
        ParsedPage::Issues {
            tickets,
            ticket_errors,
            has_next_page: false,
            ..
        } => super::result(now, tickets, ticket_errors),
    }
}

fn parse_issue(node: Value) -> Result<Option<Ticket>, LinearError> {
    let scheduling = crate::metadata::linear_metadata(&node);
    let raw: Issue = serde_json::from_value(node)?;
    if raw.labels.page_info.has_next_page || raw.comments.page_info.has_next_page {
        return Err(LinearError(
            "Linear labels or comments are truncated".to_owned(),
        ));
    }
    let mut coordinator = None;
    for label in raw.labels.nodes {
        if let Some(value) = label.name.strip_prefix("coord:") {
            let value = CoordinatorId::parse(value)?;
            if coordinator
                .as_ref()
                .is_some_and(|existing| existing != &value)
            {
                return Err(LinearError(
                    "conflicting Linear coordinator labels".to_owned(),
                ));
            }
            coordinator = Some(value);
        }
    }
    if coordinator
        .as_ref()
        .is_some_and(|value| value.as_str().eq_ignore_ascii_case("DOT"))
    {
        return Ok(None);
    }
    let state = match raw.state.r#type.as_str() {
        "triage" => "triage",
        "backlog" => "backlog",
        "unstarted" => "todo",
        "started" => "in_progress",
        "completed" => "done",
        "canceled" | "duplicate" => "canceled",
        _ => {
            return Err(LinearError(format!(
                "unknown Linear workflow state type: {}",
                raw.state.r#type
            )));
        }
    };
    let comments = raw
        .comments
        .nodes
        .into_iter()
        .map(|comment| {
            let updated_at = if comment.updated_at.instant() < comment.created_at.instant() {
                comment.created_at.clone()
            } else {
                comment.updated_at
            };
            Comment::new(comment.id, comment.user.id, comment.created_at, updated_at)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(Ticket::new(TicketInput {
        scheduling,
        has_open_pull_request: false,
        tracker: Tracker::Linear,
        id: raw.id,
        key: raw.identifier,
        title: raw.title,
        state: TicketState::parse(state)?,
        updated_at: raw.updated_at,
        coordinator,
        comments,
    })?))
}
