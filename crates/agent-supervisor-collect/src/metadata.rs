use agent_supervisor_domain::{
    Dependency, DependencyResolution, Priority, SchedulingMetadata, Timestamp,
};
use serde_json::Value;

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

fn github_native_priority(value: &Value) -> Result<Option<Priority>, ()> {
    let mut priorities = Vec::new();
    for item in nodes(value, "projectItems").ok_or(())? {
        let field = item.get("fieldValueByName").ok_or(())?;
        if !field.is_null() {
            priorities.push(
                Priority::from_name(field.get("name").and_then(Value::as_str).ok_or(())?)
                    .ok_or(())?,
            );
        }
    }
    for field in nodes(value, "issueFieldValues").ok_or(())? {
        if field.pointer("/field/name").and_then(Value::as_str) == Some("Priority") {
            priorities.push(
                Priority::from_name(field.get("name").and_then(Value::as_str).ok_or(())?)
                    .ok_or(())?,
            );
        }
    }
    let first = priorities.first().copied();
    if priorities.iter().any(|priority| Some(*priority) != first) {
        return Err(());
    }
    Ok(first)
}

fn github(value: &Value) -> Option<SchedulingMetadata> {
    let labels = names(value, "labels", "name")?;
    let native = github_native_priority(value).ok()?;
    let dependencies = nodes(value, "blockedBy")?
        .iter()
        .map(|dep| {
            let repository = dep.pointer("/repository/nameWithOwner")?.as_str()?;
            let number = dep.get("number")?.as_u64().filter(|number| *number > 0)?;
            let (resolution, forge_lookup) = match (
                dep.get("state")?.as_str()?,
                dep.get("stateReason").and_then(Value::as_str),
            ) {
                ("OPEN", _) => github_open_dependency_resolution(dep),
                ("CLOSED", Some("COMPLETED")) => (DependencyResolution::Completed, false),
                ("CLOSED", Some("NOT_PLANNED")) => (DependencyResolution::NotPlanned, false),
                _ => (DependencyResolution::Unknown, false),
            };
            Some(Dependency {
                key: format!("{repository}#{number}"),
                resolution,
                forge_lookup,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(SchedulingMetadata {
        author: value
            .get("author")?
            .get("login")
            .and_then(Value::as_str)
            .map(str::to_owned),
        assignees: names(value, "assignees", "login")?,
        created_at: Some(Timestamp::parse(value.get("createdAt")?.as_str()?).ok()?),
        priority: Priority::resolve(native, &labels),
        dependencies,
        linked_pull_requests: value
            .get("closedByPullRequestsReferences")
            .and_then(|_| nodes(value, "closedByPullRequestsReferences"))
            .into_iter()
            .flatten()
            .filter(|pr| {
                matches!(
                    pr.get("state").and_then(Value::as_str),
                    Some("OPEN" | "MERGED")
                )
            })
            .filter_map(|pr| {
                Some(format!(
                    "github:{}#{}",
                    pr.pointer("/repository/nameWithOwner")?.as_str()?,
                    pr.get("number")?.as_u64()?
                ))
            })
            .collect(),
        unresolved_pull_requests: Vec::new(),
        forge_pull_request: None,
        legacy_structure: (),
        labels,
        complete: true,
    })
}

#[must_use]
pub fn github_metadata(value: &Value) -> SchedulingMetadata {
    github(value).unwrap_or_default()
}

fn github_open_dependency_resolution(dep: &Value) -> (DependencyResolution, bool) {
    let Some(refs_val) = dep.get("closedByPullRequestsReferences") else {
        return (DependencyResolution::Open, true);
    };
    if refs_val.is_null() {
        return (DependencyResolution::Unknown, false);
    }
    let Some(refs) = nodes(dep, "closedByPullRequestsReferences") else {
        return (DependencyResolution::Unknown, false);
    };
    let default_branch = dep
        .pointer("/repository/defaultBranchRef/name")
        .and_then(Value::as_str);
    let mut has_open = false;
    let mut has_merged = false;
    for pr in refs {
        match pr.get("state").and_then(Value::as_str) {
            Some("OPEN") => has_open = true,
            Some("MERGED") => {
                let merged_into_integration = default_branch.is_none_or(|default| {
                    pr.get("baseRefName")
                        .and_then(Value::as_str)
                        .is_none_or(|base| base == default)
                });
                if merged_into_integration {
                    has_merged = true;
                }
            }
            Some("CLOSED") => {}
            _ => return (DependencyResolution::Unknown, false),
        }
    }
    if has_merged && !has_open {
        (DependencyResolution::Completed, false)
    } else {
        (DependencyResolution::Open, !has_open)
    }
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
