use agent_supervisor_config::Permission;
use agent_supervisor_domain::{CommitSha, RepositoryId};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use super::{Evaluation, ForgePort, Result, Snapshot, Target};

pub struct Github<'a> {
    pub commands: &'a dyn JsonCommandRunner,
}

impl Github<'_> {
    fn api(&self, arguments: &[String]) -> Result<Value> {
        let mut args = vec!["api".into(), "--hostname".into(), "github.com".into()];
        args.extend_from_slice(arguments);
        self.commands.run("gh", &args)
    }
}

const QUERY: &str = r"query($owner:String!,$name:String!,$number:Int!) {
 repository(owner:$owner,name:$name) {
  nameWithOwner viewerPermission
  pullRequest(number:$number) {
   headRefOid headRefName title body state isDraft mergeable mergeStateStatus reviewDecision viewerCanUpdate
   reviewRequests(first:100) { nodes { requestedReviewer { ... on User { databaseId } } } pageInfo { hasNextPage } }
   closingIssuesReferences(first:100) { nodes { body } pageInfo { hasNextPage } }
   commits(last:1) { nodes { commit { oid statusCheckRollup { state } } } }
  }
 }
}";

impl ForgePort for Github<'_> {
    fn snapshot(&self, target: &Target) -> Result<Snapshot> {
        let (owner, name) = target
            .repository
            .split_once('/')
            .ok_or("Invalid repository")?;
        RepositoryId::parse(&target.repository).map_err(|e| e.to_string())?;
        let user = self.api(&["user".into()])?;
        let bot = user
            .get("id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or("Missing authenticated account ID")?
            .to_string();
        let result = self.api(&[
            "graphql".into(),
            "-f".into(),
            format!("query={QUERY}"),
            "-f".into(),
            format!("owner={owner}"),
            "-f".into(),
            format!("name={name}"),
            "-F".into(),
            format!("number={}", target.number),
        ])?;
        if result.get("errors").is_some_and(|e| !e.is_null()) {
            return Err("Incomplete GitHub evidence".into());
        }
        let repository = result
            .pointer("/data/repository")
            .ok_or("Missing repository")?;
        if text(repository, "/nameWithOwner")? != target.repository {
            return Err("Repository identity mismatch".into());
        }
        let pr = repository
            .get("pullRequest")
            .filter(|p| !p.is_null())
            .ok_or("Missing PR")?;
        if pr
            .pointer("/reviewRequests/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            != Some(false)
        {
            return Err("Incomplete review requests".into());
        }
        let requested_reviewers = pr
            .pointer("/reviewRequests/nodes")
            .and_then(Value::as_array)
            .ok_or("Missing review requests")?
            .iter()
            .filter_map(|r| {
                r.pointer("/requestedReviewer/databaseId")
                    .and_then(Value::as_u64)
                    .map(|id| id.to_string())
            })
            .collect();
        let head = CommitSha::parse(text(pr, "/headRefOid")?).map_err(|e| e.to_string())?;
        let commit = pr
            .pointer("/commits/nodes")
            .and_then(Value::as_array)
            .filter(|nodes| nodes.len() == 1)
            .and_then(|nodes| nodes.first())
            .and_then(|node| node.get("commit"))
            .ok_or("Missing latest commit")?;
        let ci_green = text(commit, "/oid")? == head.as_str()
            && commit
                .pointer("/statusCheckRollup/state")
                .and_then(Value::as_str)
                == Some("SUCCESS");
        let review = pr.get("reviewDecision").ok_or("Missing review decision")?;
        let additional_approver = review.as_str() == Some("REVIEW_REQUIRED");
        let protections_satisfied = text(pr, "/mergeStateStatus")? == "CLEAN"
            && text(pr, "/mergeable")? == "MERGEABLE"
            && pr.get("isDraft").and_then(Value::as_bool) == Some(false)
            && (review.is_null() || review.as_str() == Some("APPROVED"));
        let can_write = matches!(
            text(repository, "/viewerPermission")?,
            "WRITE" | "MAINTAIN" | "ADMIN"
        );
        Ok(Snapshot {
            head,
            bot,
            requested_reviewers,
            open: text(pr, "/state")? == "OPEN",
            ci_green,
            protections_satisfied,
            additional_approver,
            can_publish: pr.get("viewerCanUpdate").and_then(Value::as_bool) == Some(true),
            can_approve: can_write,
            can_merge: can_write,
            title: text(pr, "/title")?.into(),
            description: incident_description(pr)?,
            branch: text(pr, "/headRefName")?.into(),
        })
    }

    fn write(&self, target: &Target, permission: Permission, verdict: &Evaluation) -> Result<()> {
        let base = format!("repos/{}/pulls/{}", target.repository, target.number);
        if permission == Permission::Merge {
            let result = self.api(&[
                format!("{base}/merge"),
                "--method".into(),
                "PUT".into(),
                "-f".into(),
                format!("sha={}", verdict.head),
                "-f".into(),
                "merge_method=squash".into(),
            ])?;
            if result.get("merged").and_then(Value::as_bool) != Some(true) {
                return Err("Merge was not confirmed".into());
            }
        } else {
            let event = if permission == Permission::Publish {
                "COMMENT"
            } else {
                "APPROVE"
            };
            let result = self.api(&[
                format!("{base}/reviews"),
                "--method".into(),
                "POST".into(),
                "-f".into(),
                format!("commit_id={}", verdict.head),
                "-f".into(),
                format!("event={event}"),
                "-f".into(),
                format!("body={}", verdict_body(verdict)),
            ])?;
            let expected = if permission == Permission::Publish {
                "COMMENTED"
            } else {
                "APPROVED"
            };
            if text(&result, "/commit_id")? != verdict.head.as_str()
                || text(&result, "/state")? != expected
            {
                return Err("Review revision or state was not confirmed".into());
            }
        }
        Ok(())
    }
}

pub fn text<'a>(value: &'a Value, path: &str) -> Result<&'a str> {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing or invalid forge field {path}"))
}

pub fn verdict_body(verdict: &Evaluation) -> String {
    format!(
        "Evaluated commit: {}\n\n## Changes\n{}\n\n## Tests\n{}\n\n## Caveats\n{}",
        verdict.head, verdict.changes, verdict.tests, verdict.caveats
    )
}

fn incident_description(pr: &Value) -> Result<String> {
    if pr
        .pointer("/closingIssuesReferences/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err("Incomplete linked issue evidence".into());
    }
    let issues = pr
        .pointer("/closingIssuesReferences/nodes")
        .and_then(Value::as_array)
        .ok_or("Missing linked issue evidence")?;
    let mut description = text(pr, "/body")?.to_owned();
    for issue in issues {
        if text(issue, "/body")?.contains("<!-- supervisor-incident-loop -->") {
            description.push_str("\n<!-- supervisor-incident-loop -->");
        }
    }
    Ok(description)
}
