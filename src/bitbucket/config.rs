use std::collections::BTreeSet;

use clap::ValueEnum;

use crate::state::RepositoryId;

use super::BitbucketError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BitbucketEdition {
    Cloud,
    DataCenter,
}

impl BitbucketEdition {
    pub(super) fn repo_path(self, repository: &RepositoryId) -> String {
        match self {
            Self::Cloud => format!("/repositories/{repository}"),
            Self::DataCenter => format!(
                "/rest/api/1.0/projects/{}",
                repository.as_str().replace('/', "/repos/")
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BitbucketConfig {
    repositories: Vec<RepositoryId>,
    edition: BitbucketEdition,
    poll_interval_secs: u64,
    requests_per_hour: u64,
    max_requests_per_pass: u64,
    discover: bool,
}

impl BitbucketConfig {
    /// # Errors
    /// Rejects empty, duplicate or non-two-segment repository targets.
    pub fn new(
        repositories: Vec<RepositoryId>,
        edition: BitbucketEdition,
    ) -> Result<Self, BitbucketError> {
        Self::build(repositories, edition, false)
    }

    /// # Errors
    /// Rejects invalid Cloud repository targets or an empty source selection.
    pub fn cloud_sources(
        repositories: Vec<RepositoryId>,
        discover: bool,
    ) -> Result<Self, BitbucketError> {
        let repositories = repositories
            .into_iter()
            .map(|repository| RepositoryId::parse(repository.as_str().to_ascii_lowercase()))
            .collect::<Result<BTreeSet<_>, _>>()?;
        Self::build(
            repositories.into_iter().collect(),
            BitbucketEdition::Cloud,
            discover,
        )
    }

    fn build(
        repositories: Vec<RepositoryId>,
        edition: BitbucketEdition,
        discover: bool,
    ) -> Result<Self, BitbucketError> {
        let mut seen = BTreeSet::new();
        if (repositories.is_empty() && !discover)
            || repositories.iter().any(|repo| {
                repo.as_str().split('/').count() != 2
                    || !seen.insert(repo.as_str().to_ascii_lowercase())
            })
        {
            return Err(BitbucketError::InvalidConfig(
                "repositories must be unique workspace/repo (Cloud) or project/repo (Data Center) targets",
            ));
        }
        Ok(Self {
            repositories,
            edition,
            poll_interval_secs: 600,
            requests_per_hour: 1000,
            max_requests_per_pass: 100,
            discover,
        })
    }

    /// # Errors
    /// Rejects zero limits, a Cloud quota above 1,000 or a per-pass budget exceeding the interval's quota.
    pub fn with_polling(
        mut self,
        interval_secs: u64,
        requests_per_hour: u64,
        max_requests_per_pass: u64,
    ) -> Result<Self, BitbucketError> {
        if interval_secs == 0
            || requests_per_hour == 0
            || max_requests_per_pass == 0
            || (self.edition == BitbucketEdition::Cloud && requests_per_hour > 1000)
            || u128::from(max_requests_per_pass) * 3600
                > u128::from(interval_secs) * u128::from(requests_per_hour)
        {
            return Err(BitbucketError::InvalidConfig(
                "polling interval and request budget must fit the hourly quota",
            ));
        }
        self.poll_interval_secs = interval_secs;
        self.requests_per_hour = requests_per_hour;
        self.max_requests_per_pass = max_requests_per_pass;
        Ok(self)
    }

    #[must_use]
    pub fn repositories(&self) -> &[RepositoryId] {
        &self.repositories
    }
    #[must_use]
    pub const fn edition(&self) -> BitbucketEdition {
        self.edition
    }
    #[must_use]
    pub const fn poll_interval_secs(&self) -> u64 {
        self.poll_interval_secs
    }
    #[must_use]
    pub const fn requests_per_hour(&self) -> u64 {
        self.requests_per_hour
    }
    #[must_use]
    pub const fn max_requests_per_pass(&self) -> u64 {
        self.max_requests_per_pass
    }

    pub(super) const fn discover(&self) -> bool {
        self.discover
    }
}
