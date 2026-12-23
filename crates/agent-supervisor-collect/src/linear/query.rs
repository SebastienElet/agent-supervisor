use serde::Serialize;
use serde_json::{Value, json};

use super::LinearError;

pub const QUERY: &str = "query SupervisorLinear($filter: IssueFilter!) {\n  issues(first: 20, filter: $filter, orderBy: updatedAt) {\n    nodes {\n      id identifier title updatedAt createdAt description priority creator { id } assignee { id } state { type }\n      labels(first: 20) { nodes { name } pageInfo { hasNextPage } }\n      comments(first: 100) {\n        nodes { id user { id } createdAt updatedAt }\n        pageInfo { hasNextPage }\n      }\n    }\n    pageInfo { hasNextPage }\n  }\n}";

#[derive(Debug, Clone)]
pub struct LinearConfig {
    team: String,
    workspace: Option<String>,
    assignee_id: Option<agent_supervisor_domain::ExternalId>,
}

impl LinearConfig {
    /// Targets one team without resolving names through additional API requests.
    ///
    /// # Errors
    /// Returns [`LinearError`] when the team key is empty or malformed.
    pub fn new(team: String) -> Result<Self, LinearError> {
        if team.is_empty()
            || team.len() > 64
            || !team
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(LinearError("Linear team must be a nonempty key of at most 64 ASCII letters, digits, hyphens or underscores".to_owned()));
        }
        Ok(Self {
            team,
            workspace: None,
            assignee_id: None,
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

    #[must_use]
    pub fn request(&self) -> LinearRequest {
        let mut filter =
            serde_json::Map::from_iter([("team".to_owned(), json!({"key": {"eq": self.team}}))]);
        if let Some(assignee) = &self.assignee_id {
            filter.insert(
                "assignee".to_owned(),
                json!({"id": {"eq": assignee.as_str()}}),
            );
        }
        LinearRequest {
            query: QUERY.to_owned(),
            variables: json!({"filter": filter}),
            workspace: self.workspace.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinearRequest {
    pub query: String,
    pub variables: Value,
    #[serde(skip)]
    pub workspace: Option<String>,
}
