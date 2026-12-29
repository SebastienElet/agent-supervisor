use std::collections::BTreeSet;

use serde_json::Value;

use agent_supervisor_domain::{
    ActorId, Forge, PartialError, PartialErrorScope, PullRequestNumber, RepositoryId,
};

use super::{
    BitbucketEdition, BitbucketError, parser, partial_error,
    pass::{CLOUD_PULLREQUESTS_PAGELEN, Pass},
    schedule,
};

const CLOUD_REVIEW_FIELDS: &str = "&fields=%2Bvalues.reviewers%2C%2Bvalues.participants";

impl<T: super::BktTransport> Pass<'_, T> {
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
            BitbucketEdition::Cloud => {
                let fields = if self.reads_reviewers(repository) {
                    CLOUD_REVIEW_FIELDS
                } else {
                    ""
                };
                self.list_cloud_pull_requests(&format!(
                    "{root}/pullrequests?state=OPEN&pagelen={CLOUD_PULLREQUESTS_PAGELEN}{fields}"
                ))
            }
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
}
