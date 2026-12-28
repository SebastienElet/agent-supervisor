mod counters;

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NonEmptyText, PartialError, SCHEMA_VERSION, ValidationError,
};

pub use counters::SnapshotCounters;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSnapshotInput {
    pub terminal_id: HerdrId,
    pub workspace_id: HerdrId,
    pub tab_id: HerdrId,
    pub pane_id: HerdrId,
    pub agent: Option<NonEmptyText>,
    pub status: AgentStatus,
    pub focused: bool,
    pub revision: u64,
    pub state_change_seq: u64,
    pub completion_seq: Option<u64>,
    #[serde(default)]
    pub issue_key: Option<agent_supervisor_domain::TicketKey>,
    #[serde(default)]
    pub repository: Option<agent_supervisor_domain::RepositoryId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "AgentSnapshotInput")]
pub struct AgentSnapshot {
    terminal_id: HerdrId,
    workspace_id: HerdrId,
    tab_id: HerdrId,
    pane_id: HerdrId,
    agent: Option<NonEmptyText>,
    status: AgentStatus,
    focused: bool,
    revision: u64,
    state_change_seq: u64,
    completion_seq: Option<u64>,
    issue_key: Option<agent_supervisor_domain::TicketKey>,
    repository: Option<agent_supervisor_domain::RepositoryId>,
}

impl AgentSnapshot {
    #[must_use]
    pub fn new(input: AgentSnapshotInput) -> Self {
        Self {
            terminal_id: input.terminal_id,
            workspace_id: input.workspace_id,
            tab_id: input.tab_id,
            pane_id: input.pane_id,
            agent: input.agent,
            status: input.status,
            focused: input.focused,
            revision: input.revision,
            state_change_seq: input.state_change_seq,
            completion_seq: input.completion_seq,
            issue_key: input.issue_key,
            repository: input.repository,
        }
    }

    #[must_use]
    pub const fn terminal_id(&self) -> &HerdrId {
        &self.terminal_id
    }

    #[must_use]
    pub const fn workspace_id(&self) -> &HerdrId {
        &self.workspace_id
    }

    #[must_use]
    pub const fn tab_id(&self) -> &HerdrId {
        &self.tab_id
    }

    #[must_use]
    pub const fn pane_id(&self) -> &HerdrId {
        &self.pane_id
    }

    #[must_use]
    pub const fn agent(&self) -> Option<&NonEmptyText> {
        self.agent.as_ref()
    }

    #[must_use]
    pub const fn status(&self) -> AgentStatus {
        self.status
    }

    #[must_use]
    pub const fn focused(&self) -> bool {
        self.focused
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub const fn state_change_seq(&self) -> u64 {
        self.state_change_seq
    }

    #[must_use]
    pub const fn completion_seq(&self) -> Option<u64> {
        self.completion_seq
    }

    #[must_use]
    pub const fn repository(&self) -> Option<&agent_supervisor_domain::RepositoryId> {
        self.repository.as_ref()
    }

    #[must_use]
    pub const fn issue_key(&self) -> Option<&agent_supervisor_domain::TicketKey> {
        self.issue_key.as_ref()
    }
}

impl TryFrom<AgentSnapshotInput> for AgentSnapshot {
    type Error = ValidationError;

    fn try_from(input: AgentSnapshotInput) -> Result<Self, Self::Error> {
        Ok(Self::new(input))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HerdrSnapshotInput {
    pub schema_version: u32,
    pub herdr_version: NonEmptyText,
    pub protocol: NonZeroU32,
    pub counters: SnapshotCounters,
    pub agents: Vec<AgentSnapshot>,
    #[serde(default)]
    pub active_issue_sessions: Vec<agent_supervisor_domain::TicketKey>,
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
    active_issue_sessions: Vec<agent_supervisor_domain::TicketKey>,
    #[serde(default)]
    unresolved_workspaces: Vec<HerdrId>,
    #[serde(default)]
    partial_errors: Vec<PartialError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DeserializedHerdrSnapshot")]
pub struct HerdrSnapshot {
    schema_version: u32,
    herdr_version: NonEmptyText,
    protocol: NonZeroU32,
    counters: SnapshotCounters,
    agents: Vec<AgentSnapshot>,
    active_issue_sessions: Vec<agent_supervisor_domain::TicketKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unresolved_workspaces: Vec<HerdrId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    partial_errors: Vec<PartialError>,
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
        let mut idle: u64 = 0;
        let mut working: u64 = 0;
        let mut blocked: u64 = 0;
        let mut done: u64 = 0;
        let mut unknown: u64 = 0;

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

            match agent.status() {
                AgentStatus::Idle => idle = idle.saturating_add(1),
                AgentStatus::Working => working = working.saturating_add(1),
                AgentStatus::Blocked => blocked = blocked.saturating_add(1),
                AgentStatus::Done => done = done.saturating_add(1),
                AgentStatus::Unknown => unknown = unknown.saturating_add(1),
            }
        }

        let total_agents =
            u64::try_from(input.agents.len()).map_err(|_| ValidationError::InvalidCombination {
                reason: "agent count overflows u64",
            })?;
        let min_workspaces = u64::try_from(distinct_workspaces.len()).map_err(|_| {
            ValidationError::InvalidCombination {
                reason: "workspace count overflows u64",
            }
        })?;
        let min_tabs = u64::try_from(distinct_tabs.len()).map_err(|_| {
            ValidationError::InvalidCombination {
                reason: "tab count overflows u64",
            }
        })?;

        let counters = input.counters;
        if counters.agents != total_agents
            || counters.idle != idle
            || counters.working != working
            || counters.blocked != blocked
            || counters.done != done
            || counters.unknown != unknown
        {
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
        })
    }

    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub fn active_issue_sessions(&self) -> &[agent_supervisor_domain::TicketKey] {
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
            if let Some(identity) = identities.get(&agent.workspace_id) {
                agent.issue_key.clone_from(&identity.issue);
                agent.repository = Some(identity.repository.clone());
            }
        }
        self.mark_unresolved_workspaces(unresolved_workspaces, partial_errors);
        self.active_issue_sessions = self
            .agents
            .iter()
            .filter(|agent| {
                agent.agent.is_some()
                    && match agent.status {
                        AgentStatus::Done => false,
                        AgentStatus::Idle => agent.completion_seq.is_none(),
                        AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown => true,
                    }
            })
            .filter_map(|agent| agent.issue_key.clone())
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
            if unresolved.contains(&agent.workspace_id) {
                agent.status = AgentStatus::Unknown;
                agent.issue_key = None;
                agent.repository = None;
            }
        }
        self.recompute_agent_counters();
        self.unresolved_workspaces = unresolved.into_iter().collect();
        self.partial_errors = partial_errors;
    }

    fn recompute_agent_counters(&mut self) {
        let mut idle: u64 = 0;
        let mut working: u64 = 0;
        let mut blocked: u64 = 0;
        let mut done: u64 = 0;
        let mut unknown: u64 = 0;
        for agent in &self.agents {
            match agent.status {
                AgentStatus::Idle => idle = idle.saturating_add(1),
                AgentStatus::Working => working = working.saturating_add(1),
                AgentStatus::Blocked => blocked = blocked.saturating_add(1),
                AgentStatus::Done => done = done.saturating_add(1),
                AgentStatus::Unknown => unknown = unknown.saturating_add(1),
            }
        }
        self.counters.idle = idle;
        self.counters.working = working;
        self.counters.blocked = blocked;
        self.counters.done = done;
        self.counters.unknown = unknown;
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
        Ok(snapshot)
    }
}

impl TryFrom<HerdrSnapshotInput> for HerdrSnapshot {
    type Error = ValidationError;

    fn try_from(input: HerdrSnapshotInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
