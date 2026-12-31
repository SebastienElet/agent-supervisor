mod agent;
mod counters;

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    HerdrId, HerdrRuntime, NonEmptyText, PartialError, SCHEMA_VERSION, TicketKey, ValidationError,
};

pub use agent::{AgentSnapshot, AgentSnapshotInput};
use counters::AgentStatusCounts;
pub use counters::SnapshotCounters;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HerdrSnapshotInput {
    pub schema_version: u32,
    pub herdr_version: NonEmptyText,
    pub protocol: NonZeroU32,
    pub counters: SnapshotCounters,
    pub agents: Vec<AgentSnapshot>,
    #[serde(default)]
    pub active_issue_sessions: Vec<TicketKey>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeserializedHerdrSnapshot {
    schema_version: u32,
    herdr_version: NonEmptyText,
    protocol: NonZeroU32,
    counters: SnapshotCounters,
    agents: Vec<AgentSnapshot>,
    #[serde(default)]
    active_issue_sessions: Vec<TicketKey>,
    #[serde(default)]
    unresolved_workspaces: Vec<HerdrId>,
    #[serde(default)]
    partial_errors: Vec<PartialError>,
    #[serde(default)]
    unavailable_runtimes: BTreeSet<HerdrRuntime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DeserializedHerdrSnapshot")]
pub struct HerdrSnapshot {
    schema_version: u32,
    herdr_version: NonEmptyText,
    protocol: NonZeroU32,
    counters: SnapshotCounters,
    agents: Vec<AgentSnapshot>,
    active_issue_sessions: Vec<TicketKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unresolved_workspaces: Vec<HerdrId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    partial_errors: Vec<PartialError>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unavailable_runtimes: BTreeSet<HerdrRuntime>,
}

impl HerdrSnapshot {
    /// Creates a validated normalized Herdr snapshot.
    /// # Errors
    /// Returns [`ValidationError`] if `schema_version` is unsupported, agent identifiers collide,
    /// or `counters` contradict `agents`.
    pub fn new(input: HerdrSnapshotInput) -> Result<Self, ValidationError> {
        if input.schema_version != SCHEMA_VERSION {
            return Err(ValidationError::UnsupportedSchemaVersion {
                found: input.schema_version,
                expected: SCHEMA_VERSION,
            });
        }

        let mut seen_terminals = BTreeSet::new();
        let mut seen_panes = BTreeSet::new();
        let mut distinct_workspaces = BTreeSet::new();
        let mut distinct_tabs = BTreeSet::new();
        let mut status_counts = AgentStatusCounts::default();

        for agent in &input.agents {
            if !seen_terminals.insert(agent.terminal_id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "terminal",
                    id: agent.terminal_id().to_string(),
                });
            }
            if !seen_panes.insert(agent.pane_id()) {
                return Err(ValidationError::DuplicateIdentifier {
                    kind: "pane",
                    id: agent.pane_id().to_string(),
                });
            }
            distinct_workspaces.insert(agent.workspace_id());
            distinct_tabs.insert(agent.tab_id());

            status_counts.record(agent.status());
        }

        let total_agents = count_u64(input.agents.len(), "agent count overflows u64")?;
        let min_workspaces = count_u64(distinct_workspaces.len(), "workspace count overflows u64")?;
        let min_tabs = count_u64(distinct_tabs.len(), "tab count overflows u64")?;

        let counters = input.counters;
        if !counters.matches_statuses(total_agents, status_counts) {
            return Err(ValidationError::InvalidCombination {
                reason: "snapshot agent counters do not match agent statuses",
            });
        }
        if counters.panes < counters.agents
            || counters.tabs < min_tabs
            || counters.workspaces < min_workspaces
        {
            return Err(ValidationError::InvalidCombination {
                reason: "snapshot topology counters are smaller than referenced agents",
            });
        }

        Ok(Self {
            schema_version: input.schema_version,
            herdr_version: input.herdr_version,
            protocol: input.protocol,
            counters,
            agents: input.agents,
            active_issue_sessions: input.active_issue_sessions,
            unresolved_workspaces: Vec::new(),
            partial_errors: Vec::new(),
            unavailable_runtimes: BTreeSet::new(),
        })
    }

    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub fn active_issue_sessions(&self) -> &[TicketKey] {
        &self.active_issue_sessions
    }

    #[must_use]
    pub fn unresolved_workspaces(&self) -> &[HerdrId] {
        &self.unresolved_workspaces
    }

    #[must_use]
    pub const fn has_unresolved_workspaces(&self) -> bool {
        !self.unresolved_workspaces.is_empty()
    }

    #[must_use]
    pub fn is_workspace_unresolved(&self, workspace_id: &HerdrId) -> bool {
        self.unresolved_workspaces
            .iter()
            .any(|id| id == workspace_id)
    }

    #[must_use]
    pub fn partial_errors(&self) -> &[PartialError] {
        &self.partial_errors
    }

    #[must_use]
    pub const fn unavailable_runtimes(&self) -> &BTreeSet<HerdrRuntime> {
        &self.unavailable_runtimes
    }

    #[must_use]
    pub fn is_runtime_unavailable(&self, runtime: HerdrRuntime) -> bool {
        self.unavailable_runtimes.contains(&runtime)
    }

    pub fn mark_runtime_unavailable(&mut self, runtime: HerdrRuntime) {
        self.unavailable_runtimes.insert(runtime);
    }

    #[must_use]
    pub fn with_unresolved_workspaces(
        mut self,
        unresolved_workspaces: Vec<HerdrId>,
        partial_errors: Vec<PartialError>,
    ) -> Self {
        self.mark_unresolved_workspaces(unresolved_workspaces, partial_errors);
        self
    }

    pub(super) fn apply_session_enrichment(
        &mut self,
        identities: &BTreeMap<HerdrId, super::sessions::WorkspaceIdentity>,
        unresolved_workspaces: Vec<HerdrId>,
        partial_errors: Vec<PartialError>,
    ) {
        for agent in &mut self.agents {
            if let Some(identity) = identities.get(agent.workspace_id()) {
                agent.apply_identity(identity);
            }
        }
        self.mark_unresolved_workspaces(unresolved_workspaces, partial_errors);
        self.active_issue_sessions = self
            .agents
            .iter()
            .filter(|agent| agent.is_active_issue_session())
            .filter_map(|agent| agent.issue_key().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
    }

    fn mark_unresolved_workspaces(
        &mut self,
        unresolved_workspaces: Vec<HerdrId>,
        partial_errors: Vec<PartialError>,
    ) {
        let unresolved: BTreeSet<HerdrId> = unresolved_workspaces.into_iter().collect();
        for agent in &mut self.agents {
            if unresolved.contains(agent.workspace_id()) {
                agent.mark_unresolved();
            }
        }
        let counts = AgentStatusCounts::tally(self.agents.iter().map(AgentSnapshot::status));
        self.counters.set_statuses(counts);
        self.unresolved_workspaces = unresolved.into_iter().collect();
        self.partial_errors = partial_errors;
    }

    #[must_use]
    pub const fn herdr_version(&self) -> &NonEmptyText {
        &self.herdr_version
    }

    #[must_use]
    pub const fn protocol(&self) -> NonZeroU32 {
        self.protocol
    }

    #[must_use]
    pub const fn counters(&self) -> SnapshotCounters {
        self.counters
    }

    #[must_use]
    pub fn agents(&self) -> &[AgentSnapshot] {
        &self.agents
    }

    #[must_use]
    pub fn agent_by_terminal(&self, terminal_id: &HerdrId) -> Option<&AgentSnapshot> {
        self.agents.iter().find(|a| a.terminal_id() == terminal_id)
    }

    #[must_use]
    pub fn agent_by_pane(&self, pane_id: &HerdrId) -> Option<&AgentSnapshot> {
        self.agents.iter().find(|a| a.pane_id() == pane_id)
    }

    /// Merges two disjoint runtime snapshots (for example Herdr TUI and Herdr Core) into one
    /// validated snapshot.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if identifiers collide across snapshots or counters overflow.
    pub fn merge(primary: Self, secondary: Self) -> Result<Self, ValidationError> {
        let mut agents = primary.agents;
        agents.extend(secondary.agents);
        agents.sort_by(|a, b| {
            (a.workspace_id(), a.tab_id(), a.pane_id(), a.terminal_id()).cmp(&(
                b.workspace_id(),
                b.tab_id(),
                b.pane_id(),
                b.terminal_id(),
            ))
        });
        let counts = AgentStatusCounts::tally(agents.iter().map(AgentSnapshot::status));
        let counters = SnapshotCounters {
            workspaces: primary
                .counters
                .workspaces
                .saturating_add(secondary.counters.workspaces),
            tabs: primary
                .counters
                .tabs
                .saturating_add(secondary.counters.tabs),
            panes: primary
                .counters
                .panes
                .saturating_add(secondary.counters.panes),
            agents: count_u64(agents.len(), "agent count overflows u64")?,
            idle: counts.idle,
            working: counts.working,
            blocked: counts.blocked,
            done: counts.done,
            unknown: counts.unknown,
        };
        let active_issue_sessions: Vec<TicketKey> = primary
            .active_issue_sessions
            .into_iter()
            .chain(secondary.active_issue_sessions)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut merged = Self::new(HerdrSnapshotInput {
            schema_version: SCHEMA_VERSION,
            herdr_version: primary.herdr_version,
            protocol: primary.protocol,
            counters,
            agents,
            active_issue_sessions,
        })?;
        merged.unresolved_workspaces = primary
            .unresolved_workspaces
            .into_iter()
            .chain(secondary.unresolved_workspaces)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut partial_errors = primary.partial_errors;
        for err in secondary.partial_errors {
            if !partial_errors.contains(&err) {
                partial_errors.push(err);
            }
        }
        merged.partial_errors = partial_errors;
        merged.unavailable_runtimes = primary
            .unavailable_runtimes
            .into_iter()
            .chain(secondary.unavailable_runtimes)
            .collect();
        Ok(merged)
    }
}

fn count_u64(len: usize, reason: &'static str) -> Result<u64, ValidationError> {
    u64::try_from(len).map_err(|_| ValidationError::InvalidCombination { reason })
}

impl TryFrom<DeserializedHerdrSnapshot> for HerdrSnapshot {
    type Error = ValidationError;

    fn try_from(input: DeserializedHerdrSnapshot) -> Result<Self, Self::Error> {
        let mut snapshot = Self::new(HerdrSnapshotInput {
            schema_version: input.schema_version,
            herdr_version: input.herdr_version,
            protocol: input.protocol,
            counters: input.counters,
            agents: input.agents,
            active_issue_sessions: input.active_issue_sessions,
        })?;
        snapshot.unresolved_workspaces = input
            .unresolved_workspaces
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        snapshot.partial_errors = input.partial_errors;
        snapshot.unavailable_runtimes = input.unavailable_runtimes;
        Ok(snapshot)
    }
}

impl TryFrom<HerdrSnapshotInput> for HerdrSnapshot {
    type Error = ValidationError;

    fn try_from(input: HerdrSnapshotInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
