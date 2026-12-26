use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, CommitSha, Forge, PartialError, PartialErrorScope, PullRequest, PullRequestKey,
    PullRequestNumber, RepositoryId,
};

use super::{
    BitbucketEdition, BitbucketError, BitbucketPassHints, parser, partial_error, schedule,
};

const CLOUD_PULLREQUESTS_PAGELEN: usize = 50;
const CLOUD_PULLREQUESTS_MAX_PAGES: usize = 10;

pub(super) struct Pass<'a, T> {
    pub transport: &'a T,
    pub edition: BitbucketEdition,
    pub consumed: u64,
    pub budget: u64,
    pub hints: BitbucketPassHints,
    pub review_repositories: &'a BTreeSet<RepositoryId>,
    pub review_viewer: Option<ActorId>,
    pub commit_sha_cache: BTreeMap<(RepositoryId, String), CommitSha>,
}

impl<T: super::BktTransport> Pass<'_, T> {
    fn get(&mut self, path: &str) -> Result<Value, BitbucketError> {
        if self.consumed >= self.budget {
            return Err(BitbucketError::BudgetExhausted);
        }
        self.consumed += 1;
        let response = self.transport.get(path)?;
        serde_json::from_str(&response)
            .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))
    }

    fn list(&mut self, path: &str) -> Result<Vec<Value>, BitbucketError> {
        let value = self.get(path)?;
        match self.edition {
            BitbucketEdition::Cloud => {
                if value.get("next").is_some_and(|next| !next.is_null()) {
                    return Err(BitbucketError::InvalidResponse(
                        "truncated Cloud page".to_owned(),
                    ));
                }
            }
            BitbucketEdition::DataCenter => {
                if value.get("isLastPage").and_then(Value::as_bool) != Some(true) {
                    return Err(BitbucketError::InvalidResponse(
                        "truncated or missing Data Center page metadata".to_owned(),
                    ));
                }
            }
        }
        value
            .get("values")
            .and_then(Value::as_array)
            .cloned()
            .filter(|values| values.len() <= 100)
            .ok_or_else(|| {
                BitbucketError::InvalidResponse("missing or oversized values array".to_owned())
            })
    }

    fn list_cloud_pull_requests(
        &mut self,
        initial_path: &str,
    ) -> Result<Vec<Value>, BitbucketError> {
        let expected_endpoint = initial_path
            .split_once('?')
            .map_or(initial_path, |(endpoint, _)| endpoint);
        let mut current = initial_path.to_owned();
        let mut seen_paths = BTreeSet::from([current.clone()]);
        let mut all_values = Vec::new();
        loop {
            let value = self.get(&current)?;
            let mut page_values = value
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .filter(|values| values.len() <= CLOUD_PULLREQUESTS_PAGELEN)
                .ok_or_else(|| {
                    BitbucketError::InvalidResponse("missing or oversized values array".to_owned())
                })?;
            all_values.append(&mut page_values);
            let next_raw = match value.get("next") {
                None | Some(Value::Null) => break,
                Some(Value::String(next)) => next,
                Some(_) => {
                    return Err(BitbucketError::InvalidResponse(
                        "invalid Cloud next link".to_owned(),
                    ));
                }
            };
            let next_path = parser::cloud_next_path(expected_endpoint, next_raw)?;
            if !seen_paths.insert(next_path.clone()) {
                return Err(BitbucketError::InvalidResponse(
                    "repeated Cloud pagination link".to_owned(),
                ));
            }
            if seen_paths.len() > CLOUD_PULLREQUESTS_MAX_PAGES {
                return Err(BitbucketError::InvalidResponse(
                    "Bitbucket Cloud pull request page limit exceeded".to_owned(),
                ));
            }
            current = next_path;
        }
        Ok(all_values)
    }

    pub(super) fn discover_repositories(&mut self) -> Result<Vec<RepositoryId>, BitbucketError> {
        let user = self.get("/user")?;
        let uuid = parser::string(&user, "uuid")?;
        if !self.review_repositories.is_empty() {
            self.review_viewer = Some(ActorId::parse(uuid)?);
        }
        let mut repositories = BTreeSet::new();
        let mut seen_workspaces = BTreeSet::new();
        for access in self.list("/user/workspaces?pagelen=100")? {
            let workspace =
                parser::string(access.get("workspace").unwrap_or(&Value::Null), "slug")?;
            if !seen_workspaces.insert(workspace.to_owned()) {
                continue;
            }
            let path = format!(
                "/workspaces/{}/pullrequests/{}?state=OPEN&pagelen={CLOUD_PULLREQUESTS_PAGELEN}",
                parser::encode(workspace),
                parser::encode(uuid)
            );
            for pr in self.list_cloud_pull_requests(&path)? {
                if parser::string(&pr, "state")? != "OPEN"
                    || parser::string(pr.get("author").unwrap_or(&Value::Null), "uuid")? != uuid
                {
                    continue;
                }
                let name = parser::string(
                    pr.pointer("/destination/repository")
                        .unwrap_or(&Value::Null),
                    "full_name",
                )?;
                let repository = RepositoryId::parse(name.to_ascii_lowercase())?;
                if repository.as_str().split('/').count() != 2 {
                    return Err(BitbucketError::InvalidResponse(
                        "invalid discovered repository".to_owned(),
                    ));
                }
                repositories.insert(repository);
            }
        }
        Ok(repositories.into_iter().collect())
    }

    pub(super) fn read_review_viewer(&mut self) {
        if self.edition == BitbucketEdition::Cloud
            && self.review_viewer.is_none()
            && !self.review_repositories.is_empty()
        {
            self.review_viewer = self.get("/user").ok().and_then(|user| {
                parser::string(&user, "uuid")
                    .ok()
                    .and_then(|id| ActorId::parse(id).ok())
            });
        }
    }

    pub(super) fn list_repository_candidates(
        &mut self,
        repository: &RepositoryId,
        deferred: &schedule::DeferredScopes,
        candidates: &mut Vec<schedule::PendingPullRequest>,
        errors: &mut Vec<PartialError>,
    ) -> Result<(), BitbucketError> {
        let root = self.edition.repo_path(repository);
        let scope = PartialErrorScope::Repository {
            forge: Forge::Bitbucket,
            repository: repository.clone(),
        };
        let list_result = match self.edition {
            BitbucketEdition::Cloud => self.list_cloud_pull_requests(&format!(
                "{root}/pullrequests?state=OPEN&pagelen={CLOUD_PULLREQUESTS_PAGELEN}"
            )),
            BitbucketEdition::DataCenter => {
                self.list(&format!("{root}/pull-requests?state=OPEN&limit=100"))
            }
        };
        let raw_prs = match list_result {
            Ok(prs) => prs,
            Err(error) => {
                errors.push(partial_error(
                    scope,
                    error.partial_code(),
                    &error.to_string(),
                )?);
                return Ok(());
            }
        };
        let mut seen = BTreeSet::new();
        let numbers = raw_prs
            .iter()
            .map(|pr| {
                parser::integer(pr, "id")
                    .and_then(|id| PullRequestNumber::new(id).map_err(Into::into))
            })
            .collect::<Result<Vec<_>, _>>();
        let numbers = match numbers {
            Ok(numbers) if numbers.iter().all(|number| seen.insert(*number)) => numbers,
            _ => {
                errors.push(partial_error(
                    scope,
                    "bitbucket_partial",
                    "invalid or duplicate pull request identifiers",
                )?);
                return Ok(());
            }
        };
        let mut repo_candidates: Vec<_> = raw_prs
            .into_iter()
            .zip(numbers)
            .map(|(raw, number)| {
                let updated_at = parser::pull_request_updated_at(&raw, self.edition);
                schedule::PendingPullRequest {
                    repository: repository.clone(),
                    number,
                    raw,
                    updated_at,
                    deferred_rank: deferred.deferred_rank(repository, number),
                    rank_in_repo: 0,
                }
            })
            .collect();
        schedule::order_repo_candidates(&mut repo_candidates);
        candidates.extend(repo_candidates);
        Ok(())
    }

    fn resolve_cloud_commit_sha(
        &mut self,
        repository: &RepositoryId,
        number: PullRequestNumber,
        root: &str,
        short_hash: &str,
    ) -> Result<CommitSha, BitbucketError> {
        if let Some(sha) = schedule::lookup_known_head(
            &self.hints,
            &self.commit_sha_cache,
            repository,
            number,
            short_hash,
        ) {
            self.commit_sha_cache
                .insert((repository.clone(), short_hash.to_owned()), sha.clone());
            return Ok(sha);
        }
        let commit = self.get(&format!("{root}/commit/{short_hash}"))?;
        let sha = parser::cloud_commit_sha(&commit, short_hash)?;
        self.commit_sha_cache
            .insert((repository.clone(), short_hash.to_owned()), sha.clone());
        Ok(sha)
    }

    pub(super) fn collect_pr(
        &mut self,
        repository: &RepositoryId,
        number: PullRequestNumber,
        raw: &Value,
    ) -> Result<PullRequest, BitbucketError> {
        let root = self.edition.repo_path(repository);
        let edition = self.edition;
        let mut input = parser::pull_request(repository, raw, edition, |short_hash| {
            self.resolve_cloud_commit_sha(repository, number, &root, short_hash)
        })?;
        let number = input.number;
        let sha = &input.head_sha;
        let (status_path, comments_path, tasks_path) = match self.edition {
            BitbucketEdition::Cloud => {
                let pr = format!("{root}/pullrequests/{number}");
                (
                    format!("{root}/commit/{sha}/statuses?pagelen=100"),
                    format!("{pr}/comments?pagelen=100"),
                    format!("{pr}/tasks?pagelen=100"),
                )
            }
            BitbucketEdition::DataCenter => {
                let pr = format!("{root}/pull-requests/{number}");
                (
                    format!("/rest/build-status/1.0/commits/{sha}?limit=100"),
                    format!("{pr}/activities?limit=100"),
                    format!("{pr}/blocker-comments?limit=100"),
                )
            }
        };
        for status in self.list(&status_path)? {
            input
                .ci_runs
                .push(parser::commit_status(&status, self.edition)?);
        }
        let skip_comments = self.edition == BitbucketEdition::Cloud
            && parser::cloud_count_is_zero(raw, "comment_count");
        if !skip_comments {
            let comments = self.list(&comments_path)?;
            parser::comments(&comments, self.edition, &mut input.comments)?;
        }
        let pr_key = PullRequestKey::new(Forge::Bitbucket, repository.clone(), number);
        let skip_tasks = self.edition == BitbucketEdition::Cloud
            && parser::cloud_count_is_zero(raw, "task_count")
            && !self.hints.open_task_prs.contains(&pr_key);
        if !skip_tasks {
            for task in self.list(&tasks_path)? {
                input.tasks.push(parser::task(&task, self.edition)?);
            }
        }
        if self.edition == BitbucketEdition::Cloud {
            let pipelines = self.list(&format!(
                "{root}/pipelines?target.commit.hash={sha}&pagelen=100"
            ))?;
            for pipeline in pipelines {
                parser::check_pipeline_head(&pipeline, &input.head_sha)?;
                let uuid = parser::string(&pipeline, "uuid")?;
                let steps = self.list(&format!(
                    "{root}/pipelines/{}/steps?pagelen=100",
                    parser::encode(uuid)
                ))?;
                input.ci_runs.extend(parser::pipeline(&pipeline, &steps)?);
            }
        }
        if edition == BitbucketEdition::Cloud && self.review_repositories.contains(repository) {
            let path = format!("{root}/pullrequests/{number}");
            let detail = self.get(&path)?;
            input.requested_reviewers = parser::requested_reviewers(&detail, number, sha)?;
            input.review_viewer.clone_from(&self.review_viewer);
        }
        PullRequest::new(input).map_err(Into::into)
    }
}
