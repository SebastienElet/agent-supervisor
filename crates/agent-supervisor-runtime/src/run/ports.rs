use agent_supervisor_collect::{
    bitbucket::{
        BitbucketConfig, BitbucketPassHints, BktTransport, digest_bitbucket,
        digest_bitbucket_with_hints,
    },
    github::{
        DigestConfig, GithubRepo, GraphqlTransport, digest_github, digest_github_with_merge_targets,
    },
    linear::{LinearConfig, LinearTransport, collect_linear, collect_linear_with_previous},
};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, ApiConsumption, CommitSha, PullRequest, PullRequestKey, RepositoryId,
    Timestamp,
};
use agent_supervisor_store::store::AdapterMemory;

pub use agent_supervisor_process::herdr::HerdrSource;

use super::RunError;

mod bitbucket;
mod wakeup;
pub use wakeup::{
    CiInterventionAction, DisabledWakeupDispatcher, FinishedWithoutPrAction, WakeupBatch,
    WakeupDispatcher, WakeupOutcome,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupMergedPullRequest {
    pub key: PullRequestKey,
    pub destination_branch: String,
    pub source_head_hash: Option<String>,
    pub merge_commit: String,
}

pub trait AdapterSource {
    fn github_scope(&self) -> Option<(&[GithubRepo], bool)> {
        None
    }

    fn configured_repositories(&self) -> Vec<RepositoryId> {
        Vec::new()
    }

    /// Reads the actor for the forge credentials used by this source.
    ///
    /// # Errors
    /// Returns an error when the authenticated actor cannot be verified.
    fn cleanup_actor(&self) -> Result<Option<agent_supervisor_domain::ActorId>, RunError> {
        Ok(None)
    }

    fn cleanup_squash_commit(&self, _pull_request: &PullRequest) -> Option<String> {
        None
    }

    /// Reads recent merged pull requests for cleanup follow-up verification.
    ///
    /// # Errors
    /// Returns an error if the forge read fails or returns malformed data.
    fn cleanup_merged_pull_requests(
        &self,
        _repository: &RepositoryId,
    ) -> Result<Vec<CleanupMergedPullRequest>, RunError> {
        Ok(Vec::new())
    }

    /// Checks whether a review verdict for `head` by any alias in `reviewers` is published.
    ///
    /// # Errors
    /// Returns an error if the forge read fails or returns malformed data.
    fn cleanup_review_verdict_published(
        &self,
        _pr: &PullRequestKey,
        _head: &CommitSha,
        _reviewers: &[&str],
    ) -> Result<bool, RunError> {
        Ok(false)
    }

    /// Reads an individual ticket outside an active-only collection window.
    ///
    /// # Errors
    /// Returns an error if the source cannot verify the ticket.
    fn cleanup_ticket(
        &self,
        _work: &str,
    ) -> Result<Option<agent_supervisor_domain::Ticket>, RunError> {
        Ok(None)
    }

    fn adapter_id(&self) -> AdapterId;

    /// # Errors
    /// Returns an error when the adapter cannot collect its observations.
    fn collect_for_pass(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
        _merge_targets: &std::collections::BTreeMap<
            RepositoryId,
            std::collections::BTreeSet<String>,
        >,
    ) -> Result<AdapterResult, RunError> {
        self.collect_with_memory(memory, collected_at)
    }

    /// Collects a pass with persisted adapter memory available for polling guards and read hints.
    ///
    /// # Errors
    /// Returns [`RunError`] if memory conversion or collection fails.
    fn collect_with_memory(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let previous = memory
            .map(|memory| memory.polling_result(self.adapter_id()))
            .transpose()
            .map_err(RunError::Validation)?;
        self.collect_with_previous(previous.as_ref(), collected_at)
    }

    /// Collects a pass with the previous observation available for adapter polling guards.
    ///
    /// # Errors
    /// Returns [`RunError`] if collection fails.
    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.collect(previous.map(AdapterResult::api_consumption), collected_at)
    }

    /// Collects a normalized [`AdapterResult`] for this pass.
    ///
    /// # Errors
    /// Returns [`RunError`] if adapter execution, transport, or validation fails.
    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError>;
}

#[derive(Debug, Clone)]
pub struct GithubAdapterSource<T: GraphqlTransport> {
    config: DigestConfig,
    transport: T,
}

impl<T: GraphqlTransport> GithubAdapterSource<T> {
    #[must_use]
    pub const fn new(config: DigestConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: GraphqlTransport> AdapterSource for GithubAdapterSource<T> {
    fn github_scope(&self) -> Option<(&[GithubRepo], bool)> {
        Some((&self.config.repositories, self.config.include_issues))
    }

    fn configured_repositories(&self) -> Vec<RepositoryId> {
        self.config
            .repositories
            .iter()
            .map(|repo| repo.repository_id().clone())
            .collect()
    }

    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect_for_pass(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
        merge_targets: &std::collections::BTreeMap<
            RepositoryId,
            std::collections::BTreeSet<String>,
        >,
    ) -> Result<AdapterResult, RunError> {
        let previous = memory
            .map(|memory| memory.polling_result(AdapterId::Github))
            .transpose()
            .map_err(RunError::Validation)?;
        digest_github_with_merge_targets(
            &self.config,
            previous.as_ref().map(AdapterResult::api_consumption),
            merge_targets,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Digest)
    }

    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        digest_github(
            &self.config,
            previous_consumption,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Digest)
    }
}

pub struct BitbucketAdapterSource<T> {
    config: BitbucketConfig,
    transport: T,
}

impl<T: BktTransport> BitbucketAdapterSource<T> {
    #[must_use]
    pub const fn new(config: BitbucketConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: BktTransport> AdapterSource for BitbucketAdapterSource<T> {
    fn cleanup_squash_commit(&self, pull_request: &PullRequest) -> Option<String> {
        bitbucket::cleanup_squash_commit(self.config.edition(), &self.transport, pull_request)
    }

    fn cleanup_merged_pull_requests(
        &self,
        repository: &RepositoryId,
    ) -> Result<Vec<CleanupMergedPullRequest>, RunError> {
        bitbucket::cleanup_merged_pull_requests(self.config.edition(), &self.transport, repository)
    }

    fn cleanup_review_verdict_published(
        &self,
        pr: &PullRequestKey,
        head: &CommitSha,
        reviewers: &[&str],
    ) -> Result<bool, RunError> {
        bitbucket::cleanup_review_verdict_published(
            self.config.edition(),
            &self.transport,
            pr,
            head,
            reviewers,
        )
    }

    fn cleanup_actor(&self) -> Result<Option<agent_supervisor_domain::ActorId>, RunError> {
        let invalid = || {
            agent_supervisor_collect::bitbucket::BitbucketError::InvalidResponse(
                "Bitbucket user response omitted the actor UUID".to_owned(),
            )
        };
        let response = self.transport.get("/user").map_err(RunError::Bitbucket)?;
        let user: serde_json::Value =
            serde_json::from_str(&response).map_err(|_| RunError::Bitbucket(invalid()))?;
        let uuid = user
            .get("uuid")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| RunError::Bitbucket(invalid()))?;
        agent_supervisor_domain::ActorId::parse(uuid)
            .map(Some)
            .map_err(RunError::Validation)
    }

    fn configured_repositories(&self) -> Vec<RepositoryId> {
        self.config.repositories().to_vec()
    }

    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn collect_with_memory(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.collect_for_pass(memory, collected_at, &std::collections::BTreeMap::new())
    }

    fn collect_for_pass(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
        merge_targets: &std::collections::BTreeMap<
            RepositoryId,
            std::collections::BTreeSet<String>,
        >,
    ) -> Result<AdapterResult, RunError> {
        let previous = memory
            .map(|memory| memory.polling_result(AdapterId::Bitbucket))
            .transpose()
            .map_err(RunError::Validation)?;
        let mut hints =
            memory.map_or_else(BitbucketPassHints::default, |memory| BitbucketPassHints {
                known_heads: memory.pull_request_heads(),
                open_task_prs: memory.open_task_pull_requests(),
                merge_targets: std::collections::BTreeMap::new(),
            });
        hints.merge_targets.clone_from(merge_targets);
        digest_bitbucket_with_hints(
            &self.config,
            previous.as_ref(),
            &hints,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Bitbucket)
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        digest_bitbucket(&self.config, previous, collected_at, &self.transport)
            .map_err(RunError::Bitbucket)
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.collect_with_previous(None, collected_at)
    }
}

#[derive(Debug, Clone)]
pub struct LinearAdapterSource<T: LinearTransport> {
    config: LinearConfig,
    transport: T,
}

impl<T: LinearTransport> LinearAdapterSource<T> {
    #[must_use]
    pub const fn new(config: LinearConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: LinearTransport> AdapterSource for LinearAdapterSource<T> {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn cleanup_ticket(
        &self,
        work: &str,
    ) -> Result<Option<agent_supervisor_domain::Ticket>, RunError> {
        agent_supervisor_collect::linear::read_cleanup_issue(&self.config, work, &self.transport)
            .map_err(RunError::Linear)
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        collect_linear_with_previous(&self.config, previous, now, &self.transport)
            .map_err(RunError::Linear)
    }

    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        collect_linear(
            &self.config,
            previous_consumption,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Linear)
    }
}
