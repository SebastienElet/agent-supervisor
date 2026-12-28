use serde::Deserialize;
use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, AdapterResult, Comment, CoordinatorId, Dependency, DependencyResolution, ErrorCode,
    ExternalId, NonEmptyText, PartialError, PartialErrorScope, PullRequestState, Ticket,
    TicketInput, TicketKey, TicketState, Timestamp, Tracker,
};

use super::{
    LinearError,
    discovery::{Attachment, Collection},
    query::DiscoveryConnection,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Connection<T> {
    pub(super) nodes: Vec<T>,
    pub(super) page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PageInfo {
    pub(super) has_next_page: bool,
    pub(super) end_cursor: Option<String>,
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
    attachments: Option<Connection<Attachment>>,
    inverse_relations: Option<Connection<Relation>>,
}

#[derive(Deserialize)]
struct WorkflowState {
    r#type: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Relation {
    r#type: String,
    issue: Prerequisite,
}

#[derive(Deserialize)]
struct Prerequisite {
    id: ExternalId,
    identifier: TicketKey,
    state: WorkflowState,
    attachments: Connection<Attachment>,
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

pub(super) fn graphql_error(raw: &Value) -> Result<Option<&'static str>, LinearError> {
    let Some(errors) = raw.get("errors") else {
        return Ok(None);
    };
    let errors = errors
        .as_array()
        .ok_or_else(|| LinearError::new("errors is not a list"))?;
    if errors.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        if errors.iter().any(|error| {
            error.pointer("/extensions/code").and_then(Value::as_str) == Some("RATELIMITED")
        }) {
            "rate_limit_low"
        } else {
            "graphql_partial"
        },
    ))
}

pub(super) fn parse_page(
    raw: &Value,
    mut discovery: Option<&mut Collection<'_>>,
) -> Result<ParsedPage, LinearError> {
    if let Some(code) = graphql_error(raw)? {
        return Ok(ParsedPage::AdapterError {
            code,
            message: "Linear returned GraphQL errors; previous tickets must be retained".to_owned(),
        });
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
        match parse_issue(node, discovery.as_deref_mut()) {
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
    match parse_page(&serde_json::from_str(body)?, None)? {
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

pub(super) fn parse_issue(
    node: Value,
    discovery: Option<&mut Collection<'_>>,
) -> Result<Option<Ticket>, LinearError> {
    let mut scheduling = crate::metadata::linear_metadata(&node);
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
    apply_issue_links(
        &mut scheduling,
        &raw.id,
        raw.state.name.as_deref(),
        raw.attachments,
        raw.inverse_relations,
        discovery,
    )?;
    let has_open_pull_request = !scheduling.linked_pull_requests.is_empty();
    let state = match raw.state.r#type.as_str() {
        "triage" => "triage",
        "backlog" => "backlog",
        "unstarted" => "todo",
        "started"
            if raw
                .state
                .name
                .as_ref()
                .is_some_and(|name| name.eq_ignore_ascii_case("In Review")) =>
        {
            "in_review"
        }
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
        has_open_pull_request,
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

fn apply_issue_links(
    scheduling: &mut agent_supervisor_domain::SchedulingMetadata,
    id: &ExternalId,
    state_name: Option<&str>,
    attachments: Option<Connection<Attachment>>,
    inverse_relations: Option<Connection<Relation>>,
    discovery: Option<&mut Collection<'_>>,
) -> Result<(), LinearError> {
    if let Some(discovery) = discovery {
        if discovery.is_strict() && state_name.is_none_or(|name| name.trim().is_empty()) {
            return Err(LinearError::new("Linear workflow state name is missing"));
        }
        if discovery.is_strict() || attachments.is_some() {
            let requests = discovery.pull_requests(id, attachments)?;
            scheduling.unresolved_pull_requests = requests
                .iter()
                .filter(|(_, status)| status.is_none())
                .map(|(key, _)| key.clone())
                .collect();
            scheduling.linked_pull_requests = requests
                .into_iter()
                .filter(|(_, status)| *status == Some(PullRequestState::Open))
                .map(|(key, _)| key.to_string())
                .collect();
        }
        if discovery.is_strict() || inverse_relations.is_some() {
            scheduling.dependencies = dependencies(discovery, id, inverse_relations)?;
        }
    } else if let Some(relations) = inverse_relations {
        scheduling.dependencies = inline_dependencies(relations)?;
    }
    Ok(())
}

fn dependencies(
    discovery: &mut Collection<'_>,
    id: &ExternalId,
    relations: Option<Connection<Relation>>,
) -> Result<Vec<Dependency>, LinearError> {
    discovery
        .complete(id, DiscoveryConnection::Relations, relations)?
        .into_iter()
        .filter(|relation| relation.r#type.eq_ignore_ascii_case("blocks"))
        .map(|relation| {
            let issue = relation.issue;
            let mut forge_lookup = false;
            let resolution = match issue.state.r#type.as_str() {
                "completed" => DependencyResolution::Completed,
                "canceled" | "duplicate" => DependencyResolution::NotPlanned,
                "triage" | "backlog" | "unstarted" | "started" => {
                    let requests = discovery.pull_requests(&issue.id, Some(issue.attachments))?;
                    let has_open = requests
                        .iter()
                        .any(|(_, status)| *status == Some(PullRequestState::Open));
                    let merged = requests
                        .iter()
                        .any(|(_, status)| *status == Some(PullRequestState::Merged));
                    if requests.iter().any(|(_, status)| status.is_none()) {
                        DependencyResolution::Unknown
                    } else if merged && !has_open {
                        DependencyResolution::Completed
                    } else {
                        forge_lookup = !has_open;
                        DependencyResolution::Open
                    }
                }
                _ => DependencyResolution::Unknown,
            };
            Ok(Dependency {
                key: issue.identifier.to_string(),
                resolution,
                forge_lookup,
            })
        })
        .collect()
}

fn inline_dependencies(relations: Connection<Relation>) -> Result<Vec<Dependency>, LinearError> {
    if relations.page_info.has_next_page {
        return Err(LinearError::new(
            "Linear inverseRelations pagination is incomplete",
        ));
    }
    relations
        .nodes
        .into_iter()
        .filter(|relation| relation.r#type.eq_ignore_ascii_case("blocks"))
        .map(|relation| {
            let issue = relation.issue;
            let mut forge_lookup = false;
            let resolution = match issue.state.r#type.as_str() {
                "completed" => DependencyResolution::Completed,
                "canceled" | "duplicate" => DependencyResolution::NotPlanned,
                "triage" | "backlog" | "unstarted" | "started" => {
                    if issue.attachments.page_info.has_next_page {
                        return Err(LinearError::new(
                            "Linear attachments pagination is incomplete",
                        ));
                    }
                    let statuses: Vec<_> = issue
                        .attachments
                        .nodes
                        .iter()
                        .filter_map(Attachment::pull_request_inline_status)
                        .collect();
                    let has_open = statuses
                        .iter()
                        .any(|(_, status)| *status == Some(PullRequestState::Open));
                    let merged = statuses
                        .iter()
                        .any(|(_, status)| *status == Some(PullRequestState::Merged));
                    if statuses.iter().any(|(_, status)| status.is_none()) {
                        DependencyResolution::Unknown
                    } else if merged && !has_open {
                        DependencyResolution::Completed
                    } else {
                        forge_lookup = !has_open;
                        DependencyResolution::Open
                    }
                }
                _ => DependencyResolution::Unknown,
            };
            Ok(Dependency {
                key: issue.identifier.to_string(),
                resolution,
                forge_lookup,
            })
        })
        .collect()
}
