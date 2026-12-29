use agent_supervisor_domain::Timestamp;
use serde::Serialize;

use crate::{
    journal::PassJournalEntry,
    retention::{StoreCompactionStats, StoreRetentionPolicy},
    store::{MachineState, RunMode, StoreError},
};

#[derive(Debug, Default)]
pub struct PassCommit<'a> {
    pub state: Option<&'a MachineState>,
    pub blocked: Option<(RunMode, serde_json::Value)>,
    pub observations: Option<serde_json::Value>,
    pub journal_entry: Option<PassJournalEntry>,
    pub retention: Option<StoreRetentionPolicy>,
    pub now: Option<Timestamp>,
}

impl<'a> PassCommit<'a> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn with_state(mut self, state: &'a MachineState) -> Self {
        self.state = Some(state);
        self
    }

    /// Attaches a mode-tagged blocked-tracker payload to this atomic pass commit.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidJson`] if serialization fails.
    pub fn with_blocked(
        mut self,
        mode: RunMode,
        value: &impl Serialize,
    ) -> Result<Self, StoreError> {
        let encoded = serde_json::to_value(value).map_err(|source| StoreError::InvalidJson {
            path: "blocked_state".to_owned(),
            source,
        })?;
        self.blocked = Some((mode, encoded));
        Ok(self)
    }

    /// Attaches an observations payload to this atomic pass commit.
    ///
    /// # Errors
    /// Returns [`StoreError::InvalidJson`] if serialization fails.
    pub fn with_observations(mut self, value: &impl Serialize) -> Result<Self, StoreError> {
        let encoded = serde_json::to_value(value).map_err(|source| StoreError::InvalidJson {
            path: "observations_state".to_owned(),
            source,
        })?;
        self.observations = Some(encoded);
        Ok(self)
    }

    #[must_use]
    pub fn with_journal(mut self, entry: PassJournalEntry) -> Self {
        self.journal_entry = Some(entry);
        self
    }

    #[must_use]
    pub const fn with_retention(mut self, policy: StoreRetentionPolicy) -> Self {
        self.retention = Some(policy);
        self
    }

    #[must_use]
    pub fn with_now(mut self, now: Timestamp) -> Self {
        self.now = Some(now);
        self
    }

    pub(super) fn validate_modes(&self, expected: RunMode) -> Result<(), StoreError> {
        let modes = [
            self.state.map(MachineState::mode),
            self.blocked.as_ref().map(|(mode, _)| *mode),
            self.journal_entry.as_ref().map(|entry| entry.mode),
        ];
        for found in modes.into_iter().flatten() {
            if found != expected {
                return Err(StoreError::ModeMismatch { expected, found });
            }
        }
        Ok(())
    }

    pub(super) fn effective_now(&self) -> Option<Timestamp> {
        self.now
            .clone()
            .or_else(|| self.journal_entry.as_ref().map(|e| e.recorded_at.clone()))
            .or_else(|| self.state.map(|s| s.updated_at().clone()))
    }

    pub(super) fn prepare_compacted_state(
        &self,
        effective_now: Option<&Timestamp>,
    ) -> (Option<MachineState>, StoreCompactionStats) {
        let (Some(state), Some(policy)) = (self.state, self.retention) else {
            return (None, StoreCompactionStats::default());
        };
        let mut owned = state.clone();
        let compact_at = effective_now.unwrap_or_else(|| state.updated_at());
        let summary = owned.compact(compact_at, &policy);
        (Some(owned), summary)
    }
}
