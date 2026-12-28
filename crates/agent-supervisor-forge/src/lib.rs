mod bitbucket;
pub mod cleanup;
mod coding;
pub mod dispatch;
mod github;
pub mod priority;
mod review_withdrawal;

pub use agent_supervisor_store::planning::Evaluation;
pub use bitbucket::Bitbucket;
pub use coding::CodexAgent;
pub use github::Github;
pub use review_withdrawal::WithdrawReviewOutcome;

use std::collections::BTreeMap;

use agent_supervisor_config::{Permission, WorkflowConfig, WorkflowForge};
use agent_supervisor_domain::CommitSha;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone)]
pub struct Target {
    pub context: String,
    pub forge: WorkflowForge,
    pub repository: String,
    pub number: u64,
    pub bot: String,
}

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Forge evidence contains independent permission and protection predicates"
)]
pub struct Snapshot {
    pub head: CommitSha,
    pub bot: String,
    pub requested_reviewers: Vec<String>,
    pub reviewer_logins: BTreeMap<String, String>,
    pub open: bool,
    pub ci_green: bool,
    pub protections_satisfied: bool,
    pub additional_approver: bool,
    pub can_publish: bool,
    pub can_approve: bool,
    pub can_merge: bool,
    pub title: String,
    pub description: String,
    pub branch: String,
}

pub trait ForgePort {
    /// # Errors
    /// Refuses incomplete, inaccessible or malformed forge evidence.
    fn snapshot(&self, target: &Target) -> Result<Snapshot>;
    /// # Errors
    /// Reports an uncertain or rejected write; callers must reconcile before retrying.
    fn write(&self, target: &Target, permission: Permission, verdict: &Evaluation) -> Result<()>;

    /// Withdraws only the configured reviewer assignment when the forge provides a
    /// concurrency-safe single-reviewer removal contract.
    ///
    /// # Errors
    /// Reports a rejected or unconfirmed withdrawal attempt.
    fn withdraw_review_request(
        &self,
        _target: &Target,
        _reviewer_login: &str,
    ) -> Result<WithdrawReviewOutcome> {
        Ok(WithdrawReviewOutcome::Unsupported)
    }
}

pub trait CodingAgent {
    /// # Errors
    /// Returns review, fix, checkout, test or push failures without granting forge permissions.
    fn evaluate(
        &self,
        config: &WorkflowConfig,
        target: &Target,
        snapshot: &Snapshot,
    ) -> Result<Evaluation>;
}
