use std::{process::Command, time::Duration};

use agent_supervisor_domain::{
    CommitSha, Forge, PullRequestNumber, PullRequestState, RepositoryId, TicketState, Tracker,
};
use agent_supervisor_process::command::{RunnerError, execute_command};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Result;

const LINEAR_ISSUE_QUERY: &str = "query SupervisorLinearTabCloseIssue($id: String!) { issue(id: $id) { identifier state { type name } creator { id } assignee { id } labels(first: 20) { nodes { name } } } }";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabClosePullRequest {
    pub number: PullRequestNumber,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_ref_name: String,
    pub head_ref_oid: CommitSha,
    pub author: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabCloseTicket {
    pub state: TicketState,
    pub assignees: Vec<String>,
    pub author: Option<String>,
    pub labels: Vec<String>,
}

pub trait TabCloseForgePort {
    /// Lists pull requests for `branch` in `repository` on `forge`.
    ///
    /// # Errors
    /// Returns a machine-readable reason if lookup fails or returns malformed data.
    fn list_pull_requests_for_branch(
        &self,
        forge: Forge,
        repository: &RepositoryId,
        branch: &str,
    ) -> Result<Vec<TabClosePullRequest>>;

    /// Views a pull request by number in `repository` on `forge`.
    ///
    /// # Errors
    /// Returns a machine-readable reason if lookup fails or returns malformed data.
    fn view_pull_request(
        &self,
        forge: Forge,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<TabClosePullRequest>;

    /// Views a ticket's current state, ownership, and labels on `tracker`.
    ///
    /// # Errors
    /// Returns a machine-readable reason if lookup fails or returns malformed data.
    fn view_ticket(
        &self,
        tracker: Tracker,
        repository: Option<&RepositoryId>,
        work_id: &str,
    ) -> Result<TabCloseTicket>;
}

#[derive(Debug, Clone)]
pub struct SystemTabCloseForgeAdapter {
    pub timeout: Duration,
    pub bkt_context: Option<String>,
    pub linear_workspace: Option<String>,
}

impl SystemTabCloseForgeAdapter {
    fn run_command(&self, program: &str, args: &[&str]) -> Result<String> {
        let output =
            execute_command(Command::new(program).args(args), self.timeout).map_err(|error| {
                match error {
                    RunnerError::TimedOut { .. } => "command_timeout",
                    RunnerError::OutputTooLarge { .. } => "command_output_too_large",
                    RunnerError::InvalidUtf8 => "command_invalid_utf8",
                    RunnerError::SpawnFailed(_) | RunnerError::Io(_) => "command_unavailable",
                }
                .to_owned()
            })?;
        if output.exit_code != Some(0) || !output.stderr.is_empty() {
            return Err("command_failed".to_owned());
        }
        Ok(output.stdout)
    }

    fn bkt_get(&self, path: &str) -> Result<Value> {
        let mut args = vec!["api", path, "--method", "GET"];
        if let Some(context) = self.bkt_context.as_deref() {
            args.push("--context");
            args.push(context);
        }
        let stdout = self.run_command("bkt", &args)?;
        serde_json::from_str(&stdout).map_err(|_| "invalid_pull_request".to_owned())
    }

    fn resolve_bitbucket_sha(&self, repository: &RepositoryId, raw: &str) -> Result<CommitSha> {
        if let Ok(sha) = CommitSha::parse(raw) {
            return Ok(sha);
        }
        if !is_abbreviated_sha(raw) {
            return Err("invalid_pull_request".to_owned());
        }
        let commit = self.bkt_get(&format!("/repositories/{repository}/commit/{raw}"))?;
        let full = commit
            .get("hash")
            .and_then(Value::as_str)
            .ok_or_else(|| "invalid_pull_request".to_owned())?;
        let sha = CommitSha::parse(full).map_err(|_| "invalid_pull_request".to_owned())?;
        if !sha.as_str().starts_with(raw) {
            return Err("invalid_pull_request".to_owned());
        }
        Ok(sha)
    }

    fn parse_bitbucket_pr(
        &self,
        repository: &RepositoryId,
        value: &Value,
    ) -> Result<TabClosePullRequest> {
        if let Some(full_name) = value
            .pointer("/destination/repository/full_name")
            .and_then(Value::as_str)
            && !full_name.eq_ignore_ascii_case(repository.as_str())
        {
            return Err("repository_mismatch".to_owned());
        }
        let number = value
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|n| PullRequestNumber::new(n).ok())
            .ok_or_else(|| "invalid_pull_request".to_owned())?;
        let state = match value.get("state").and_then(Value::as_str) {
            Some("OPEN") => PullRequestState::Open,
            Some("MERGED") => PullRequestState::Merged,
            Some("DECLINED" | "SUPERSEDED") => PullRequestState::Closed,
            _ => return Err("invalid_pull_request".to_owned()),
        };
        let is_draft = value.get("draft").and_then(Value::as_bool).unwrap_or(false);
        let head_ref_name = value
            .pointer("/source/branch/name")
            .and_then(Value::as_str)
            .ok_or_else(|| "invalid_pull_request".to_owned())?
            .to_owned();
        let raw_hash = value
            .pointer("/source/commit/hash")
            .and_then(Value::as_str)
            .ok_or_else(|| "invalid_pull_request".to_owned())?;
        let head_ref_oid = self.resolve_bitbucket_sha(repository, raw_hash)?;
        let author = value
            .pointer("/author/uuid")
            .or_else(|| value.pointer("/author/nickname"))
            .or_else(|| value.pointer("/author/account_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(TabClosePullRequest {
            number,
            state,
            is_draft,
            head_ref_name,
            head_ref_oid,
            author,
        })
    }
}

impl TabCloseForgePort for SystemTabCloseForgeAdapter {
    fn list_pull_requests_for_branch(
        &self,
        forge: Forge,
        repository: &RepositoryId,
        branch: &str,
    ) -> Result<Vec<TabClosePullRequest>> {
        if branch.is_empty() || branch.starts_with('-') {
            return Err("invalid_branch".to_owned());
        }
        match forge {
            Forge::Github => {
                let stdout = self.run_command(
                    "gh",
                    &[
                        "pr",
                        "list",
                        "--repo",
                        repository.as_str(),
                        "--state",
                        "all",
                        "--head",
                        branch,
                        "--json",
                        "number,state,isDraft,headRefName,headRefOid,author",
                    ],
                )?;
                let raw: Vec<GithubPr> =
                    serde_json::from_str(&stdout).map_err(|_| "invalid_pull_request".to_owned())?;
                raw.into_iter().map(GithubPr::into_domain).collect()
            }
            Forge::Bitbucket => {
                let value = self.bkt_get(&format!(
                    "/repositories/{repository}/pullrequests?state=OPEN&state=MERGED&pagelen=50"
                ))?;
                let values = value
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "invalid_pull_request".to_owned())?;
                let mut results = Vec::new();
                for entry in values {
                    if entry.pointer("/source/branch/name").and_then(Value::as_str) == Some(branch)
                    {
                        results.push(self.parse_bitbucket_pr(repository, entry)?);
                    }
                }
                Ok(results)
            }
            Forge::Gitlab => Err("unsupported_forge".to_owned()),
        }
    }

    fn view_pull_request(
        &self,
        forge: Forge,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<TabClosePullRequest> {
        match forge {
            Forge::Github => {
                let number = number.to_string();
                let stdout = self.run_command(
                    "gh",
                    &[
                        "pr",
                        "view",
                        &number,
                        "--repo",
                        repository.as_str(),
                        "--json",
                        "number,state,isDraft,headRefName,headRefOid,author",
                    ],
                )?;
                let raw: GithubPr =
                    serde_json::from_str(&stdout).map_err(|_| "invalid_pull_request".to_owned())?;
                raw.into_domain()
            }
            Forge::Bitbucket => {
                let value =
                    self.bkt_get(&format!("/repositories/{repository}/pullrequests/{number}"))?;
                self.parse_bitbucket_pr(repository, &value)
            }
            Forge::Gitlab => Err("unsupported_forge".to_owned()),
        }
    }

    fn view_ticket(
        &self,
        tracker: Tracker,
        repository: Option<&RepositoryId>,
        work_id: &str,
    ) -> Result<TabCloseTicket> {
        match tracker {
            Tracker::GithubIssues => {
                let repo = repository.ok_or_else(|| "missing_repository".to_owned())?;
                let number = work_id
                    .rsplit_once('#')
                    .map(|(_, num)| num)
                    .filter(|num| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| "invalid_ticket".to_owned())?;
                let stdout = self.run_command(
                    "gh",
                    &[
                        "issue",
                        "view",
                        number,
                        "--repo",
                        repo.as_str(),
                        "--json",
                        "state,assignees,author,labels",
                    ],
                )?;
                let raw: GithubIssue =
                    serde_json::from_str(&stdout).map_err(|_| "invalid_ticket".to_owned())?;
                raw.into_domain()
            }
            Tracker::Linear => {
                let trimmed = work_id.trim();
                if trimmed.is_empty() || trimmed.starts_with('-') {
                    return Err("invalid_ticket".to_owned());
                }
                let vars = json!({ "id": trimmed }).to_string();
                let mut args = vec![
                    "api",
                    LINEAR_ISSUE_QUERY,
                    "--variables-json",
                    &vars,
                    "--no-input",
                ];
                if let Some(workspace) = self.linear_workspace.as_deref() {
                    args.push("--workspace");
                    args.push(workspace);
                }
                let stdout = self.run_command("linear", &args)?;
                parse_linear_issue(&stdout)
            }
            Tracker::GitlabIssues => Err("unsupported_tracker".to_owned()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GithubPr {
    number: PullRequestNumber,
    state: String,
    #[serde(default)]
    is_draft: bool,
    head_ref_name: String,
    head_ref_oid: CommitSha,
    author: Option<GithubActor>,
}

#[derive(Deserialize)]
struct GithubActor {
    login: String,
}

#[derive(Deserialize)]
struct GithubLabel {
    name: String,
}

#[derive(Deserialize)]
struct GithubIssue {
    state: String,
    #[serde(default)]
    assignees: Vec<GithubActor>,
    author: Option<GithubActor>,
    #[serde(default)]
    labels: Vec<GithubLabel>,
}

impl GithubPr {
    fn into_domain(self) -> Result<TabClosePullRequest> {
        let state = match self.state.as_str() {
            "OPEN" => PullRequestState::Open,
            "MERGED" => PullRequestState::Merged,
            "CLOSED" => PullRequestState::Closed,
            _ => return Err("invalid_pull_request".to_owned()),
        };
        Ok(TabClosePullRequest {
            number: self.number,
            state,
            is_draft: self.is_draft,
            head_ref_name: self.head_ref_name,
            head_ref_oid: self.head_ref_oid,
            author: self.author.map(|actor| actor.login),
        })
    }
}

impl GithubIssue {
    fn into_domain(self) -> Result<TabCloseTicket> {
        let state = match self.state.as_str() {
            "OPEN" => "open",
            "CLOSED" => "closed",
            _ => return Err("invalid_ticket".to_owned()),
        };
        Ok(TabCloseTicket {
            state: TicketState::parse(state).map_err(|_| "invalid_ticket".to_owned())?,
            assignees: self.assignees.into_iter().map(|a| a.login).collect(),
            author: self.author.map(|a| a.login),
            labels: self.labels.into_iter().map(|l| l.name).collect(),
        })
    }
}

fn parse_linear_issue(raw: &str) -> Result<TabCloseTicket> {
    let value: Value = serde_json::from_str(raw).map_err(|_| "invalid_ticket".to_owned())?;
    if value
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err("command_failed".to_owned());
    }
    let issue = value
        .pointer("/data/issue")
        .filter(|entry| entry.is_object())
        .ok_or_else(|| "invalid_ticket".to_owned())?;
    let state_type = issue
        .pointer("/state/type")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_ticket".to_owned())?;
    let state_name = issue.pointer("/state/name").and_then(Value::as_str);
    let normalized = match state_type {
        "triage" => "triage",
        "backlog" => "backlog",
        "unstarted" => "todo",
        "started" if state_name.is_some_and(|name| name.eq_ignore_ascii_case("In Review")) => {
            "in_review"
        }
        "started" => "in_progress",
        "completed" => "done",
        "canceled" | "duplicate" => "canceled",
        _ => return Err("invalid_ticket".to_owned()),
    };
    let assignees = issue
        .pointer("/assignee/id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .into_iter()
        .collect();
    let author = issue
        .pointer("/creator/id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let labels = issue
        .pointer("/labels/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|node| node.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    Ok(TabCloseTicket {
        state: TicketState::parse(normalized).map_err(|_| "invalid_ticket".to_owned())?,
        assignees,
        author,
        labels,
    })
}

fn is_abbreviated_sha(raw: &str) -> bool {
    (7..40).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
