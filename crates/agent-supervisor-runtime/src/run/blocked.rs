mod progress;
pub use progress::{
    CiProgress, HerdrProgress, PrProgress, ProgressSnapshot, ReviewProgress, WorkKey,
    WorkObservation,
};
mod persistence;
pub use persistence::{blocked_state_path, read_blocked_state};
pub(super) use persistence::{load_blocked_state, save_blocked_state};
mod scope;
pub use scope::{
    BlockedScope, parse_issue_repository, parse_work_repository, resolve_agent_repository,
};
mod pass;
pub(super) use pass::{BlockedPassContext, baseline_state, evaluate_pass_and_apply_obsoletions};

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{Timestamp, sha256};
use agent_supervisor_store::{
    claims::{Clock, add_duration},
    store::{DecisionId, DecisionRecord, DecisionStatus, RunMode, StoreError},
};

use super::{DegradedScopes, RunError, should_reevaluate_decision};

pub const DEFAULT_BLOCKED_THRESHOLD_SECS: u64 = 3 * 60 * 60;
pub const DEFAULT_BLOCKED_THRESHOLD: Duration = Duration::from_secs(DEFAULT_BLOCKED_THRESHOLD_SECS);
pub const KIND_DECLARED_BLOCKED: &str = "declared_blocked";
pub const BLOCKED_STATE_SCHEMA_VERSION: u32 = 1;
pub const BLOCKED_STATE_FILE_NAME: &str = "blocked.json";

const DIGEST_HEX_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockedConfig {
    threshold: Duration,
}

impl Default for BlockedConfig {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_BLOCKED_THRESHOLD,
        }
    }
}

impl BlockedConfig {
    /// Creates a validated declared-blocked threshold configuration.
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `threshold` is zero.
    pub const fn new(threshold: Duration) -> Result<Self, RunError> {
        if threshold.is_zero() {
            return Err(RunError::InvalidConfig {
                reason: "blocked threshold must be > 0",
            });
        }
        Ok(Self { threshold })
    }

    /// Creates a validated declared-blocked threshold configuration from seconds.
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `secs` is zero.
    pub const fn from_secs(secs: u64) -> Result<Self, RunError> {
        Self::new(Duration::from_secs(secs))
    }

    #[must_use]
    pub const fn threshold(self) -> Duration {
        self.threshold
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackedWork {
    pub progress: ProgressSnapshot,
    pub last_progress_at: Timestamp,
    pub declared_decision_id: Option<DecisionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockedTrackerStateInput {
    pub schema_version: u32,
    pub mode: RunMode,
    pub updated_at: Timestamp,
    pub works: BTreeMap<WorkKey, TrackedWork>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "BlockedTrackerStateInput")]
pub struct BlockedTrackerState {
    schema_version: u32,
    mode: RunMode,
    updated_at: Timestamp,
    works: BTreeMap<WorkKey, TrackedWork>,
}

impl BlockedTrackerState {
    #[must_use]
    pub const fn empty(mode: RunMode, updated_at: Timestamp) -> Self {
        Self {
            schema_version: BLOCKED_STATE_SCHEMA_VERSION,
            mode,
            updated_at,
            works: BTreeMap::new(),
        }
    }

    /// Validates and constructs a [`BlockedTrackerState`] from raw persisted fields.
    ///
    /// # Errors
    /// Returns [`StoreError`] if `schema_version` is unsupported, any tracked work item has
    /// inconsistent signals or timestamps, or two work items reference the same decision ID.
    pub fn new(input: BlockedTrackerStateInput) -> Result<Self, StoreError> {
        if input.schema_version != BLOCKED_STATE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: input.schema_version,
                expected: BLOCKED_STATE_SCHEMA_VERSION,
            });
        }
        let mut seen_decisions = BTreeSet::new();
        for (key, tracked) in &input.works {
            if tracked.progress.herdr.is_none() && tracked.progress.pr.is_none() {
                return Err(StoreError::InvalidCombination {
                    reason: "tracked work must have at least one progress signal",
                });
            }
            match key {
                WorkKey::PullRequest(_) if tracked.progress.pr.is_none() => {
                    return Err(StoreError::InvalidCombination {
                        reason: "pull request work key requires pull request progress",
                    });
                }
                WorkKey::HerdrAgent(_) if tracked.progress.herdr.is_none() => {
                    return Err(StoreError::InvalidCombination {
                        reason: "herdr agent work key requires herdr progress",
                    });
                }
                WorkKey::PullRequest(_) | WorkKey::HerdrAgent(_) => {}
            }
            if tracked.last_progress_at > input.updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "tracked work last_progress_at cannot exceed blocked state updated_at",
                });
            }
            if let Some(decision_id) = &tracked.declared_decision_id
                && !seen_decisions.insert(decision_id)
            {
                return Err(StoreError::DuplicateDecision {
                    id: decision_id.to_string(),
                });
            }
        }
        Ok(Self {
            schema_version: input.schema_version,
            mode: input.mode,
            updated_at: input.updated_at,
            works: input.works,
        })
    }

    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub const fn mode(&self) -> RunMode {
        self.mode
    }

    #[must_use]
    pub const fn updated_at(&self) -> &Timestamp {
        &self.updated_at
    }

    #[must_use]
    pub const fn works(&self) -> &BTreeMap<WorkKey, TrackedWork> {
        &self.works
    }

    pub(super) fn restore_herdr_tracked_decision(
        &mut self,
        key: WorkKey,
        progress: ProgressSnapshot,
        last_progress_at: Timestamp,
        decision_id: DecisionId,
    ) {
        if self.works.contains_key(&key)
            || self
                .works
                .values()
                .any(|tracked| tracked.declared_decision_id.as_ref() == Some(&decision_id))
        {
            return;
        }
        self.works.insert(
            key,
            TrackedWork {
                progress,
                last_progress_at,
                declared_decision_id: Some(decision_id),
            },
        );
    }

    /// Seeds the initial baseline observations at `now` with zero blocked decisions.
    ///
    /// # Errors
    /// Returns [`RunError::InvalidConfig`] if `observations` contains duplicate work keys or
    /// empty progress/events.
    pub fn seed_baseline(
        &mut self,
        now: Timestamp,
        observations: Vec<WorkObservation>,
    ) -> Result<(), RunError> {
        let indexed = index_observations(observations)?;
        self.works.clear();
        for (key, obs) in indexed {
            self.works.insert(
                key,
                TrackedWork {
                    progress: obs.progress,
                    last_progress_at: now.clone(),
                    declared_decision_id: None,
                },
            );
        }
        self.updated_at = now;
        Ok(())
    }

    /// Evaluates current observations at `now` against `config` and updates tracked progress.
    ///
    /// # Errors
    /// Returns [`RunError`] on clock regression, duplicate or malformed observations, threshold
    /// timestamp overflow, or decision construction failure.
    pub fn evaluate_observations<FDeferred, FStatus>(
        &mut self,
        now: Timestamp,
        config: BlockedConfig,
        observations: Vec<WorkObservation>,
        is_deferred: FDeferred,
        existing_decision_status: FStatus,
    ) -> Result<BlockedEvaluation, RunError>
    where
        FDeferred: Fn(&WorkKey) -> bool,
        FStatus: Fn(&DecisionId) -> Option<DecisionStatus>,
    {
        if now < self.updated_at {
            return Err(RunError::ClockRegression {
                previous: self.updated_at.clone(),
                current: now,
            });
        }

        let observed = index_observations(observations)?;
        let mut new_decisions = Vec::new();
        let mut obsolete_decisions = Vec::new();

        let vanished_keys: Vec<WorkKey> = self
            .works
            .keys()
            .filter(|key| !observed.contains_key(*key) && !is_deferred(key))
            .cloned()
            .collect();
        for key in vanished_keys {
            if let Some(removed) = self.works.remove(&key)
                && let Some(decision_id) = removed.declared_decision_id
            {
                obsolete_decisions.push((
                    decision_id,
                    format!("work item `{key}` is no longer active"),
                ));
            }
        }

        for (key, obs) in observed {
            if is_deferred(&key) {
                continue;
            }
            self.works
                .entry(key.clone())
                .or_insert_with(|| TrackedWork {
                    progress: obs.progress.clone(),
                    last_progress_at: now.clone(),
                    declared_decision_id: None,
                });
            if let Some(entry) = self.works.get_mut(&key) {
                if now < entry.last_progress_at {
                    return Err(RunError::ClockRegression {
                        previous: entry.last_progress_at.clone(),
                        current: now,
                    });
                }
                if entry.progress != obs.progress {
                    entry.progress = obs.progress;
                    entry.last_progress_at = now.clone();
                    if let Some(old_id) = entry.declared_decision_id.take() {
                        obsolete_decisions
                            .push((old_id, format!("work item `{key}` made progress")));
                    }
                    if !entry.progress.reported_blocked() {
                        continue;
                    }
                }

                let deadline =
                    add_duration(&entry.last_progress_at, config.threshold()).map_err(|_| {
                        RunError::InvalidConfig {
                            reason: "blocked threshold overflows timestamp range",
                        }
                    })?;
                if now >= deadline || entry.progress.reported_blocked() {
                    if entry.declared_decision_id.is_none() {
                        let decision = build_blocked_decision(
                            &key,
                            &entry.last_progress_at,
                            &entry.progress,
                            config.threshold(),
                            obs.anchor_events,
                            &now,
                        )?;
                        entry.declared_decision_id = Some(decision.id().clone());
                        new_decisions.push(decision);
                    }
                } else if let Some(old_id) = &entry.declared_decision_id
                    && existing_decision_status(old_id)
                        .is_some_and(|status| should_reevaluate_decision(status, self.mode))
                {
                    obsolete_decisions.push((
                        old_id.clone(),
                        format!("work item `{key}` is below the configured blocked threshold"),
                    ));
                    entry.declared_decision_id = None;
                }
            }
        }

        self.updated_at = now;
        Ok(BlockedEvaluation {
            new_decisions,
            obsolete_decisions,
        })
    }
}

impl TryFrom<BlockedTrackerStateInput> for BlockedTrackerState {
    type Error = StoreError;

    fn try_from(input: BlockedTrackerStateInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockedEvaluation {
    pub new_decisions: Vec<DecisionRecord>,
    pub obsolete_decisions: Vec<(DecisionId, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedTracker {
    state: BlockedTrackerState,
    config: BlockedConfig,
}

impl BlockedTracker {
    #[must_use]
    pub const fn new(mode: RunMode, started_at: Timestamp, config: BlockedConfig) -> Self {
        Self {
            state: BlockedTrackerState::empty(mode, started_at),
            config,
        }
    }

    #[must_use]
    pub const fn config(&self) -> BlockedConfig {
        self.config
    }

    pub const fn set_config(&mut self, config: BlockedConfig) {
        self.config = config;
    }

    #[must_use]
    pub const fn state(&self) -> &BlockedTrackerState {
        &self.state
    }

    /// Evaluates observations using an injected [`Clock`] (such as `ManualClock` in tests).
    ///
    /// # Errors
    /// Returns [`RunError`] if reading the clock or evaluating observations fails.
    pub fn evaluate_with_clock<FDeferred, FStatus>(
        &mut self,
        clock: &dyn Clock,
        observations: Vec<WorkObservation>,
        is_deferred: FDeferred,
        existing_decision_status: FStatus,
    ) -> Result<BlockedEvaluation, RunError>
    where
        FDeferred: Fn(&WorkKey) -> bool,
        FStatus: Fn(&DecisionId) -> Option<DecisionStatus>,
    {
        let now = clock.now().map_err(|_| RunError::InvalidConfig {
            reason: "failed to read simulated or system clock",
        })?;
        self.evaluate_at(now, observations, is_deferred, existing_decision_status)
    }

    /// Evaluates observations at an explicit UTC timestamp.
    ///
    /// # Errors
    /// Returns [`RunError`] on clock regression, malformed observations, or validation failures.
    pub fn evaluate_at<FDeferred, FStatus>(
        &mut self,
        now: Timestamp,
        observations: Vec<WorkObservation>,
        is_deferred: FDeferred,
        existing_decision_status: FStatus,
    ) -> Result<BlockedEvaluation, RunError>
    where
        FDeferred: Fn(&WorkKey) -> bool,
        FStatus: Fn(&DecisionId) -> Option<DecisionStatus>,
    {
        self.state.evaluate_observations(
            now,
            self.config,
            observations,
            is_deferred,
            existing_decision_status,
        )
    }
}

mod decisions;
use decisions::{build_blocked_decision, index_observations};
