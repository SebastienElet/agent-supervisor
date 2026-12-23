use std::{collections::BTreeMap, num::NonZeroU32};

use agent_supervisor_domain::{HerdrId, NativeEventId, SafeErrorClass, SessionId, Timestamp};
use serde::{Deserialize, Serialize};

use crate::{
    incidents::{FixLead, Publication},
    store::StoreError,
};

pub const DEFAULT_REPEATED_FAILURE_THRESHOLD: u32 = 3;
pub const MIN_REPEATED_FAILURE_THRESHOLD: u32 = 2;
pub const MAX_REPEATED_FAILURE_THRESHOLD: u32 = 64;

pub const DEFAULT_OSCILLATION_CYCLES: u32 = 2;
pub const MIN_OSCILLATION_CYCLES: u32 = 2;
pub const MAX_OSCILLATION_CYCLES: u32 = 16;

pub const DEFAULT_MAX_HISTORY_PER_ATTEMPT: usize = 32;
pub const MIN_MAX_HISTORY_PER_ATTEMPT: usize = 4;
pub const MAX_ALLOWED_HISTORY_PER_ATTEMPT: usize = 256;

pub const DEFAULT_MAX_TRACKED_ATTEMPTS: usize = 64;
pub const MAX_ALLOWED_TRACKED_ATTEMPTS: usize = 512;

const fn default_repeated_failure_threshold() -> u32 {
    DEFAULT_REPEATED_FAILURE_THRESHOLD
}

const fn default_oscillation_cycles() -> u32 {
    DEFAULT_OSCILLATION_CYCLES
}

const fn default_max_history_per_attempt() -> usize {
    DEFAULT_MAX_HISTORY_PER_ATTEMPT
}

const fn default_max_tracked_attempts() -> usize {
    DEFAULT_MAX_TRACKED_ATTEMPTS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopDetectionConfig {
    pub enabled: bool,
    #[serde(default = "default_repeated_failure_threshold")]
    pub repeated_failure_threshold: u32,
    #[serde(default = "default_oscillation_cycles")]
    pub oscillation_cycles: u32,
    #[serde(default = "default_max_history_per_attempt")]
    pub max_history_per_attempt: usize,
    #[serde(default = "default_max_tracked_attempts")]
    pub max_tracked_attempts: usize,
}

impl Default for LoopDetectionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            repeated_failure_threshold: DEFAULT_REPEATED_FAILURE_THRESHOLD,
            oscillation_cycles: DEFAULT_OSCILLATION_CYCLES,
            max_history_per_attempt: DEFAULT_MAX_HISTORY_PER_ATTEMPT,
            max_tracked_attempts: DEFAULT_MAX_TRACKED_ATTEMPTS,
        }
    }
}

impl LoopDetectionConfig {
    /// Validates loop detection thresholds and per-attempt history bounds.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidField`] if any threshold or bound is out of range or
    /// `max_history_per_attempt` cannot hold the configured detection windows.
    pub const fn validate(self) -> Result<(), StoreError> {
        if self.repeated_failure_threshold < MIN_REPEATED_FAILURE_THRESHOLD
            || self.repeated_failure_threshold > MAX_REPEATED_FAILURE_THRESHOLD
        {
            return Err(StoreError::InvalidField {
                field: "loop_detection.repeated_failure_threshold",
                reason: "must be between 2 and 64",
            });
        }
        if self.oscillation_cycles < MIN_OSCILLATION_CYCLES
            || self.oscillation_cycles > MAX_OSCILLATION_CYCLES
        {
            return Err(StoreError::InvalidField {
                field: "loop_detection.oscillation_cycles",
                reason: "must be between 2 and 16",
            });
        }
        if self.max_history_per_attempt < MIN_MAX_HISTORY_PER_ATTEMPT
            || self.max_history_per_attempt > MAX_ALLOWED_HISTORY_PER_ATTEMPT
        {
            return Err(StoreError::InvalidField {
                field: "loop_detection.max_history_per_attempt",
                reason: "must be between 4 and 256",
            });
        }
        let min_for_failures = self.repeated_failure_threshold as usize;
        let min_for_oscillation = (self.oscillation_cycles as usize).saturating_mul(2);
        if self.max_history_per_attempt < min_for_failures
            || self.max_history_per_attempt < min_for_oscillation
        {
            return Err(StoreError::InvalidField {
                field: "loop_detection.max_history_per_attempt",
                reason: "must be >= repeated_failure_threshold and >= 2 * oscillation_cycles",
            });
        }
        if self.max_tracked_attempts == 0
            || self.max_tracked_attempts > MAX_ALLOWED_TRACKED_ATTEMPTS
        {
            return Err(StoreError::InvalidField {
                field: "loop_detection.max_tracked_attempts",
                reason: "must be between 1 and 512",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopWarningKind {
    RepeatedToolFailure,
    OscillatingDiff,
}

impl LoopWarningKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RepeatedToolFailure => "repeated_tool_failure",
            Self::OscillatingDiff => "oscillating_diff",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RepeatedToolFailure => "repeated tool failure",
            Self::OscillatingDiff => "oscillating diff",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedIncidentLink {
    pub incident_id: String,
    pub fingerprint: String,
    pub publication: Publication,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<FixLead>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureEvidence {
    pub event_id: NativeEventId,
    pub error_class: SafeErrorClass,
    pub timestamp: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffFingerprintSample {
    pub fingerprint: String,
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopWarning {
    pub episode_id: String,
    pub subject_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<HerdrId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<HerdrId>,
    pub attempt: NonZeroU32,
    pub kind: LoopWarningKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_class: Option<SafeErrorClass>,
    pub count: u32,
    pub threshold: u32,
    #[serde(default)]
    pub transitions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternating_fingerprints: Option<[String; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_fingerprints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_event_ids: Vec<NativeEventId>,
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_incident: Option<ConfirmedIncidentLink>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopDetectionCounters {
    pub episodes_emitted: u64,
    pub resets_on_progress: u64,
    pub resets_on_new_attempt: u64,
    pub suppressed_provider_outages: u64,
    pub suppressed_normal_waits: u64,
    pub unreadable_worktrees: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptLoopState {
    pub subject_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<HerdrId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<HerdrId>,
    pub attempt: NonZeroU32,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_head_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen_head_oids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_completion_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pr_head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen_passing_ci: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diff_history: Vec<DiffFingerprintSample>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_window: Vec<FailureEvidence>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub failure_counts: BTreeMap<SafeErrorClass, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_warnings: Vec<LoopWarning>,
    #[serde(default)]
    pub episode_seq: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopDetectionState {
    pub attempts: BTreeMap<String, AttemptLoopState>,
    pub counters: LoopDetectionCounters,
}

impl LoopDetectionState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            attempts: BTreeMap::new(),
            counters: LoopDetectionCounters {
                episodes_emitted: 0,
                resets_on_progress: 0,
                resets_on_new_attempt: 0,
                suppressed_provider_outages: 0,
                suppressed_normal_waits: 0,
                unreadable_worktrees: 0,
            },
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.attempts.is_empty() && self.counters == LoopDetectionCounters::default()
    }

    /// Validates persisted loop-detection bounds and timestamp invariants.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] if persisted state violates schema invariants.
    pub fn validate(&self, updated_at: &Timestamp) -> Result<(), StoreError> {
        if self.attempts.len() > MAX_ALLOWED_TRACKED_ATTEMPTS {
            return Err(StoreError::InvalidCombination {
                reason: "persisted loop detection attempts exceed maximum bound",
            });
        }
        for (key, attempt) in &self.attempts {
            if key != &attempt.subject_key {
                return Err(StoreError::InvalidCombination {
                    reason: "loop detection attempt map key must match subject_key",
                });
            }
            if &attempt.updated_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "loop detection attempt timestamp cannot exceed machine state timestamp",
                });
            }
            if attempt.diff_history.len() > MAX_ALLOWED_HISTORY_PER_ATTEMPT
                || attempt.seen_head_oids.len() > MAX_ALLOWED_HISTORY_PER_ATTEMPT
                || attempt.seen_passing_ci.len() > MAX_ALLOWED_HISTORY_PER_ATTEMPT
                || attempt.failure_window.len() > MAX_ALLOWED_HISTORY_PER_ATTEMPT
                || attempt.active_warnings.len() > MAX_ALLOWED_HISTORY_PER_ATTEMPT
            {
                return Err(StoreError::InvalidCombination {
                    reason: "persisted per-attempt loop history exceeds maximum bound",
                });
            }
            for warning in &attempt.active_warnings {
                if &warning.first_seen > updated_at
                    || &warning.last_seen > updated_at
                    || warning.first_seen > warning.last_seen
                {
                    return Err(StoreError::InvalidCombination {
                        reason: "loop warning timestamps are out of order or exceed state timestamp",
                    });
                }
            }
        }
        Ok(())
    }

    pub fn evict_to(&mut self, max_tracked_attempts: usize) {
        if self.attempts.len() <= max_tracked_attempts {
            return;
        }
        let overflow = self.attempts.len().saturating_sub(max_tracked_attempts);
        let mut ordered: Vec<(bool, Timestamp, String)> = self
            .attempts
            .iter()
            .map(|(key, attempt)| {
                (
                    !attempt.active_warnings.is_empty(),
                    attempt.updated_at.clone(),
                    key.clone(),
                )
            })
            .collect();
        ordered.sort();
        for (_, _, key) in ordered.into_iter().take(overflow) {
            self.attempts.remove(&key);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopDetectionReport {
    pub enabled: bool,
    pub tracked_attempts: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_warnings: Vec<LoopWarning>,
    pub counters: LoopDetectionCounters,
}
