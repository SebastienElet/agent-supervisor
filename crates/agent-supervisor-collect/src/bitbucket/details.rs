use serde_json::Value;

use agent_supervisor_domain::{
    CiRun, Comment, Forge, PullRequest, PullRequestInput, PullRequestKey, PullRequestNumber,
    PullRequestState, PullRequestTask, RepositoryId,
};

use super::{
    BitbucketEdition, BitbucketError, parser,
    pass::{CorePullRequest, Pass},
};

impl<T: super::BktTransport> Pass<'_, T> {
    pub(super) fn collect_core(
        &mut self,
        repository: &RepositoryId,
        number: PullRequestNumber,
        raw: &Value,
    ) -> Result<CorePullRequest, BitbucketError> {
        let root = self.edition.repo_path(repository);
        let edition = self.edition;
        let mut input = parser::pull_request(repository, raw, edition, |short_hash| {
            self.resolve_cloud_commit_sha(repository, number, &root, short_hash)
        })?;
        let sha = &input.head_sha;
        let status_path = match edition {
            BitbucketEdition::Cloud => format!("{root}/commit/{sha}/statuses?pagelen=100"),
            BitbucketEdition::DataCenter => {
                format!("/rest/build-status/1.0/commits/{sha}?limit=100")
            }
        };
        for status in self.list(&status_path)? {
            input.ci_runs.push(parser::commit_status(&status, edition)?);
        }
        let pipelines = if edition == BitbucketEdition::Cloud {
            self.list(&format!(
                "{root}/pipelines?target.commit.hash={sha}&pagelen=100"
            ))?
        } else {
            Vec::new()
        };
        for pipeline in &pipelines {
            parser::check_pipeline_head(pipeline, sha)?;
            input.ci_runs.extend(parser::pipeline(pipeline, &[])?);
        }
        if self.reads_reviewers(repository) && input.state == PullRequestState::Open {
            input.requested_reviewers = parser::requested_reviewers(raw)?;
            input.reviewer_assignments = parser::reviewer_assignments(raw)?;
            input.review_viewer.clone_from(&self.review_viewer);
        }
        PullRequest::new(input.clone())?;
        Ok(CorePullRequest { input, pipelines })
    }

    pub(super) fn collect_steps(
        &mut self,
        core: &CorePullRequest,
    ) -> Result<Vec<CiRun>, BitbucketError> {
        let root = self.edition.repo_path(&core.input.repository);
        let mut runs = Vec::new();
        for pipeline in &core.pipelines {
            let uuid = parser::string(pipeline, "uuid")?;
            let steps = self.list(&format!(
                "{root}/pipelines/{}/steps?pagelen=100",
                parser::encode(uuid)
            ))?;
            runs.extend(parser::pipeline(pipeline, &steps)?.into_iter().skip(1));
        }
        let mut complete = core.input.clone();
        complete.ci_runs.extend(runs.iter().cloned());
        PullRequest::new(complete)?;
        Ok(runs)
    }

    pub(super) fn discussion_needs(&self, input: &PullRequestInput, raw: &Value) -> (bool, bool) {
        let need_comments = !(self.edition == BitbucketEdition::Cloud
            && parser::cloud_count_is_zero(raw, "comment_count"));
        let key = PullRequestKey::new(Forge::Bitbucket, input.repository.clone(), input.number);
        let need_tasks = !(self.edition == BitbucketEdition::Cloud
            && parser::cloud_count_is_zero(raw, "task_count")
            && !self.hints.open_task_prs.contains(&key));
        (need_comments, need_tasks)
    }

    pub(super) fn collect_discussion(
        &mut self,
        input: &PullRequestInput,
        raw: &Value,
    ) -> Result<(Vec<Comment>, Vec<PullRequestTask>), BitbucketError> {
        let root = self.edition.repo_path(&input.repository);
        let number = input.number;
        let (comments_path, tasks_path) = match self.edition {
            BitbucketEdition::Cloud => {
                let pr = format!("{root}/pullrequests/{number}");
                (
                    format!("{pr}/comments?pagelen=100"),
                    format!("{pr}/tasks?pagelen=100"),
                )
            }
            BitbucketEdition::DataCenter => {
                let pr = format!("{root}/pull-requests/{number}");
                (
                    format!("{pr}/activities?limit=100"),
                    format!("{pr}/blocker-comments?limit=100"),
                )
            }
        };
        let (need_comments, need_tasks) = self.discussion_needs(input, raw);
        let mut comments = Vec::new();
        if need_comments {
            parser::comments(&self.list(&comments_path)?, self.edition, &mut comments)?;
        }
        let mut tasks = Vec::new();
        if need_tasks {
            for task in self.list(&tasks_path)? {
                tasks.push(parser::task(&task, self.edition)?);
            }
        }
        let mut complete = input.clone();
        complete.comments.clone_from(&comments);
        complete.tasks.clone_from(&tasks);
        PullRequest::new(complete)?;
        Ok((comments, tasks))
    }
}
