use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_process::command::JsonCommandRunner;
use agent_supervisor_store::incidents::{Action, Intent, Receipt};
use serde_json::Value;

use crate::Result;

pub trait IssueForge {
    /// # Errors
    /// Refuses incomplete discovery; absence must be established before a retry.
    fn find_marker(
        &self,
        target: &RepositoryId,
        marker: &str,
        issue: Option<u64>,
    ) -> Result<Option<Receipt>>;

    /// # Errors
    /// Refuses incomplete or ambiguous fingerprint discovery.
    fn find_open(&self, target: &RepositoryId, fingerprint: &str) -> Result<Option<u64>>;

    /// # Errors
    /// Returns uncertain or rejected writes without retrying them.
    fn write(&self, intent: &Intent) -> Result<Receipt>;
}

pub struct GithubIssues<'a> {
    pub commands: &'a dyn JsonCommandRunner,
}

impl GithubIssues<'_> {
    /// # Errors
    /// Refuses unmerged, incomplete or mismatched pull request evidence.
    pub fn verify_merge(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<(Timestamp, String)> {
        if repository.as_str().split('/').count() != 2 {
            return Err("Invalid fix repository".into());
        }
        if number == 0 {
            return Err("Invalid fix PR number".into());
        }
        let pr = self.api(&[format!("repos/{repository}/pulls/{number}")])?;
        if pr.get("merged").and_then(Value::as_bool) != Some(true)
            || pr.get("number").and_then(Value::as_u64) != Some(number)
            || pr.pointer("/base/repo/full_name").and_then(Value::as_str)
                != Some(repository.as_str())
        {
            return Err("Fix pull request is not a verified merge in the incident target".into());
        }
        let merged_at =
            Timestamp::parse(text(&pr, "merged_at")?).map_err(|_| "Invalid merge timestamp")?;
        let commit = text(&pr, "merge_commit_sha")?;
        if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("Invalid merge commit".into());
        }
        Ok((merged_at, commit.into()))
    }

    fn api(&self, arguments: &[String]) -> Result<Value> {
        let mut args = vec!["api".into(), "--hostname".into(), "github.com".into()];
        args.extend_from_slice(arguments);
        self.commands
            .run("gh", &args)
            .map_err(|_| "Incident forge operation failed; reconcile before retrying".into())
    }

    fn list(&self, endpoint: &str) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        for page in 1..=100 {
            let separator = if endpoint.contains('?') { '&' } else { '?' };
            let result = self.api(&[format!("{endpoint}{separator}per_page=100&page={page}")])?;
            let values = result.as_array().ok_or("Incomplete issue discovery")?;
            all.extend(values.iter().cloned());
            if values.len() < 100 {
                return Ok(all);
            }
        }
        Err("Issue discovery limit exceeded; publication suspended".into())
    }

    fn issues(&self, target: &RepositoryId, state: &str) -> Result<Vec<Value>> {
        self.list(&format!(
            "repos/{target}/issues?state={state}&sort=created&direction=asc"
        ))
    }
}

fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing issue {field}"))
}

fn number(value: &Value) -> Result<u64> {
    value
        .get("number")
        .and_then(Value::as_u64)
        .filter(|number| *number > 0)
        .ok_or_else(|| "Missing issue number".into())
}

fn content(value: &Value) -> Result<&str> {
    match value.get("body") {
        Some(Value::Null) => Ok(""),
        Some(Value::String(body)) => Ok(body),
        _ => Err("Missing issue body".into()),
    }
}

fn receipt(value: &Value, issue: u64) -> Result<Receipt> {
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or("Missing issue revision ID")?;
    let updated = text(value, "updated_at")?;
    if updated.is_empty() {
        return Err("Missing issue revision timestamp".into());
    }
    Ok(Receipt {
        issue,
        revision: format!("{id}:{updated}"),
    })
}

fn unique<T>(values: Vec<T>) -> Result<Option<T>> {
    if values.len() > 1 {
        return Err("Multiple incident matches; arbitration required".into());
    }
    Ok(values.into_iter().next())
}

impl IssueForge for GithubIssues<'_> {
    fn find_marker(
        &self,
        target: &RepositoryId,
        marker: &str,
        issue: Option<u64>,
    ) -> Result<Option<Receipt>> {
        let mut matches = Vec::new();
        if let Some(issue) = issue {
            let original = self.api(&[format!("repos/{target}/issues/{issue}")])?;
            if number(&original)? != issue {
                return Err("Incident issue identity mismatch".into());
            }
            if content(&original)?.contains(marker) {
                matches.push(receipt(&original, issue)?);
            }
            for comment in self.list(&format!("repos/{target}/issues/{issue}/comments"))? {
                if content(&comment)?.contains(marker) {
                    matches.push(receipt(&comment, issue)?);
                }
            }
        } else {
            for issue in self.issues(target, "all")? {
                if issue.get("pull_request").is_none() && content(&issue)?.contains(marker) {
                    matches.push(receipt(&issue, number(&issue)?)?);
                }
            }
        }
        unique(matches)
    }

    fn find_open(&self, target: &RepositoryId, fingerprint: &str) -> Result<Option<u64>> {
        let marker = format!("<!-- supervisor-fingerprint:{fingerprint} -->");
        let mut matches = Vec::new();
        for issue in self.issues(target, "open")? {
            if issue.get("pull_request").is_none() && content(&issue)?.contains(&marker) {
                if text(&issue, "state")? != "open" {
                    return Err("Unexpected issue state".into());
                }
                matches.push(number(&issue)?);
            }
        }
        unique(matches)
    }

    fn write(&self, intent: &Intent) -> Result<Receipt> {
        let mut args = vec!["--method".into(), "POST".into()];
        match (intent.action, intent.issue) {
            (Action::Create, None) => {
                args.push(format!("repos/{}/issues", intent.target));
                args.extend([
                    "-f".into(),
                    "title=Blocked harness incident requiring regression test and human review"
                        .into(),
                ]);
            }
            (Action::Append, Some(issue)) => {
                args.push(format!("repos/{}/issues/{issue}/comments", intent.target));
            }
            (Action::Create, Some(_)) | (Action::Append, None) => {
                return Err("Invalid incident action".into());
            }
        }
        args.extend(["-f".into(), format!("body={}", intent.body)]);
        let result = self.api(&args)?;
        if content(&result)? != intent.body {
            return Err("Publication response differs; reconcile before retrying".into());
        }
        receipt(
            &result,
            match intent.issue {
                Some(issue) => issue,
                None => number(&result)?,
            },
        )
    }
}
