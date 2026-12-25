use std::{num::NonZeroU32, time::Duration};

use agent_supervisor_domain::Timestamp;
use agent_supervisor_store::{
    claims::{ClaimError, add_duration},
    store::{DecisionRecord, DecisionStatus},
};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SENT_ACK_TIMEOUT_SECS: u64 = 1800;
pub const DEFAULT_MAX_DELIVERY_ATTEMPTS: u32 = 3;

const DEFAULT_PROXIMITY_LINES: u32 = 3;
const DEFAULT_MAX_CACHED_WORKTREES: usize = 64;
const DEFAULT_MAX_PATHS_PER_WORKTREE: usize = 256;
const DEFAULT_MAX_HUNKS_PER_FILE: usize = 64;
const DEFAULT_MAX_PAIRS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionRetryPolicy {
    pub ack_timeout_secs: NonZeroU32,
    pub max_attempts: NonZeroU32,
}

impl Default for DecisionRetryPolicy {
    fn default() -> Self {
        Self {
            ack_timeout_secs: NonZeroU32::new(
                u32::try_from(DEFAULT_SENT_ACK_TIMEOUT_SECS).unwrap_or(u32::MAX),
            )
            .unwrap_or(NonZeroU32::MIN),
            max_attempts: NonZeroU32::new(DEFAULT_MAX_DELIVERY_ATTEMPTS).unwrap_or(NonZeroU32::MIN),
        }
    }
}

impl DecisionRetryPolicy {
    #[must_use]
    pub fn exhausted(self, decision: &DecisionRecord) -> bool {
        decision
            .transitions()
            .iter()
            .filter(|transition| transition.to() == DecisionStatus::Sent)
            .count()
            >= usize::try_from(self.max_attempts.get()).unwrap_or(usize::MAX)
    }

    /// Returns the next acknowledgement deadline, or no deadline once retries are exhausted.
    ///
    /// # Errors
    /// Returns an error if the timestamp cannot represent the configured deadline.
    pub fn retry_at(self, decision: &DecisionRecord) -> Result<Option<Timestamp>, ClaimError> {
        if self.exhausted(decision) || decision.status() != DecisionStatus::Sent {
            return Ok(None);
        }
        let sent_at = decision
            .transitions()
            .iter()
            .rev()
            .find(|transition| transition.to() == DecisionStatus::Sent)
            .map_or_else(|| decision.updated_at(), |transition| transition.at());
        Ok(Some(add_duration(
            sent_at,
            Duration::from_secs(u64::from(self.ack_timeout_secs.get())),
        )?))
    }
}

fn default_base_refs() -> Vec<String> {
    vec![
        "origin/main".to_owned(),
        "main".to_owned(),
        "origin/master".to_owned(),
        "master".to_owned(),
    ]
}

const fn default_proximity_lines() -> u32 {
    DEFAULT_PROXIMITY_LINES
}

const fn default_max_cached_worktrees() -> usize {
    DEFAULT_MAX_CACHED_WORKTREES
}

const fn default_max_paths_per_worktree() -> usize {
    DEFAULT_MAX_PATHS_PER_WORKTREE
}

const fn default_max_hunks_per_file() -> usize {
    DEFAULT_MAX_HUNKS_PER_FILE
}

const fn default_max_pairs() -> usize {
    DEFAULT_MAX_PAIRS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreeOverlapConfig {
    pub enabled: bool,
    #[serde(default = "default_base_refs")]
    pub base_refs: Vec<String>,
    #[serde(default = "default_proximity_lines")]
    pub proximity_lines: u32,
    #[serde(default = "default_max_cached_worktrees")]
    pub max_cached_worktrees: usize,
    #[serde(default = "default_max_paths_per_worktree")]
    pub max_paths_per_worktree: usize,
    #[serde(default = "default_max_hunks_per_file")]
    pub max_hunks_per_file: usize,
    #[serde(default = "default_max_pairs")]
    pub max_pairs: usize,
}

impl Default for WorktreeOverlapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_refs: default_base_refs(),
            proximity_lines: DEFAULT_PROXIMITY_LINES,
            max_cached_worktrees: DEFAULT_MAX_CACHED_WORKTREES,
            max_paths_per_worktree: DEFAULT_MAX_PATHS_PER_WORKTREE,
            max_hunks_per_file: DEFAULT_MAX_HUNKS_PER_FILE,
            max_pairs: DEFAULT_MAX_PAIRS,
        }
    }
}

impl WorktreeOverlapConfig {
    /// Validates worktree overlap bounds and candidate base reference names.
    ///
    /// # Errors
    /// Returns a diagnostic message when any bound is zero or a base ref is malformed.
    pub fn validate(&self) -> Result<(), String> {
        if self.base_refs.is_empty() {
            return Err("worktree_overlaps.base_refs must not be empty".to_owned());
        }
        for base_ref in &self.base_refs {
            let trimmed = base_ref.trim();
            if trimmed.is_empty()
                || trimmed != base_ref
                || trimmed.starts_with('-')
                || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ')
            {
                return Err(format!(
                    "worktree_overlaps.base_refs contains invalid reference `{base_ref}`"
                ));
            }
        }
        if self.max_cached_worktrees == 0
            || self.max_paths_per_worktree == 0
            || self.max_hunks_per_file == 0
            || self.max_pairs == 0
        {
            return Err("worktree_overlaps bounds must be >= 1".to_owned());
        }
        Ok(())
    }
}
