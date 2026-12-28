use std::collections::BTreeMap;

use agent_supervisor_config::Permission;
use agent_supervisor_domain::{CommitSha, RepositoryId};
use agent_supervisor_process::command::JsonCommandRunner;
use serde_json::Value;

use super::{
    Evaluation, ForgePort, Result, Snapshot, Target, WithdrawReviewOutcome,
    github::{text, verdict_body},
};

pub struct Bitbucket<'a> {
    pub commands: &'a dyn JsonCommandRunner,
    pub context: &'a str,
}

impl Bitbucket<'_> {
    fn api(&self, path: &str, extra: &[String]) -> Result<Value> {
        let mut args = vec![
            "api".into(),
            path.into(),
            "--context".into(),
            self.context.into(),
        ];
        args.extend_from_slice(extra);
        self.commands.run("bkt", &args)
    }
}

impl ForgePort for Bitbucket<'_> {
    fn snapshot(&self, target: &Target) -> Result<Snapshot> {
        RepositoryId::parse(&target.repository).map_err(|e| e.to_string())?;
        let user = self.api("/user", &[])?;
        let pr = self.api(
            &format!(
                "/repositories/{}/pullrequests/{}",
                target.repository, target.number
            ),
            &[],
        )?;
        if text(&pr, "/destination/repository/full_name")? != target.repository {
            return Err("Repository identity mismatch".into());
        }
        let reviewers = pr
            .get("reviewers")
            .and_then(Value::as_array)
            .ok_or("Missing reviewers")?
            .iter()
            .map(|r| text(r, "/uuid").map(str::to_owned))
            .collect::<Result<Vec<_>>>()?;
        let head =
            CommitSha::parse(text(&pr, "/source/commit/hash")?).map_err(|e| e.to_string())?;
        Ok(Snapshot {
            head,
            bot: text(&user, "/uuid")?.into(),
            requested_reviewers: reviewers,
            reviewer_logins: BTreeMap::new(),
            open: text(&pr, "/state")? == "OPEN",
            ci_green: false,
            protections_satisfied: false,
            additional_approver: false,
            can_publish: true,
            can_approve: false,
            can_merge: false,
            title: text(&pr, "/title")?.into(),
            description: text(&pr, "/description")?.into(),
            branch: text(&pr, "/source/branch/name")?.into(),
        })
    }

    fn write(&self, target: &Target, permission: Permission, verdict: &Evaluation) -> Result<()> {
        if permission != Permission::Publish {
            return Err("Bitbucket Cloud has no revision-conditional approval/merge contract; wait for a human".into());
        }
        let marker = crate::dispatch::review_verdict::verdict_marker(target.number, &verdict.head);
        let body = format!("{marker}\n{}", verdict_body(verdict));
        let response = self.api(
            &format!(
                "/repositories/{}/commit/{}/comments",
                target.repository, verdict.head
            ),
            &[
                "--method".into(),
                "POST".into(),
                "--input".into(),
                serde_json::json!({"content":{"raw":body}}).to_string(),
            ],
        )?;
        if response.get("id").and_then(Value::as_u64).is_none() {
            return Err("Comment was not confirmed".into());
        }
        Ok(())
    }

    fn withdraw_review_request(
        &self,
        _target: &Target,
        _reviewer_login: &str,
    ) -> Result<WithdrawReviewOutcome> {
        // Bitbucket Cloud PR updates (PUT /repositories/{workspace}/{repo_slug}/pullrequests/{id})
        // replace the full reviewers list without a single-reviewer DELETE or concurrency precondition.
        Ok(WithdrawReviewOutcome::Unsupported)
    }
}
