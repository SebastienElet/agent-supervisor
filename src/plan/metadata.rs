use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::Timestamp;

use super::Priority;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyResolution {
    Open,
    Completed,
    NotPlanned,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    pub key: String,
    pub resolution: DependencyResolution,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SchedulingMetadata {
    pub author: Option<String>,
    pub assignees: Vec<String>,
    pub labels: Vec<String>,
    pub created_at: Option<Timestamp>,
    pub priority: Priority,
    pub dependencies: Vec<Dependency>,
    pub linked_pull_requests: Vec<String>,
    pub structured: bool,
    pub complete: bool,
}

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

fn structured(body: &str) -> bool {
    let mut section = "";
    let mut goal = false;
    let mut validation = false;
    for line in body.lines().map(str::trim) {
        if line.starts_with('#') {
            section = line.trim_start_matches('#').trim().trim_end_matches(':');
        } else if !line.is_empty() && !line.starts_with("<!--") {
            match section.to_ascii_lowercase().as_str() {
                "goal" | "objective" | "expected behavior" | "expected behaviour" => goal = true,
                "acceptance criteria" | "validation" | "test plan" => validation = true,
                _ => {}
            }
        }
    }
    goal && validation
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
            let resolution = match (
                dep.get("state")?.as_str()?,
                dep.get("stateReason").and_then(Value::as_str),
            ) {
                ("OPEN", _) => DependencyResolution::Open,
                ("CLOSED", Some("COMPLETED")) => DependencyResolution::Completed,
                ("CLOSED", Some("NOT_PLANNED")) => DependencyResolution::NotPlanned,
                _ => DependencyResolution::Unknown,
            };
            Some(Dependency {
                key: format!("{repository}#{number}"),
                resolution,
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
            .filter(|pr| pr.get("state").and_then(Value::as_str) == Some("OPEN"))
            .filter_map(|pr| {
                Some(format!(
                    "github:{}#{}",
                    pr.pointer("/repository/nameWithOwner")?.as_str()?,
                    pr.get("number")?.as_u64()?
                ))
            })
            .collect(),
        structured: structured(value.get("body")?.as_str().unwrap_or_default()),
        labels,
        complete: true,
    })
}

#[must_use]
pub fn github_metadata(value: &Value) -> SchedulingMetadata {
    github(value).unwrap_or_default()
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
        structured: structured(value.get("description")?.as_str().unwrap_or_default()),
        complete: true,
    })
}

#[must_use]
pub fn linear_metadata(value: &Value) -> SchedulingMetadata {
    linear(value).unwrap_or_default()
}
