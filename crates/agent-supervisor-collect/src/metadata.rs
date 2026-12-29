mod github;

use agent_supervisor_domain::{Priority, SchedulingMetadata, Timestamp};
use serde_json::Value;

pub use github::github_metadata;

fn nodes<'a>(value: &'a Value, field: &str) -> Option<&'a Vec<Value>> {
    let connection = value.get(field)?;
    if connection.pointer("/pageInfo/hasNextPage")?.as_bool()? {
        return None;
    }
    connection.get("nodes")?.as_array()
}

fn names(value: &Value, field: &str, name: &str) -> Option<Vec<String>> {
    nodes(value, field)?
        .iter()
        .map(|node| node.get(name)?.as_str().map(str::to_owned))
        .collect()
}

fn linear(value: &Value) -> Option<SchedulingMetadata> {
    let labels = names(value, "labels", "name")?;
    let native = match value.get("priority")?.as_u64()? {
        0 => None,
        1 => Some(Priority::P0),
        2 => Some(Priority::P1),
        3 => Some(Priority::P2),
        4 => Some(Priority::P3),
        _ => return None,
    };
    let assignee = value.get("assignee")?;
    let assignees = if assignee.is_null() {
        Vec::new()
    } else {
        vec![assignee.get("id")?.as_str()?.to_owned()]
    };
    Some(SchedulingMetadata {
        author: value
            .get("creator")?
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        assignees,
        labels: labels.clone(),
        created_at: Some(Timestamp::parse(value.get("createdAt")?.as_str()?).ok()?),
        priority: Priority::resolve(native, &labels),
        dependencies: Vec::new(),
        linked_pull_requests: Vec::new(),
        unresolved_pull_requests: Vec::new(),
        forge_pull_request: None,
        legacy_structure: (),
        complete: true,
    })
}

#[must_use]
pub fn linear_metadata(value: &Value) -> SchedulingMetadata {
    linear(value).unwrap_or_default()
}
