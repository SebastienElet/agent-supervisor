use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, CommitSha, PullRequest, PullRequestInput, PullRequestNumber, RepositoryId,
};

use super::{BitbucketEdition, BitbucketError, BitbucketPassHints, parser, schedule};

pub(super) const CLOUD_PULLREQUESTS_PAGELEN: usize = 50;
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

pub(super) struct CorePullRequest {
    pub input: PullRequestInput,
    pub pipelines: Vec<Value>,
}

impl<T: super::BktTransport> Pass<'_, T> {
    pub(super) fn reads_reviewers(&self, repository: &RepositoryId) -> bool {
        self.edition == BitbucketEdition::Cloud
            && self
                .review_repositories
                .iter()
                .any(|repo| repo.as_str().eq_ignore_ascii_case(repository.as_str()))
    }

    pub(super) fn get(&mut self, path: &str) -> Result<Value, BitbucketError> {
        if self.consumed >= self.budget {
            return Err(BitbucketError::BudgetExhausted);
        }
        self.consumed += 1;
        let response = self.transport.get(path)?;
        serde_json::from_str(&response)
            .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))
    }

    pub(super) fn list(&mut self, path: &str) -> Result<Vec<Value>, BitbucketError> {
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

    pub(super) fn list_cloud_pull_requests(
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
            let Some(mut page_values) = value
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .filter(|values| values.len() <= CLOUD_PULLREQUESTS_PAGELEN)
            else {
                return Err(BitbucketError::InvalidResponse(
                    "missing or oversized values array".to_owned(),
                ));
            };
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

    pub(super) fn resolve_cloud_commit_sha(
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

    pub(super) fn lookup_merge(
        &mut self,
        repository: &RepositoryId,
        key: &str,
    ) -> Result<Vec<PullRequest>, BitbucketError> {
        if self.edition != BitbucketEdition::Cloud {
            return Ok(Vec::new());
        }
        let branch = key.strip_prefix("branch:");
        let filter = if let Some(branch) = branch {
            let quoted = serde_json::to_string(branch)
                .map_err(|error| BitbucketError::InvalidResponse(error.to_string()))?;
            format!("source.branch.name = {quoted}")
        } else {
            if !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            {
                return Ok(Vec::new());
            }
            let lower = key.to_ascii_lowercase();
            format!(
                "title ~ \"{key}\" OR title ~ \"{lower}\" OR source.branch.name ~ \"{key}\" OR source.branch.name ~ \"{lower}\""
            )
        };
        let root = self.edition.repo_path(repository);
        let page = self.get(&format!(
            "{root}/pullrequests?state=MERGED&pagelen=25&q={}",
            parser::encode(&filter)
        ))?;
        if page.get("next").is_some_and(|next| !next.is_null()) {
            return Err(BitbucketError::InvalidResponse(
                "truncated merged pull request page".to_owned(),
            ));
        }
        let Some(rows) = page
            .get("values")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() <= 25)
        else {
            return Err(BitbucketError::InvalidResponse(
                "invalid merged pull request page".to_owned(),
            ));
        };
        let mut results = Vec::new();
        for row in rows {
            if parser::string(row, "state")? != "MERGED" {
                continue;
            }
            let matches = branch.map_or_else(
                || {
                    ["/title", "/source/branch/name"].iter().any(|field| {
                        row.pointer(field)
                            .and_then(Value::as_str)
                            .is_some_and(|text| {
                                agent_supervisor_domain::mentions_ticket_key(text, key)
                            })
                    })
                },
                |branch| row.pointer("/source/branch/name").and_then(Value::as_str) == Some(branch),
            );
            if !matches {
                continue;
            }
            let number = PullRequestNumber::new(parser::integer(row, "id")?)?;
            let input = parser::pull_request(repository, row, self.edition, |short_hash| {
                self.resolve_cloud_commit_sha(repository, number, &root, short_hash)
            })?;
            results.push(PullRequest::new(input)?);
        }
        Ok(results)
    }
}
