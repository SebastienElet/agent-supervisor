mod native;

use agent_supervisor_planning::{Candidate, CandidateKind, Priority};
use agent_supervisor_process::command::JsonCommandRunner;

use crate::Result;

pub trait PriorityPort {
    /// # Errors
    /// Returns an error if GitHub priority metadata is incomplete or the write is unconfirmed.
    fn set_github_priority(&self, repo: &str, number: u64, priority: Priority) -> Result<String>;

    /// # Errors
    /// Returns an error if Linear priority update fails or read-back does not confirm the change.
    fn set_linear_priority(
        &self,
        issue_id: &str,
        workspace: Option<&str>,
        priority: Priority,
    ) -> Result<String>;
}

/// Validates and extracts a GitHub `(owner/repo, number)` target from a planned candidate.
///
/// # Errors
/// Returns an error for Linear candidates, mismatched repositories, or invalid issue numbers.
pub fn github_target(candidate: &Candidate) -> Result<(String, u64)> {
    if candidate.kind == CandidateKind::LinearIssue {
        return Err(
            "Priority requires a GitHub item; edit native Linear priority in the tracker"
                .to_owned(),
        );
    }
    let work = candidate
        .work_id
        .strip_prefix("pr:github:")
        .unwrap_or(&candidate.work_id);
    let (repo, number) = work
        .rsplit_once('#')
        .ok_or("Item has no GitHub issue identity")?;
    if candidate
        .repository
        .as_ref()
        .is_none_or(|repository| repository.as_str() != repo)
    {
        return Err("Priority repository identity mismatch".to_owned());
    }
    let number = number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or("Invalid issue number")?;
    Ok((repo.to_owned(), number))
}

pub struct CliPriorityAdapter<'a> {
    pub commands: &'a dyn JsonCommandRunner,
}

impl PriorityPort for CliPriorityAdapter<'_> {
    fn set_github_priority(&self, repo: &str, number: u64, priority: Priority) -> Result<String> {
        write_github(repo, number, priority, self.commands)
    }

    fn set_linear_priority(
        &self,
        issue_id: &str,
        workspace: Option<&str>,
        priority: Priority,
    ) -> Result<String> {
        write_linear(issue_id, workspace, priority, self.commands)
    }
}

fn write_linear(
    issue_id: &str,
    workspace: Option<&str>,
    priority: Priority,
    commands: &dyn JsonCommandRunner,
) -> Result<String> {
    let level = match priority {
        Priority::P0 => 1,
        Priority::P1 => 2,
        Priority::P2 => 3,
        Priority::P3 => 4,
    };
    let variables = serde_json::json!({"id": issue_id, "priority": level}).to_string();
    let mut arguments = vec![
        "api".into(),
        "mutation($id:String!,$priority:Int!){issueUpdate(id:$id,input:{priority:$priority}){success issue{identifier priority}}}".into(),
        "--variables-json".into(),
        variables,
        "--no-input".into(),
    ];
    if let Some(workspace) = workspace {
        arguments.extend(["--workspace".into(), workspace.to_owned()]);
    }
    let response = commands.run("linear", &arguments).map_err(|error| {
        format!("Linear priority write uncertain; refresh before retry: {error}")
    })?;
    if response.get("errors").is_some()
        || response
            .pointer("/data/issueUpdate/success")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        || response
            .pointer("/data/issueUpdate/issue/identifier")
            .and_then(serde_json::Value::as_str)
            != Some(issue_id)
        || response
            .pointer("/data/issueUpdate/issue/priority")
            .and_then(serde_json::Value::as_i64)
            != Some(level)
    {
        return Err("Linear priority write unconfirmed; refresh before retry".to_owned());
    }
    Ok(format!(
        "Forge priority set to {priority:?}; refresh with f to replan"
    ))
}

fn write_github(
    repo: &str,
    number: u64,
    priority: Priority,
    commands: &dyn JsonCommandRunner,
) -> Result<String> {
    let (owner, name) = repo.split_once('/').ok_or("Invalid GitHub repository")?;
    let projects = r#"projectItems(first:100){nodes{id project{id} fieldValueByName(name:"Priority"){... on ProjectV2ItemFieldSingleSelectValue{name field{... on ProjectV2SingleSelectField{id options{id name}}}}}} pageInfo{hasNextPage}}"#;
    let fields = "issueFieldValues(first:100){nodes{... on IssueFieldSingleSelectValue {name field{... on IssueFieldSingleSelect{id name options{id name}}}}} pageInfo{hasNextPage}}";
    let query = [
        "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){issueOrPullRequest(number:$number){__typename ... on Issue {id ",
        projects,
        fields,
        "} ... on PullRequest {id ",
        projects,
        "}}}}",
    ]
    .concat();
    let native_response = commands.run(
        "gh",
        &[
            "api".into(),
            "graphql".into(),
            "-f".into(),
            format!("query={query}"),
            "-f".into(),
            format!("owner={owner}"),
            "-f".into(),
            format!("name={name}"),
            "-F".into(),
            format!("number={number}"),
        ],
    )?;
    if native_response.get("errors").is_some() {
        return Err("Priority metadata unavailable; no write performed".to_owned());
    }
    let item = native_response
        .pointer("/data/repository/issueOrPullRequest")
        .ok_or("Missing priority metadata")?;
    if item.is_null() {
        return Err("Missing GitHub item".to_owned());
    }
    let mut item = item.clone();
    if item.get("__typename").and_then(serde_json::Value::as_str) == Some("PullRequest") {
        item.as_object_mut()
            .ok_or("Invalid pull request metadata")?
            .insert(
                "issueFieldValues".into(),
                serde_json::json!({"nodes":[],"pageInfo":{"hasNextPage":false}}),
            );
    }
    for field in ["projectItems", "issueFieldValues"] {
        let connection = item
            .get(field)
            .ok_or("Incomplete priority metadata; no write performed")?;
        if connection
            .pointer("/pageInfo/hasNextPage")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
        {
            return Err("Incomplete priority metadata; no write performed".to_owned());
        }
        connection
            .get("nodes")
            .and_then(serde_json::Value::as_array)
            .ok_or("Missing priority fields")?;
    }
    if native::write(&item, priority, commands)? {
        verify_native(owner, name, number, &query, priority, commands)?;
        return Ok(format!(
            "Forge native priority set to {priority:?}; refresh with f to replan"
        ));
    }
    write_labels(repo, number, priority, commands)
}

fn verify_native(
    owner: &str,
    name: &str,
    number: u64,
    query: &str,
    priority: Priority,
    commands: &dyn JsonCommandRunner,
) -> Result<()> {
    let verified = commands
        .run(
            "gh",
            &[
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={query}"),
                "-f".into(),
                format!("owner={owner}"),
                "-f".into(),
                format!("name={name}"),
                "-F".into(),
                format!("number={number}"),
            ],
        )
        .map_err(|error| format!("Native Priority read-back failed: {error}"))?;
    if verified.get("errors").is_some() {
        return Err("Native Priority read-back incomplete".to_owned());
    }
    let verified = verified
        .pointer("/data/repository/issueOrPullRequest")
        .ok_or("Native Priority read-back missing")?;
    let values = verified
        .pointer("/projectItems/nodes")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.pointer("/fieldValueByName/name")
                .and_then(serde_json::Value::as_str)
        })
        .chain(
            verified
                .pointer("/issueFieldValues/nodes")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter(|value| {
                    value
                        .pointer("/field/name")
                        .and_then(serde_json::Value::as_str)
                        == Some("Priority")
                })
                .filter_map(|value| value.get("name").and_then(serde_json::Value::as_str)),
        )
        .collect::<Vec<_>>();
    if values.len() != 1
        || values
            .iter()
            .any(|name| Priority::from_name(name) != Some(priority))
    {
        return Err("Native Priority write unconfirmed; refresh before retry".to_owned());
    }

    Ok(())
}

fn write_labels(
    repo: &str,
    number: u64,
    priority: Priority,
    commands: &dyn JsonCommandRunner,
) -> Result<String> {
    let endpoint = format!("repos/{repo}/issues/{number}");
    let current = commands.run("gh", &["api".into(), endpoint.clone()])?;
    let labels = current
        .get("labels")
        .and_then(serde_json::Value::as_array)
        .ok_or("Missing issue labels; no write performed")?;
    let mut names = labels
        .iter()
        .map(|label| {
            label
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "Invalid label".to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    names.retain(|label| {
        !matches!(
            label.to_ascii_uppercase().as_str(),
            "P0" | "P1" | "P2" | "P3" | "URGENT"
        )
    });
    let name = format!("{priority:?}");
    names.push(name.clone());
    let mut arguments = vec!["api".into(), "--method".into(), "PATCH".into(), endpoint];
    for label in &names {
        arguments.extend(["-f".to_owned(), format!("labels[]={label}")]);
    }
    let response = commands.run("gh", &arguments).map_err(|error| {
        format!("Priority write failed or uncertain; refresh forge before retry: {error}")
    })?;
    let written = response
        .get("labels")
        .and_then(serde_json::Value::as_array)
        .ok_or("Priority write unconfirmed; refresh forge before retry")?;
    let actual = written
        .iter()
        .filter_map(|label| label.get("name").and_then(serde_json::Value::as_str))
        .filter(|label| {
            matches!(
                label.to_ascii_uppercase().as_str(),
                "P0" | "P1" | "P2" | "P3" | "URGENT"
            )
        })
        .collect::<Vec<_>>();
    if actual != [name.as_str()] {
        return Err("Priority write unconfirmed; refresh forge before retry".to_owned());
    }
    Ok(format!(
        "Forge priority set to {name}; refresh with f to replan"
    ))
}
