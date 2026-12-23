mod aggregate;
mod model;
mod observe;
mod report;
mod summary;

pub use model::{
    AttemptObservation, AttemptOutcome, AttemptRecord, FirstCiOutcome, HumanInterventionKind,
    ProfileAttribution, TaskClass, TaskObservation, TaskOutcome, TaskRecord,
};
pub use report::{
    AttemptSummary, AutonomousOutcomeMetrics, ComparableWorkload, DenominatorDocumentation,
    ElapsedSummary, MissingCoverageSummary, MixedProfileAggregates, ObservationWindow,
    PendingWorkSummary, SampleSizeSummary, StepAttemptAggregate, TaskOutcomeAggregate,
    TokenUsageStatus, TokenUsageSummary,
};

use std::collections::BTreeMap;

use agent_supervisor_domain::Timestamp;
use serde::{Deserialize, Serialize};

use crate::store::StoreError;

pub const DEFAULT_WINDOW_SECS: u64 = 30 * 24 * 60 * 60;
pub const MIN_WINDOW_SECS: u64 = 60;
pub const MAX_WINDOW_SECS: u64 = 365 * 24 * 60 * 60;

pub const DEFAULT_ABANDONED_AFTER_SECS: u64 = 7 * 24 * 60 * 60;
pub const MIN_ABANDONED_AFTER_SECS: u64 = 60;
pub const MAX_ABANDONED_AFTER_SECS: u64 = 365 * 24 * 60 * 60;

pub const DEFAULT_MAX_TASKS: usize = 512;
pub const MAX_ALLOWED_TASKS: usize = 4096;

pub const DEFAULT_MAX_ATTEMPTS_PER_TASK: usize = 32;
pub const MAX_ALLOWED_ATTEMPTS_PER_TASK: usize = 256;

const fn default_window_secs() -> u64 {
    DEFAULT_WINDOW_SECS
}

const fn default_abandoned_after_secs() -> u64 {
    DEFAULT_ABANDONED_AFTER_SECS
}

const fn default_max_tasks() -> usize {
    DEFAULT_MAX_TASKS
}

const fn default_max_attempts_per_task() -> usize {
    DEFAULT_MAX_ATTEMPTS_PER_TASK
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutcomeMetricsConfig {
    pub enabled: bool,
    #[serde(default = "default_window_secs")]
    pub window_secs: u64,
    #[serde(default = "default_abandoned_after_secs")]
    pub abandoned_after_secs: u64,
    #[serde(default = "default_max_tasks")]
    pub max_tasks: usize,
    #[serde(default = "default_max_attempts_per_task")]
    pub max_attempts_per_task: usize,
}

impl Default for OutcomeMetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            window_secs: DEFAULT_WINDOW_SECS,
            abandoned_after_secs: DEFAULT_ABANDONED_AFTER_SECS,
            max_tasks: DEFAULT_MAX_TASKS,
            max_attempts_per_task: DEFAULT_MAX_ATTEMPTS_PER_TASK,
        }
    }
}

impl OutcomeMetricsConfig {
    /// Validates opt-in outcome metrics retention and abandonment bounds.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidField`] when any configured bound is outside its valid range.
    pub const fn validate(self) -> Result<(), StoreError> {
        if self.window_secs < MIN_WINDOW_SECS || self.window_secs > MAX_WINDOW_SECS {
            return Err(StoreError::InvalidField {
                field: "outcome_metrics.window_secs",
                reason: "must be between 60 and 31536000 seconds",
            });
        }
        if self.abandoned_after_secs < MIN_ABANDONED_AFTER_SECS
            || self.abandoned_after_secs > MAX_ABANDONED_AFTER_SECS
        {
            return Err(StoreError::InvalidField {
                field: "outcome_metrics.abandoned_after_secs",
                reason: "must be between 60 and 31536000 seconds",
            });
        }
        if self.max_tasks == 0 || self.max_tasks > MAX_ALLOWED_TASKS {
            return Err(StoreError::InvalidField {
                field: "outcome_metrics.max_tasks",
                reason: "must be between 1 and 4096",
            });
        }
        if self.max_attempts_per_task == 0
            || self.max_attempts_per_task > MAX_ALLOWED_ATTEMPTS_PER_TASK
        {
            return Err(StoreError::InvalidField {
                field: "outcome_metrics.max_attempts_per_task",
                reason: "must be between 1 and 256",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutcomeMetricsState {
    pub enabled: bool,
    #[serde(default = "default_window_secs")]
    pub window_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_started_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_observed_at: Option<Timestamp>,
    pub tasks: BTreeMap<String, TaskRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pr_to_task: BTreeMap<String, String>,
    pub partial_read_passes: u64,
    pub evicted_tasks: u64,
}

impl Default for OutcomeMetricsState {
    fn default() -> Self {
        Self::empty()
    }
}

impl OutcomeMetricsState {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            enabled: false,
            window_secs: DEFAULT_WINDOW_SECS,
            window_started_at: None,
            last_observed_at: None,
            tasks: BTreeMap::new(),
            pr_to_task: BTreeMap::new(),
            partial_read_passes: 0,
            evicted_tasks: 0,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && self.window_started_at.is_none()
            && self.last_observed_at.is_none()
            && self.tasks.is_empty()
            && self.pr_to_task.is_empty()
            && self.partial_read_passes == 0
            && self.evicted_tasks == 0
    }

    /// Validates persisted outcome metrics bounds and timestamp ordering against `updated_at`.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] when persisted bounds or timestamps are invalid.
    pub fn validate(&self, updated_at: &Timestamp) -> Result<(), StoreError> {
        if self.window_secs < MIN_WINDOW_SECS || self.window_secs > MAX_WINDOW_SECS {
            return Err(StoreError::InvalidCombination {
                reason: "persisted outcome_metrics.window_secs is out of bounds",
            });
        }
        if self.tasks.len() > MAX_ALLOWED_TASKS {
            return Err(StoreError::InvalidCombination {
                reason: "persisted outcome_metrics tasks exceed maximum bound",
            });
        }
        if self
            .window_started_at
            .as_ref()
            .is_some_and(|ts| ts > updated_at)
            || self
                .last_observed_at
                .as_ref()
                .is_some_and(|ts| ts > updated_at)
        {
            return Err(StoreError::InvalidCombination {
                reason: "outcome_metrics observation window exceeds machine state timestamp",
            });
        }
        for (key, task) in &self.tasks {
            if key != &task.task_id {
                return Err(StoreError::InvalidCombination {
                    reason: "outcome_metrics task map key must match task_id",
                });
            }
            if task.first_observed_at > task.last_observed_at
                || &task.last_observed_at > updated_at
                || task
                    .terminal_at
                    .as_ref()
                    .is_some_and(|ts| ts < &task.first_observed_at || ts > updated_at)
            {
                return Err(StoreError::InvalidCombination {
                    reason: "outcome_metrics task timestamps are out of order or exceed state timestamp",
                });
            }
            if task.attempts.len() > MAX_ALLOWED_ATTEMPTS_PER_TASK {
                return Err(StoreError::InvalidCombination {
                    reason: "outcome_metrics attempts per task exceed maximum bound",
                });
            }
            for (attempt_key, attempt) in &task.attempts {
                if attempt_key != &attempt.attempt_id {
                    return Err(StoreError::InvalidCombination {
                        reason: "outcome_metrics attempt map key must match attempt_id",
                    });
                }
                if attempt.started_at > attempt.last_seen_at
                    || &attempt.last_seen_at > updated_at
                    || attempt
                        .ended_at
                        .as_ref()
                        .is_some_and(|ts| ts < &attempt.started_at || ts > updated_at)
                {
                    return Err(StoreError::InvalidCombination {
                        reason: "outcome_metrics attempt timestamps are out of order or exceed state timestamp",
                    });
                }
                if let Some(usage) = attempt.token_usage
                    && usage.validate().is_err()
                {
                    return Err(StoreError::InvalidCombination {
                        reason: "outcome_metrics persisted token usage is inconsistent",
                    });
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn resolve_task_for_pr(&self, pr_key: &str) -> Option<&str> {
        self.pr_to_task.get(pr_key).map(String::as_str)
    }
}

#[must_use]
pub fn is_valid_semver(raw: &str) -> bool {
    let mut parts = raw.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if a.parse::<u64>().is_ok() && b.parse::<u64>().is_ok() && c.parse::<u64>().is_ok()
    )
}
