use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    num::NonZeroU32,
    path::{Path, PathBuf},
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    claims::{Clock, add_duration},
    herdr::{AgentSnapshot, AgentStatus, HerdrId, HerdrSnapshot},
    state::{
        AdapterId, AdapterResult, CiConclusion, CiStatus, CommitSha, EventId, ExternalId, Forge,
        NonEmptyText, PullRequest, PullRequestKey, PullRequestNumber, PullRequestState,
        RepositoryId, ReviewDecision, Timestamp, ValidationError,
    },
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, MachineState, RunMode,
        StatePaths, StoreError,
    },
};

use super::{DegradedScopes, RunError, decision_id::sha256, should_reevaluate_decision};

pub const DEFAULT_BLOCKED_THRESHOLD_SECS: u64 = 3 * 60 * 60;
pub const DEFAULT_BLOCKED_THRESHOLD: Duration = Duration::from_secs(DEFAULT_BLOCKED_THRESHOLD_SECS);
pub const KIND_DECLARED_BLOCKED: &str = "declared_blocked";
pub const BLOCKED_STATE_SCHEMA_VERSION: u32 = 1;
pub const BLOCKED_STATE_FILE_NAME: &str = "blocked.json";

const BLOCKED_TEMP_PREFIX: &str = ".blocked.json.tmp.";
const MAX_TEMP_FILE_ATTEMPTS: usize = 64;
const DIGEST_HEX_BYTES: usize = 16;

static BLOCKED_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum WorkKey {
    PullRequest(PullRequestKey),
    HerdrAgent(HerdrId),
}

impl fmt::Display for WorkKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PullRequest(pr) => write!(f, "pr:{pr}"),
            Self::HerdrAgent(terminal_id) => write!(f, "herdr:{terminal_id}"),
        }
    }
}

impl FromStr for WorkKey {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(rest) = s.strip_prefix("pr:") {
            let (forge_raw, repo_and_num) =
                rest.split_once(':').ok_or(ValidationError::InvalidField {
                    field: "work_key",
                    reason: "pull request work key requires `pr:<forge>:<repo>#<number>`",
                })?;
            let (repo_raw, num_raw) =
                repo_and_num
                    .split_once('#')
                    .ok_or(ValidationError::InvalidField {
                        field: "work_key",
                        reason: "pull request work key requires `#<number>`",
                    })?;
            if num_raw.is_empty()
                || num_raw.starts_with('0')
                || !num_raw.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(ValidationError::InvalidField {
                    field: "work_key",
                    reason: "pull request number must be a canonical positive integer",
                });
            }
            let num: u64 = num_raw.parse().map_err(|_| ValidationError::InvalidField {
                field: "work_key",
                reason: "pull request number overflows u64",
            })?;
            let key = PullRequestKey::new(
                forge_raw.parse::<Forge>()?,
                RepositoryId::parse(repo_raw)?,
                PullRequestNumber::new(num)?,
            );
            return Ok(Self::PullRequest(key));
        }
        if let Some(terminal_raw) = s.strip_prefix("herdr:") {
            return Ok(Self::HerdrAgent(HerdrId::parse(terminal_raw)?));
        }
        Err(ValidationError::InvalidField {
            field: "work_key",
            reason: "work key must start with `pr:` or `herdr:`",
        })
    }
}

impl TryFrom<String> for WorkKey {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<WorkKey> for String {
    fn from(value: WorkKey) -> Self {
        value.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HerdrProgress {
    pub status: AgentStatus,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
}

impl HerdrProgress {
    #[must_use]
    pub const fn from_agent(agent: &AgentSnapshot) -> Self {
        Self {
            status: agent.status(),
            state_change_seq: agent.state_change_seq(),
            completion_seq: agent.completion_seq(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiProgress {
    pub id: ExternalId,
    pub attempt: NonZeroU32,
    pub status: CiStatus,
    pub conclusion: Option<CiConclusion>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewProgress {
    pub id: ExternalId,
    pub decision: ReviewDecision,
    pub submitted_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrProgress {
    pub head_sha: CommitSha,
    pub ci: Vec<CiProgress>,
    pub reviews: Vec<ReviewProgress>,
}

impl PrProgress {
    #[must_use]
    pub fn from_pull_request(pr: &PullRequest) -> Self {
        let mut ci: Vec<CiProgress> = pr
            .ci_runs()
            .iter()
            .map(|run| CiProgress {
                id: run.id().clone(),
                attempt: run.attempt(),
                status: run.status(),
                conclusion: run.conclusion(),
            })
            .collect();
        ci.sort();

        let mut reviews: Vec<ReviewProgress> = pr
            .reviews()
            .iter()
            .map(|rev| ReviewProgress {
                id: rev.id().clone(),
                decision: rev.decision(),
                submitted_at: rev.submitted_at().cloned(),
            })
            .collect();
        reviews.sort();

        Self {
            head_sha: pr.head_sha().clone(),
            ci,
            reviews,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressSnapshot {
    pub herdr: Option<HerdrProgress>,
    pub pr: Option<PrProgress>,
}

impl ProgressSnapshot {
    fn reported_blocked(&self) -> bool {
        self.herdr
            .as_ref()
            .is_some_and(|agent| agent.status == AgentStatus::Blocked)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkObservation {
    pub key: WorkKey,
    pub progress: ProgressSnapshot,
    pub anchor_events: Vec<EventId>,
}

impl WorkObservation {
    #[must_use]
    pub fn from_pull_request(pr: &PullRequest) -> Self {
        Self {
            key: WorkKey::PullRequest(pr.key()),
            progress: ProgressSnapshot {
                herdr: None,
                pr: Some(PrProgress::from_pull_request(pr)),
            },
            anchor_events: vec![pr.head_event_id()],
        }
    }

    #[must_use]
    pub fn from_herdr_agent(agent: &AgentSnapshot) -> Self {
        Self {
            key: WorkKey::HerdrAgent(agent.terminal_id().clone()),
            progress: ProgressSnapshot {
                herdr: Some(HerdrProgress::from_agent(agent)),
                pr: None,
            },
            anchor_events: vec![EventId::Herdr {
                terminal_id: agent.terminal_id().clone(),
                status: agent.status(),
                state_change_seq: agent.state_change_seq(),
            }],
        }
    }

    #[must_use]
    pub fn from_pull_request_and_agent(pr: &PullRequest, agent: &AgentSnapshot) -> Self {
        let mut anchor_events = vec![
            pr.head_event_id(),
            EventId::Herdr {
                terminal_id: agent.terminal_id().clone(),
                status: agent.status(),
                state_change_seq: agent.state_change_seq(),
            },
        ];
        anchor_events.sort();
        anchor_events.dedup();
        Self {
            key: WorkKey::PullRequest(pr.key()),
            progress: ProgressSnapshot {
                herdr: Some(HerdrProgress::from_agent(agent)),
                pr: Some(PrProgress::from_pull_request(pr)),
            },
            anchor_events,
        }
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

pub(super) struct BlockedPassContext<'a> {
    pub herdr: &'a HerdrSnapshot,
    pub refreshed: &'a BTreeMap<AdapterId, DegradedScopes>,
    pub now: &'a Timestamp,
    pub config: BlockedConfig,
}

pub(super) fn baseline_state(
    mode: RunMode,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    ctx: &BlockedPassContext<'_>,
) -> Result<(BlockedTrackerState, Vec<DecisionRecord>), RunError> {
    let mut blocked_state = BlockedTrackerState::empty(mode, ctx.now.clone());
    let observations = collect_pass_observations(ctx.herdr, adapters, ctx.refreshed);
    blocked_state.seed_baseline(ctx.now.clone(), observations.clone())?;
    let evaluation = blocked_state.evaluate_observations(
        ctx.now.clone(),
        ctx.config,
        observations,
        |key| is_work_deferred(key, ctx.refreshed),
        |_| None,
    )?;
    Ok((blocked_state, evaluation.new_decisions))
}

pub(super) fn evaluate_pass_and_apply_obsoletions(
    blocked_state: &mut BlockedTrackerState,
    state: &mut MachineState,
    ctx: &BlockedPassContext<'_>,
    obsoleted_decisions: &mut Vec<DecisionId>,
) -> Result<Vec<DecisionRecord>, RunError> {
    let observations = collect_pass_observations(ctx.herdr, state.adapters(), ctx.refreshed);
    let eval = blocked_state.evaluate_observations(
        ctx.now.clone(),
        ctx.config,
        observations,
        |key| is_work_deferred(key, ctx.refreshed),
        |id| state.find_decision(id).map(DecisionRecord::status),
    )?;
    for (id, reason_raw) in eval.obsolete_decisions {
        if state
            .active_decision(&id)
            .is_some_and(|decision| should_reevaluate_decision(decision.status(), state.mode()))
        {
            let reason = NonEmptyText::parse(reason_raw).map_err(RunError::Validation)?;
            state
                .mark_decision_obsolete(&id, ctx.now.clone(), reason)
                .map_err(RunError::Store)?;
            obsoleted_decisions.push(id);
        }
    }
    Ok(eval.new_decisions)
}

pub(super) fn collect_pass_observations(
    herdr: &HerdrSnapshot,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> Vec<WorkObservation> {
    let mut observations = Vec::new();

    for adapter in adapters.values() {
        for pr in adapter.pull_requests() {
            let key = pr.key();
            if is_work_deferred(&WorkKey::PullRequest(key.clone()), refreshed) {
                continue;
            }
            if pr.state() == PullRequestState::Open {
                observations.push(WorkObservation::from_pull_request(pr));
            }
        }
    }

    for agent in herdr.agents() {
        if agent.agent().is_some() && agent.status() != AgentStatus::Done {
            observations.push(WorkObservation::from_herdr_agent(agent));
        }
    }

    observations
}

pub(super) fn is_work_deferred(
    key: &WorkKey,
    refreshed: &BTreeMap<AdapterId, DegradedScopes>,
) -> bool {
    match key {
        WorkKey::PullRequest(pr_key) => refreshed
            .iter()
            .find(|(adapter, _)| adapter.supports_forge(pr_key.forge()))
            .is_none_or(|(_, degraded)| degraded.covers_pr(pr_key)),
        WorkKey::HerdrAgent(_) => false,
    }
}

#[must_use]
pub fn blocked_state_path(paths: &StatePaths) -> PathBuf {
    paths.state_dir().join(BLOCKED_STATE_FILE_NAME)
}

pub(super) fn load_blocked_state(
    paths: &StatePaths,
) -> Result<Option<BlockedTrackerState>, RunError> {
    cleanup_temp_files_in_dir(paths.state_dir(), BLOCKED_TEMP_PREFIX).map_err(RunError::Store)?;
    read_blocked_state(paths)
}

pub fn read_blocked_state(paths: &StatePaths) -> Result<Option<BlockedTrackerState>, RunError> {
    let path = blocked_state_path(paths);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RunError::Store(io_err(
                "read blocked state file",
                &path,
                source,
            )));
        }
    };
    let state: BlockedTrackerState = serde_json::from_slice(&bytes).map_err(|source| {
        RunError::Store(StoreError::InvalidJson {
            path: path.display().to_string(),
            source,
        })
    })?;
    if state.mode() != paths.mode() {
        return Err(RunError::Store(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        }));
    }
    Ok(Some(state))
}

pub(super) fn save_blocked_state(
    paths: &StatePaths,
    state: &BlockedTrackerState,
) -> Result<(), RunError> {
    if state.mode() != paths.mode() {
        return Err(RunError::Store(StoreError::ModeMismatch {
            expected: paths.mode(),
            found: state.mode(),
        }));
    }
    let target_path = blocked_state_path(paths);
    let mut payload = serde_json::to_vec_pretty(state).map_err(|source| {
        RunError::Store(StoreError::InvalidJson {
            path: target_path.display().to_string(),
            source,
        })
    })?;
    payload.push(b'\n');

    fs::create_dir_all(paths.state_dir()).map_err(|source| {
        RunError::Store(io_err("create state directory", paths.state_dir(), source))
    })?;
    let temp_path = write_synced_temp_file(paths.state_dir(), BLOCKED_TEMP_PREFIX, &payload)
        .map_err(RunError::Store)?;
    rename_and_sync_dir(&temp_path, &target_path).map_err(RunError::Store)
}

fn index_observations(
    observations: Vec<WorkObservation>,
) -> Result<BTreeMap<WorkKey, WorkObservation>, RunError> {
    let mut indexed = BTreeMap::new();
    for obs in observations {
        if obs.progress.herdr.is_none() && obs.progress.pr.is_none() {
            return Err(RunError::InvalidConfig {
                reason: "work observation must contain at least one progress signal",
            });
        }
        if obs.anchor_events.is_empty() {
            return Err(RunError::InvalidConfig {
                reason: "work observation must reference at least one anchor event",
            });
        }
        if indexed.insert(obs.key.clone(), obs).is_some() {
            return Err(RunError::InvalidConfig {
                reason: "duplicate work key in observations",
            });
        }
    }
    Ok(indexed)
}

fn build_blocked_decision(
    key: &WorkKey,
    last_progress_at: &Timestamp,
    progress: &ProgressSnapshot,
    threshold: Duration,
    mut anchor_events: Vec<EventId>,
    now: &Timestamp,
) -> Result<DecisionRecord, RunError> {
    anchor_events.sort();
    anchor_events.dedup();
    let kind = DecisionKind::parse(KIND_DECLARED_BLOCKED).map_err(RunError::Store)?;
    let id = derive_blocked_decision_id(&kind, key, last_progress_at, progress, threshold)?;
    let summary_raw = if progress
        .herdr
        .as_ref()
        .is_some_and(|agent| agent.status == AgentStatus::Blocked)
    {
        format!("Herdr reports work item `{key}` blocked; human input is required")
    } else {
        format!(
            "Work item `{key}` has made no progress since {last_progress_at} (threshold {}s)",
            threshold.as_secs()
        )
    };
    let summary = NonEmptyText::parse(summary_raw).map_err(RunError::Validation)?;
    DecisionRecord::new_pending(id, kind, anchor_events, summary, now.clone())
        .map_err(RunError::Store)
}

fn derive_blocked_decision_id(
    kind: &DecisionKind,
    key: &WorkKey,
    last_progress_at: &Timestamp,
    progress: &ProgressSnapshot,
    threshold: Duration,
) -> Result<DecisionId, RunError> {
    let progress_json = serde_json::to_vec(progress).map_err(|err| RunError::InvalidJson {
        message: format!("failed to serialize progress snapshot: {err}"),
    })?;
    let mut payload = Vec::new();
    payload.extend_from_slice(kind.as_str().as_bytes());
    payload.push(0);
    payload.extend_from_slice(key.to_string().as_bytes());
    payload.push(0);
    payload.extend_from_slice(last_progress_at.as_str().as_bytes());
    payload.push(0);
    payload.extend_from_slice(&threshold.as_secs().to_be_bytes());
    payload.extend_from_slice(&threshold.subsec_nanos().to_be_bytes());
    payload.push(0);
    payload.extend_from_slice(&progress_json);

    let digest = sha256(&payload);
    let mut id = String::with_capacity(kind.as_str().len() + 1 + DIGEST_HEX_BYTES * 2);
    id.push_str(kind.as_str());
    id.push('-');
    for byte in digest.iter().take(DIGEST_HEX_BYTES) {
        let _ = write!(id, "{byte:02x}");
    }
    DecisionId::parse(id).map_err(RunError::Store)
}

fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        operation,
        path: path.display().to_string(),
        source,
    }
}

fn create_unique_temp_file(dir: &Path, prefix: &str) -> Result<(PathBuf, File), StoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_FILE_ATTEMPTS {
        let seq = BLOCKED_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_err("create blocked temp file", &candidate, source)),
        }
    }
    Err(io_err(
        "allocate unique blocked temp file",
        dir,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique temporary filename attempts",
        ),
    ))
}

fn write_synced_temp_file(dir: &Path, prefix: &str, payload: &[u8]) -> Result<PathBuf, StoreError> {
    let (temp_path, mut file) = create_unique_temp_file(dir, prefix)?;
    if let Err(source) = file.write_all(payload) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("write blocked temp file", &temp_path, source));
    }
    if let Err(source) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(io_err("sync blocked temp file", &temp_path, source));
    }
    drop(file);
    Ok(temp_path)
}

fn rename_and_sync_dir(temp_path: &Path, target_path: &Path) -> Result<(), StoreError> {
    if let Err(source) = fs::rename(temp_path, target_path) {
        let _ = fs::remove_file(temp_path);
        return Err(io_err(
            "rename blocked temp file into place",
            target_path,
            source,
        ));
    }
    if let Some(parent) = target_path.parent() {
        let dir =
            File::open(parent).map_err(|source| io_err("open parent directory", parent, source))?;
        dir.sync_all()
            .map_err(|source| io_err("sync parent directory", parent, source))?;
    }
    Ok(())
}

fn cleanup_temp_files_in_dir(dir: &Path, prefix: &str) -> Result<(), StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(io_err(
                "scan directory for stale blocked temp files",
                dir,
                source,
            ));
        }
    };
    for entry_res in entries {
        let entry = entry_res.map_err(|source| io_err("read directory entry", dir, source))?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with(prefix) {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_err("remove stale blocked temp file", &path, source)),
        }
    }
    Ok(())
}
