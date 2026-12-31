mod bitbucket;
mod github;
mod linear;
pub(crate) mod merge_queue;
pub(crate) mod review_verdict;

use agent_supervisor_domain::RepositoryId;
use serde_json::Value;

use crate::{Result, WithdrawReviewOutcome};

pub use bitbucket::BitbucketDispatchAdapter;
pub use github::GithubDispatchAdapter;
pub use linear::LinearDispatchAdapter;
pub use merge_queue::{ApprovedMergeQueueState, MergeQueueStatus, approved_merge_queue_state};
pub use review_verdict::{ReviewVerdict, bitbucket_comments_page_verdict, review_verdict};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReviewerAssignment {
    pub aliases: Vec<String>,
    pub withdraw_login: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestReviewersSnapshot {
    pub head_ref_oid: Option<String>,
    pub base_ref_name: Option<String>,
    pub author: Option<String>,
    pub is_open: bool,
    pub is_draft: bool,
    pub reviewers: Option<Vec<DispatchReviewerAssignment>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPullRequest {
    pub number: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub url: Option<String>,
    pub head_ref_oid: Option<String>,
    pub head_ref_name: Option<String>,
    pub base_ref_name: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchIssue {
    pub title: Option<String>,
    pub body: Option<String>,
    pub body_text: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRunEvidence {
    pub key: Option<String>,
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
    pub evidence: String,
}

pub trait DispatchForgePort {
    /// # Errors
    /// Returns an error if reading pull request details fails.
    fn view_pull_request(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<DispatchPullRequest>;

    /// # Errors
    /// Returns an error if reading issue details fails.
    fn view_issue(&self, repository: &RepositoryId, number: &str) -> Result<DispatchIssue>;

    /// # Errors
    /// Returns an error if reading the current pull request head fails.
    fn view_pull_request_head(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<Option<String>>;

    /// # Errors
    /// Returns an error if reading the live pull request head and reviewer assignments fails.
    fn view_pull_request_reviewers(
        &self,
        repository: &RepositoryId,
        number: u64,
    ) -> Result<PullRequestReviewersSnapshot>;

    /// Withdraws only the configured reviewer assignment when the forge provides a
    /// concurrency-safe single-reviewer removal contract.
    ///
    /// # Errors
    /// Returns an error if a supported withdrawal attempt fails or is unconfirmed.
    fn withdraw_review_request(
        &self,
        repository: &RepositoryId,
        number: u64,
        reviewer_login: &str,
    ) -> Result<WithdrawReviewOutcome>;

    /// # Errors
    /// Returns an error if reading check-run evidence fails.
    fn view_check_run(
        &self,
        repository: &RepositoryId,
        head_sha: &str,
        check_id: &str,
    ) -> Result<CheckRunEvidence>;

    /// # Errors
    /// Returns an error if fetching failed CI logs fails.
    fn view_failed_check_logs(
        &self,
        repository: &RepositoryId,
        check_id: &str,
        details_url: Option<&str>,
    ) -> Result<Option<String>>;
}

pub trait DispatchLinearPort {
    /// # Errors
    /// Returns an error if reading Linear issue details fails.
    fn view_issue(&self, identifier: &str) -> Result<DispatchIssue>;
}

pub(super) fn string_or_u64(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|value| value.to_string()))
}
