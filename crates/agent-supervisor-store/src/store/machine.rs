mod decisions;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{AdapterId, AdapterResult, Timestamp};

use super::{DecisionId, DecisionRecord, DecisionStatus, StoreError};

pub const STATE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    Live,
    DryRun,
}

impl RunMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::DryRun => "dry_run",
        }
    }
}

impl fmt::Display for RunMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineStateInput {
    #[serde(default)]
    pub planning: crate::planning::PlanState,
    #[serde(default)]
    pub lifecycles: crate::lifecycle::LifecycleState,
    #[serde(default)]
    pub cleanups: Vec<crate::cleanup::CleanupRecord>,
    pub schema_version: u32,
    pub mode: RunMode,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub adapters: BTreeMap<AdapterId, AdapterResult>,
    #[serde(default)]
    pub adapter_memory: BTreeMap<AdapterId, super::AdapterMemory>,
    pub decisions: Vec<DecisionRecord>,
    pub history: Vec<DecisionRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "MachineStateInput")]
pub struct MachineState {
    planning: crate::planning::PlanState,
    #[serde(
        default,
        skip_serializing_if = "crate::lifecycle::LifecycleState::is_empty"
    )]
    lifecycles: crate::lifecycle::LifecycleState,
    cleanups: Vec<crate::cleanup::CleanupRecord>,
    schema_version: u32,
    mode: RunMode,
    updated_at: Timestamp,
    #[serde(skip)]
    adapters: BTreeMap<AdapterId, AdapterResult>,
    adapter_memory: BTreeMap<AdapterId, super::AdapterMemory>,
    decisions: Vec<DecisionRecord>,
    history: Vec<DecisionRecord>,
}

impl MachineState {
    #[must_use]
    pub const fn planning(&self) -> &crate::planning::PlanState {
        &self.planning
    }

    pub const fn planning_mut(&mut self) -> &mut crate::planning::PlanState {
        &mut self.planning
    }

    #[must_use]
    pub const fn lifecycles(&self) -> &crate::lifecycle::LifecycleState {
        &self.lifecycles
    }

    pub const fn lifecycles_mut(&mut self) -> &mut crate::lifecycle::LifecycleState {
        &mut self.lifecycles
    }

    /// Creates an empty validated machine state for the given mode and timestamp.
    #[must_use]
    pub const fn empty(mode: RunMode, updated_at: Timestamp) -> Self {
        Self {
            planning: crate::planning::PlanState::empty(),
            lifecycles: crate::lifecycle::LifecycleState::empty(),
            cleanups: Vec::new(),
            schema_version: STATE_SCHEMA_VERSION,
            mode,
            updated_at,
            adapters: BTreeMap::new(),
            adapter_memory: BTreeMap::new(),
            decisions: Vec::new(),
            history: Vec::new(),
        }
    }

    /// Validates and constructs a [`MachineState`] from raw fields.
    ///
    /// # Errors
    /// Returns [`StoreError`] if `schema_version` is unsupported, an adapter key mismatches its
    /// payload, active/history buckets hold wrong decision statuses, or decision IDs collide.
    pub fn new(input: MachineStateInput) -> Result<Self, StoreError> {
        if input.schema_version != STATE_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchemaVersion {
                found: input.schema_version,
                expected: STATE_SCHEMA_VERSION,
            });
        }
        for (adapter_key, snapshot) in &input.adapters {
            if *adapter_key != snapshot.adapter() {
                return Err(StoreError::InvalidCombination {
                    reason: "adapter map key must match adapter_result.adapter",
                });
            }
        }

        let mut seen_ids = BTreeSet::new();
        for decision in &input.decisions {
            if !decision.status().is_active() {
                return Err(StoreError::InvalidCombination {
                    reason: "active decisions list may only contain pending, sent, or claimed decisions",
                });
            }
            if decision.updated_at() > &input.updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "decision updated_at cannot exceed machine state updated_at",
                });
            }
            if !seen_ids.insert(decision.id()) {
                return Err(StoreError::DuplicateDecision {
                    id: decision.id().to_string(),
                });
            }
        }
        for decision in &input.history {
            if !decision.status().is_terminal() {
                return Err(StoreError::InvalidCombination {
                    reason: "history may only contain handled or obsolete decisions",
                });
            }
            if decision.updated_at() > &input.updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "historical decision updated_at cannot exceed machine state updated_at",
                });
            }
            if !seen_ids.insert(decision.id()) {
                return Err(StoreError::DuplicateDecision {
                    id: decision.id().to_string(),
                });
            }
        }

        validate_planning(&input.planning, &input.updated_at)?;
        input.lifecycles.validate(&input.updated_at)?;
        let mut adapter_memory = input.adapter_memory;
        for (id, result) in &input.adapters {
            adapter_memory
                .entry(*id)
                .or_insert_with(|| super::AdapterMemory::from_result(result));
        }
        for (adapter, memory) in &adapter_memory {
            memory.validate(*adapter)?;
        }
        Ok(Self {
            planning: input.planning,
            lifecycles: input.lifecycles,
            cleanups: input.cleanups,
            schema_version: input.schema_version,
            mode: input.mode,
            updated_at: input.updated_at,
            adapters: input.adapters,
            adapter_memory,
            decisions: input.decisions,
            history: input.history,
        })
    }

    #[must_use]
    pub fn cleanups(&self) -> &[crate::cleanup::CleanupRecord] {
        &self.cleanups
    }

    pub const fn cleanups_mut(&mut self) -> &mut Vec<crate::cleanup::CleanupRecord> {
        &mut self.cleanups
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
    pub const fn adapters(&self) -> &BTreeMap<AdapterId, AdapterResult> {
        &self.adapters
    }

    pub fn set_live_adapters(&mut self, results: &[AdapterResult]) {
        self.adapters = results
            .iter()
            .map(|result| (result.adapter(), result.clone()))
            .collect();
    }

    #[must_use]
    pub fn adapter_memory(&self, id: AdapterId) -> Option<&super::AdapterMemory> {
        self.adapter_memory.get(&id)
    }

    pub(crate) const fn adapter_memory_map(&self) -> &BTreeMap<AdapterId, super::AdapterMemory> {
        &self.adapter_memory
    }

    pub(crate) const fn history_mut(&mut self) -> &mut Vec<DecisionRecord> {
        &mut self.history
    }

    /// Enforces explicit bounded retention across lifecycles, decision history, cleanups, and
    /// planning maps while protecting active, in-flight, and referenced entries.
    pub fn compact(
        &mut self,
        now: &Timestamp,
        policy: &crate::retention::StoreRetentionPolicy,
    ) -> crate::retention::StoreCompactionStats {
        crate::retention::compact_machine_state(self, now, policy)
    }

    pub fn collect_events(
        &mut self,
        result: &AdapterResult,
    ) -> Vec<agent_supervisor_domain::EventId> {
        let (memory, events) = self.adapter_memory.get(&result.adapter()).map_or_else(
            || (super::AdapterMemory::from_result(result), Vec::new()),
            |previous| previous.reconcile(result),
        );
        self.adapter_memory.insert(result.adapter(), memory);
        events
    }

    #[must_use]
    pub fn adapter(&self, id: AdapterId) -> Option<&AdapterResult> {
        self.adapters().get(&id)
    }

    #[must_use]
    pub fn decisions(&self) -> &[DecisionRecord] {
        &self.decisions
    }

    #[must_use]
    pub fn history(&self) -> &[DecisionRecord] {
        &self.history
    }

    #[must_use]
    pub fn active_decision(&self, id: &DecisionId) -> Option<&DecisionRecord> {
        self.decisions.iter().find(|d| d.id() == id)
    }

    #[must_use]
    pub fn historical_decision(&self, id: &DecisionId) -> Option<&DecisionRecord> {
        self.history.iter().find(|d| d.id() == id)
    }

    #[must_use]
    pub fn find_decision(&self, id: &DecisionId) -> Option<&DecisionRecord> {
        self.active_decision(id)
            .or_else(|| self.historical_decision(id))
    }

    /// Advances the state's `updated_at` timestamp.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidCombination`] if `updated_at` precedes the current timestamp.
    pub fn set_updated_at(&mut self, updated_at: Timestamp) -> Result<(), StoreError> {
        if updated_at < self.updated_at {
            return Err(StoreError::InvalidCombination {
                reason: "machine state updated_at cannot move backwards",
            });
        }
        self.updated_at = updated_at;
        Ok(())
    }

    /// Stores or replaces the latest normalized snapshot for its adapter.
    pub fn upsert_adapter(&mut self, snapshot: AdapterResult) {
        self.adapter_memory.insert(
            snapshot.adapter(),
            super::AdapterMemory::from_result(&snapshot),
        );
        self.adapters.insert(snapshot.adapter(), snapshot);
    }

    /// Adds a new `pending` decision to the active set.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the decision is not `pending` or its ID already exists in either
    /// active decisions or history.
    pub fn insert_pending_decision(&mut self, decision: DecisionRecord) -> Result<(), StoreError> {
        if decision.status() != DecisionStatus::Pending {
            return Err(StoreError::InvalidCombination {
                reason: "new decisions must start in `pending` state",
            });
        }
        if self.find_decision(decision.id()).is_some() {
            return Err(StoreError::DuplicateDecision {
                id: decision.id().to_string(),
            });
        }
        if decision.updated_at() > &self.updated_at {
            self.updated_at = decision.updated_at().clone();
        }
        self.decisions.push(decision);
        Ok(())
    }
}

impl TryFrom<MachineStateInput> for MachineState {
    type Error = StoreError;

    fn try_from(input: MachineStateInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}

fn validate_planning(
    planning: &crate::planning::PlanState,
    updated_at: &Timestamp,
) -> Result<(), StoreError> {
    if planning.ci_attempts.values().any(|attempts| *attempts > 2) {
        return Err(StoreError::InvalidCombination {
            reason: "CI fix attempts exceed the two-attempt limit",
        });
    }
    for (work, execution) in &planning.executions {
        if !execution.valid_binding(work, planning.profiled_work.contains(work), updated_at) {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted workflow execution",
            });
        }
    }
    for record in planning.session_cleanups.values() {
        if let Some(retained) = &record.retained
            && !retained.valid_binding(&record.work_id, updated_at)
        {
            return Err(StoreError::InvalidCombination {
                reason: "invalid persisted retained cleanup execution",
            });
        }
    }
    if planning.wakeups.iter().any(|at| at > updated_at) {
        return Err(StoreError::InvalidCombination {
            reason: "planning wake-up cannot exceed machine state timestamp",
        });
    }
    for review in planning.direct_reviews.values() {
        if let Some(continuation) = &review.continuation {
            if &continuation.authorized_at > updated_at {
                return Err(StoreError::InvalidCombination {
                    reason: "direct review continuation timestamp cannot exceed machine state timestamp",
                });
            }
            crate::control::validate_review_answer(&continuation.answer)?;
        }
    }
    for (pool, circuit) in &planning.provider_circuits {
        circuit
            .validate(pool, updated_at)
            .map_err(|_| StoreError::InvalidCombination {
                reason: "invalid persisted provider circuit state",
            })?;
    }
    Ok(())
}

impl PartialEq for MachineState {
    fn eq(&self, other: &Self) -> bool {
        self.planning == other.planning
            && self.lifecycles == other.lifecycles
            && self.cleanups == other.cleanups
            && self.schema_version == other.schema_version
            && self.mode == other.mode
            && self.updated_at == other.updated_at
            && self.adapter_memory == other.adapter_memory
            && self.decisions == other.decisions
            && self.history == other.history
    }
}
impl Eq for MachineState {}
