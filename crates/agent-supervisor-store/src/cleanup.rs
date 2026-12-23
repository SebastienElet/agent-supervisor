use agent_supervisor_domain::{CommitSha, Forge, PullRequestNumber, RepositoryId, Timestamp};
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
        if !self.events.iter().any(|event| event.outcome == outcome) {
            self.events.push(CleanupEvent {
                at: now.clone(),
                outcome: outcome.to_owned(),
            });
        }
    }
}
