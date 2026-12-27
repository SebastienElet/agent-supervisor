use serde::Serialize;
use serde_json::{Value, json};

use super::LinearError;

/// Maximum issues requested per GraphQL page.
///
/// Kept at 25 because Linear enforces a 10,000 single-query complexity cap and nested
/// `labels(first: 20)` plus `comments(first: 100)` evaluate to ~270 points per issue.
pub const ISSUE_PAGE_SIZE: usize = 25;

/// Maximum number of cursor-paginated issue pages fetched in a single pass (up to 500 active issues).
pub const MAX_ISSUE_PAGES: usize = 20;

pub const QUERY: &str = "query SupervisorLinear($filter: IssueFilter!, $after: String) {\n  issues(first: 25, after: $after, filter: $filter, orderBy: updatedAt) {\n    nodes {\n      id identifier title updatedAt createdAt description priority creator { id } assignee { id } state { type name }\n      labels(first: 20) { nodes { name } pageInfo { hasNextPage } }\n      comments(first: 100) {\n        nodes { id user { id } createdAt updatedAt }\n        pageInfo { hasNextPage }\n      }\n    }\n    pageInfo { hasNextPage endCursor }\n  }\n}";

#[derive(Debug, Clone)]
pub struct LinearConfig {
    teams: Vec<String>,
    discover: bool,
    exclude_tickets: Vec<String>,
    exclude_labels: Vec<String>,
    workspace: Option<String>,
    assignee_id: Option<agent_supervisor_domain::ExternalId>,
}

impl LinearConfig {
    /// Targets one team without resolving names through additional API requests.
    ///
    /// # Errors
    /// Returns [`LinearError`] when the team key is empty or malformed.
    pub fn new(team: String) -> Result<Self, LinearError> {
        validate_team(&team)?;
        Ok(Self {
            teams: vec![team],
            discover: false,
            exclude_tickets: Vec::new(),
            exclude_labels: Vec::new(),
            workspace: None,
            assignee_id: None,
        })
    }

    /// Discovers the assignee’s issues across the given teams, or every team if empty.
    ///
    /// # Errors
    /// Returns an error when a team key or assignee ID is malformed.
    pub fn discovery(teams: Vec<String>, assignee_id: String) -> Result<Self, LinearError> {
        for team in &teams {
            validate_team(team)?;
        }
        Ok(Self {
            teams,
            discover: true,
            exclude_tickets: Vec::new(),
            exclude_labels: Vec::new(),
            workspace: None,
            assignee_id: Some(agent_supervisor_domain::ExternalId::parse(assignee_id)?),
        })
    }

    #[must_use]
    pub fn with_exclusions(mut self, tickets: Vec<String>, labels: Vec<String>) -> Self {
        self.exclude_tickets = tickets;
        self.exclude_labels = labels;
        self
    }

    pub(super) const fn discovers(&self) -> bool {
        self.discover
    }

    pub(super) fn includes(&self, ticket: &agent_supervisor_domain::Ticket) -> bool {
        !self
            .exclude_tickets
            .iter()
            .any(|key| key.eq_ignore_ascii_case(ticket.key().as_str()))
            && !self.exclude_labels.iter().any(|excluded| {
                ticket
                    .scheduling()
                    .labels
                    .iter()
                    .any(|label| excluded.eq_ignore_ascii_case(label))
            })
            && (!self.discover
                || ticket.scheduling().assignees.iter().any(|id| {
                    self.assignee_id
                        .as_ref()
                        .is_some_and(|assigned| id == assigned.as_str())
                }))
    }

    pub(super) fn cleanup_issue_request(&self, identifier: &str) -> Option<LinearRequest> {
        let (team, _) = identifier.rsplit_once('-')?;
        if !self.teams.is_empty() && !self.teams.iter().any(|key| key.eq_ignore_ascii_case(team))
            || self
                .exclude_tickets
                .iter()
                .any(|key| key.eq_ignore_ascii_case(identifier))
        {
            return None;
        }
        Some(LinearRequest {
            query: "query SupervisorLinearCleanupIssue($id: String!) { issue(id: $id) { id identifier title updatedAt createdAt priority creator { id } assignee { id } state { type name } labels(first: 20) { nodes { name } pageInfo { hasNextPage } } comments(first: 100) { nodes { id user { id } createdAt updatedAt } pageInfo { hasNextPage } } } }".to_owned(),
            variables: json!({"id": identifier}),
            workspace: self.workspace.clone(),
        })
    }

    pub(super) fn includes_cleanup_issue(&self, ticket: &agent_supervisor_domain::Ticket) -> bool {
        self.includes(ticket)
            && self.assignee_id.as_ref().is_none_or(|assignee| {
                ticket
                    .scheduling()
                    .assignees
                    .iter()
                    .any(|id| id == assignee.as_str())
            })
    }

    /// Selects an existing CLI workspace credential without reading it.
    ///
    /// # Errors
    /// Returns [`LinearError`] for an empty or whitespace-containing workspace slug.
    pub fn with_workspace(mut self, workspace: String) -> Result<Self, LinearError> {
        if workspace.is_empty()
            || workspace.starts_with('-')
            || workspace.chars().any(char::is_whitespace)
        {
            return Err(LinearError("invalid Linear workspace slug".to_owned()));
        }
        self.workspace = Some(workspace);
        Ok(self)
    }

    /// Narrows the issue query to an assignee ID without a lookup request.
    ///
    /// # Errors
    /// Returns [`LinearError`] when the ID is malformed.
    pub fn with_assignee_id(mut self, id: String) -> Result<Self, LinearError> {
        self.assignee_id = Some(agent_supervisor_domain::ExternalId::parse(id)?);
        Ok(self)
    }

    pub(super) fn continuation(
        &self,
        connection: DiscoveryConnection,
        id: &agent_supervisor_domain::ExternalId,
        after: &str,
    ) -> LinearRequest {
        LinearRequest {
            query: connection.query().to_owned(),
            variables: json!({"id": id, "after": after}),
            workspace: self.workspace.clone(),
        }
    }

    #[must_use]
    pub fn request(&self) -> LinearRequest {
        self.request_page(None)
    }

    #[must_use]
    pub(super) fn request_page(&self, after: Option<&str>) -> LinearRequest {
        let states = if self.discover {
            json!({"in": ["backlog", "unstarted", "started"]})
        } else {
            json!({"nin": ["completed", "canceled"]})
        };
        let mut filter =
            serde_json::Map::from_iter([("state".to_owned(), json!({"type": states}))]);
        let team_filter = match self.teams.as_slice() {
            [] => None,
            [team] => Some(json!({ "eq": team })),
            teams => Some(json!({ "in": teams })),
        };
        if let Some(keys) = team_filter {
            filter.insert("team".to_owned(), json!({"key": keys}));
        }
        if let Some(assignee) = &self.assignee_id {
            filter.insert(
                "assignee".to_owned(),
                json!({"id": {"eq": assignee.as_str()}}),
            );
        }
        let mut variables =
            serde_json::Map::from_iter([("filter".to_owned(), Value::Object(filter))]);
        if let Some(cursor) = after {
            variables.insert("after".to_owned(), Value::String(cursor.to_owned()));
        }
        LinearRequest {
            query: if self.discover {
                QUERY.replace("      labels", DISCOVERY_FIELDS)
            } else {
                QUERY.to_owned()
            },
            variables: Value::Object(variables),
            workspace: self.workspace.clone(),
        }
    }
}

const DISCOVERY_FIELDS: &str = "      attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } }\n      inverseRelations(first: 5) { nodes { type issue { id identifier state { type } attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } } } } pageInfo { hasNextPage endCursor } }\n      labels";

#[derive(Clone, Copy)]
pub(super) enum DiscoveryConnection {
    Attachments,
    Relations,
}

impl DiscoveryConnection {
    pub(super) const fn field(self) -> &'static str {
        match self {
            Self::Attachments => "attachments",
            Self::Relations => "inverseRelations",
        }
    }

    pub(super) const fn query(self) -> &'static str {
        match self {
            Self::Attachments => {
                "query SupervisorLinearAttachments($id: String!, $after: String!) { issue(id: $id) { attachments(first: 25, after: $after) { nodes { url metadata } pageInfo { hasNextPage endCursor } } } }"
            }
            Self::Relations => {
                "query SupervisorLinearRelations($id: String!, $after: String!) { issue(id: $id) { inverseRelations(first: 25, after: $after) { nodes { type issue { id identifier state { type } attachments(first: 5) { nodes { url metadata } pageInfo { hasNextPage endCursor } } } } pageInfo { hasNextPage endCursor } } } }"
            }
        }
    }
}

fn validate_team(team: &str) -> Result<(), LinearError> {
    if team.is_empty()
        || team.len() > 64
        || !team
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(LinearError::new(
            "Linear team must be a nonempty key of at most 64 ASCII letters, digits, hyphens or underscores",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinearRequest {
    pub query: String,
    pub variables: Value,
    #[serde(skip)]
    pub workspace: Option<String>,
}
