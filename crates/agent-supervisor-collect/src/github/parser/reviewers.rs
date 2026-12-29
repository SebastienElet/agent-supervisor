use agent_supervisor_domain::{ActorId, ReviewerAssignment};
use serde_json::Value;

use super::RawConnection;

pub(super) fn parse_requested_reviewers(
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
        let Some(assignment) = parse_reviewer_entry(typename, reviewer, &mut reviewers) else {
            return (None, None);
        };
        assignments.push(assignment);
    }
    (Some(reviewers), Some(assignments))
}

fn parse_reviewer_entry(
    typename: &str,
    reviewer: &Value,
    reviewers: &mut Vec<ActorId>,
) -> Option<ReviewerAssignment> {
    if typename == "User" {
        let login = reviewer
            .get("login")
            .and_then(Value::as_str)
            .and_then(|raw| ActorId::parse(raw).ok())?;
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
        return Some(ReviewerAssignment {
            aliases,
            login: Some(login),
        });
    }
    let alias_raw = match typename {
        "Team" => format!("team:{}", non_empty_field(reviewer, "slug")),
        "Bot" | "Mannequin" => format!(
            "{}:{}",
            typename.to_ascii_lowercase(),
            non_empty_field(reviewer, "login")
        ),
        other => format!("reviewer:{other}"),
    };
    let alias = ActorId::parse(alias_raw).ok()?;
    Some(ReviewerAssignment {
        aliases: vec![alias],
        login: None,
    })
}

fn non_empty_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("unknown")
}
