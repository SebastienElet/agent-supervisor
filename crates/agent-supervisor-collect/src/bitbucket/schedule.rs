use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use agent_supervisor_domain::{
    AdapterResult, BITBUCKET_DISCUSSION_PARTIAL, BITBUCKET_STEPS_PARTIAL, CommitSha, ErrorCode,
    Forge, PartialError, PartialErrorScope, PullRequestKey, PullRequestNumber, RepositoryId,
    TaskState, Timestamp,
};

pub use agent_supervisor_domain::BITBUCKET_BUDGET_EXHAUSTED_CODE as BUDGET_EXHAUSTED_CODE;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitbucketPassHints {
    pub known_heads: BTreeMap<PullRequestKey, CommitSha>,
    pub open_task_prs: BTreeSet<PullRequestKey>,
    pub merge_targets: BTreeMap<RepositoryId, BTreeSet<String>>,
}

impl BitbucketPassHints {
    pub(super) fn from_previous(previous: Option<&AdapterResult>, extra: &Self) -> Self {
        let mut merged = extra.clone();
        if let Some(previous) = previous {
            for pr in previous.pull_requests() {
                let key = pr.key();
                merged
                    .known_heads
                    .entry(key.clone())
                    .or_insert_with(|| pr.head_sha().clone());
                if pr
                    .tasks()
                    .iter()
                    .any(|task| task.state() == TaskState::Open)
                {
                    merged.open_task_prs.insert(key);
                }
            }
        }
        merged
    }
}

#[derive(Debug, Default)]
pub(super) struct DeferredScopes {
    repositories: BTreeMap<RepositoryId, usize>,
    pull_requests: BTreeMap<PullRequestKey, usize>,
    deferred_discussions: BTreeMap<PullRequestKey, usize>,
    deferred_steps: BTreeMap<PullRequestKey, usize>,
}

impl DeferredScopes {
    pub(super) fn from_previous(previous: Option<&AdapterResult>) -> Self {
        let mut scopes = Self::default();
        let Some(previous) = previous else {
            return scopes;
        };
        for (index, error) in previous.partial_errors().iter().enumerate() {
            if !is_budget_exhausted_error(error) {
                continue;
            }
            match error.scope() {
                PartialErrorScope::Repository {
                    forge: Forge::Bitbucket,
                    repository,
                } => {
                    scopes
                        .repositories
                        .entry(repository.clone())
                        .or_insert(index);
                }
                PartialErrorScope::PullRequest {
                    forge: Forge::Bitbucket,
                    repository,
                    number,
                } => {
                    let key = PullRequestKey::new(Forge::Bitbucket, repository.clone(), *number);
                    scopes.pull_requests.entry(key.clone()).or_insert(index);
                    match error.code().map(ErrorCode::as_str) {
                        Some(BITBUCKET_DISCUSSION_PARTIAL) => {
                            scopes.deferred_discussions.entry(key).or_insert(index);
                        }
                        Some(BITBUCKET_STEPS_PARTIAL) => {
                            scopes.deferred_steps.entry(key).or_insert(index);
                        }
                        _ => {}
                    }
                }
                PartialErrorScope::Adapter
                | PartialErrorScope::Repository { .. }
                | PartialErrorScope::PullRequest { .. }
                | PartialErrorScope::GithubIssues { .. }
                | PartialErrorScope::GithubPullRequests { .. }
                | PartialErrorScope::Ticket { .. }
                | PartialErrorScope::HerdrWorkspace { .. } => {}
            }
        }
        scopes
    }

    pub(super) fn deferred_rank(
        &self,
        repository: &RepositoryId,
        number: PullRequestNumber,
    ) -> Option<usize> {
        self.pull_requests
            .get(&PullRequestKey::new(
                Forge::Bitbucket,
                repository.clone(),
                number,
            ))
            .copied()
            .or_else(|| self.repositories.get(repository).copied())
    }

    pub(super) fn discussion_deferred_rank(
        &self,
        repository: &RepositoryId,
        number: PullRequestNumber,
    ) -> Option<usize> {
        self.deferred_discussions
            .get(&PullRequestKey::new(
                Forge::Bitbucket,
                repository.clone(),
                number,
            ))
            .copied()
    }

    pub(super) fn steps_deferred_rank(
        &self,
        repository: &RepositoryId,
        number: PullRequestNumber,
    ) -> Option<usize> {
        self.deferred_steps
            .get(&PullRequestKey::new(
                Forge::Bitbucket,
                repository.clone(),
                number,
            ))
            .copied()
    }

    pub(super) fn steps_more_deferred(&self) -> bool {
        self.deferred_steps.len() > self.deferred_discussions.len()
    }
}

fn is_budget_exhausted_error(error: &PartialError) -> bool {
    error.code().map(ErrorCode::as_str) == Some(BUDGET_EXHAUSTED_CODE)
        || error
            .message()
            .as_str()
            .contains("request budget exhausted")
}

pub(super) struct PendingPullRequest {
    pub repository: RepositoryId,
    pub number: PullRequestNumber,
    pub raw: Value,
    pub updated_at: Option<Timestamp>,
    pub deferred_rank: Option<usize>,
    pub rank_in_repo: usize,
}

pub(super) fn cmp_deferred_rank(left: Option<usize>, right: Option<usize>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

pub(super) fn order_repo_candidates(candidates: &mut [PendingPullRequest]) {
    candidates.sort_by(|left, right| {
        cmp_deferred_rank(left.deferred_rank, right.deferred_rank)
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.number.cmp(&right.number))
    });
    for (rank, candidate) in candidates.iter_mut().enumerate() {
        candidate.rank_in_repo = rank;
    }
}

pub(super) fn order_global_candidates(candidates: &mut [PendingPullRequest]) {
    candidates.sort_by(|left, right| {
        cmp_deferred_rank(left.deferred_rank, right.deferred_rank)
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.rank_in_repo.cmp(&right.rank_in_repo))
            .then_with(|| left.repository.cmp(&right.repository))
            .then_with(|| left.number.cmp(&right.number))
    });
}

pub(super) fn lookup_known_head(
    hints: &BitbucketPassHints,
    cache: &BTreeMap<(RepositoryId, String), CommitSha>,
    repository: &RepositoryId,
    number: PullRequestNumber,
    short_hash: &str,
) -> Option<CommitSha> {
    if let Some(sha) = cache.get(&(repository.clone(), short_hash.to_owned())) {
        return Some(sha.clone());
    }
    let key = PullRequestKey::new(Forge::Bitbucket, repository.clone(), number);
    if let Some(sha) = hints.known_heads.get(&key)
        && sha.as_str().starts_with(short_hash)
    {
        return Some(sha.clone());
    }
    let mut matched: Option<&CommitSha> = None;
    for (known_key, sha) in &hints.known_heads {
        if known_key.forge() == Forge::Bitbucket
            && known_key.repository() == repository
            && sha.as_str().starts_with(short_hash)
        {
            match matched {
                None => matched = Some(sha),
                Some(existing) if existing == sha => {}
                Some(_) => return None,
            }
        }
    }
    matched.cloned()
}
