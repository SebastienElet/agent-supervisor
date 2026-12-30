use agent_supervisor_domain::{
    CommitSha, EventId, Forge, HerdrId, PullRequestKey, PullRequestNumber, RepositoryId, Timestamp,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupEvent {
    pub at: Timestamp,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupRecord {
    pub repository: RepositoryId,
    pub number: PullRequestNumber,
    pub target: Option<Target>,
    pub complete: bool,
    pub events: Vec<CleanupEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub root: PathBuf,
    pub remote: String,
    pub checkout: PathBuf,
    pub workspace: String,
    pub branch: String,
    pub head: CommitSha,
    pub merge: CommitSha,
}

impl CleanupRecord {
    #[must_use]
    pub fn confirmed_merge(&self) -> Option<agent_supervisor_domain::PullRequestKey> {
        self.target.as_ref().map(|_| {
            agent_supervisor_domain::PullRequestKey::new(
                Forge::Github,
                self.repository.clone(),
                self.number,
            )
        })
    }

    pub fn event(&mut self, now: &Timestamp, outcome: &str) {
        if self
            .events
            .last()
            .is_some_and(|event| event.outcome == outcome)
        {
            return;
        }
        self.events.retain(|event| event.outcome != outcome);
        self.events.push(CleanupEvent {
            at: now.clone(),
            outcome: outcome.to_owned(),
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLaunch {
    pub workspace: HerdrId,
    pub root_pane: HerdrId,
    pub checkout: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_agent_name: Option<String>,
    pub repository: RepositoryId,
    pub forge: Forge,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedExecution {
    pub decision_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_completion: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<crate::planning::CompletionConfirmation>,
}

impl RetainedExecution {
    pub(crate) fn valid_binding(&self, work: &str, updated_at: &Timestamp) -> bool {
        let valid_completion = self.completion.as_ref().is_none_or(|completion| {
            &completion.observed_at <= updated_at
                && Some(completion.completion_seq) > self.before_completion
        });
        !work.trim().is_empty()
            && crate::store::DecisionId::parse(&self.decision_id).is_ok()
            && valid_completion
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupRevisionResolutionKind {
    Rerun,
    Delivered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupRevisionResolution {
    pub decision_id: crate::store::DecisionId,
    pub resolution: CleanupRevisionResolutionKind,
    pub resolved_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCleanup {
    pub work_id: String,
    pub launch: Option<WorkspaceLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_event: Option<EventId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained: Option<RetainedExecution>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_recovery_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_resolution: Option<CleanupRevisionResolution>,
    pub request: Option<CloseRequest>,
    pub closed: bool,
    pub events: Vec<CleanupEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseRequest {
    pub reason: String,
    pub merged_pull_request: Option<PullRequestKey>,
}

impl SessionCleanup {
    #[must_use]
    pub fn blocks_ticket_start(&self) -> bool {
        if self
            .request
            .as_ref()
            .is_some_and(|request| request.reason == "review_stopped")
            || self.revision_resolution.as_ref().is_some_and(|resolution| {
                resolution.resolution == CleanupRevisionResolutionKind::Rerun
            })
        {
            return false;
        }
        if !self.closed {
            return self.request.is_some();
        }
        self.request.as_ref().is_none_or(|request| {
            !matches!(
                request.reason.as_str(),
                "delivered_without_pr" | "ticket_in_review"
            )
        })
    }

    #[must_use]
    pub fn requires_publication_check(&self) -> bool {
        self.closed
            && !self.work_id.starts_with("pr:")
            && self
                .request
                .as_ref()
                .is_some_and(|request| request.reason == "pull_request_ready")
    }

    #[must_use]
    pub const fn new(work_id: String, launch: Option<WorkspaceLaunch>) -> Self {
        Self {
            work_id,
            launch,
            delivered_event: None,
            retained: None,
            legacy_recovery_blocked: false,
            revision_resolution: None,
            request: None,
            closed: false,
            events: Vec::new(),
        }
    }

    pub fn event(&mut self, now: &Timestamp, outcome: String) {
        if self
            .events
            .last()
            .is_some_and(|event| event.outcome == outcome)
        {
            return;
        }
        self.events.retain(|event| event.outcome != outcome);
        self.events.push(CleanupEvent {
            at: now.clone(),
            outcome,
        });
    }
}
