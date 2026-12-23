use super::{ActionMarker, ClaimLease, ClaimToken, MarkedPullRequestMerge, MergeMethod};
use agent_supervisor_domain::{CommitSha, PullRequestNumber, RepositoryId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedClaim {
    lease: ClaimLease,
}

impl AuthorizedClaim {
    #[must_use]
    pub const fn new(lease: ClaimLease) -> Self {
        Self { lease }
    }

    #[must_use]
    pub const fn lease(&self) -> &ClaimLease {
        &self.lease
    }

    #[must_use]
    pub fn token(&self) -> ClaimToken {
        self.lease.token()
    }

    #[must_use]
    pub fn marker(&self) -> ActionMarker {
        self.lease.marker()
    }

    #[must_use]
    pub fn workspace_marker(&self) -> String {
        self.marker().render_token()
    }

    #[must_use]
    pub fn mark_comment(&self, body: &str) -> String {
        self.marker().append_to_comment(body)
    }

    #[must_use]
    pub fn pr_merge_command(
        &self,
        repository: RepositoryId,
        pull_request: PullRequestNumber,
        head_sha: CommitSha,
        method: Option<MergeMethod>,
        body: Option<&str>,
    ) -> MarkedPullRequestMerge {
        MarkedPullRequestMerge::new(
            repository,
            pull_request,
            head_sha,
            method,
            body,
            self.marker(),
        )
    }
}
