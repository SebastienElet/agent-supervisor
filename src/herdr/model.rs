use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    num::NonZeroU32,
    str::FromStr,
};

use serde::{Deserialize, Serialize};

use crate::state::{NonEmptyText, SCHEMA_VERSION, ValidationError};

const MAX_HERDR_ID_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HerdrId(String);

impl HerdrId {
    /// Parses a validated Herdr topology or terminal identifier.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the identifier is empty, exceeds 128 bytes, or contains
    /// whitespace or control characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_HERDR_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "herdr_id",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::InvalidField {
                field: "herdr_id",
                reason: "must not contain whitespace or control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HerdrId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<HerdrId> for String {
    fn from(value: HerdrId) -> Self {
        value.0
    }
}

impl FromStr for HerdrId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for HerdrId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
}

impl AgentStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentStatus {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(Self::Idle),
            "working" => Ok(Self::Working),
            "blocked" => Ok(Self::Blocked),
            "done" => Ok(Self::Done),
            "unknown" => Ok(Self::Unknown),
            _ => Err(ValidationError::InvalidField {
                field: "agent_status",
                reason: "must be one of idle, working, blocked, done, unknown",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotCounters {
    pub workspaces: u64,
    pub tabs: u64,
    pub panes: u64,
    pub agents: u64,
    pub idle: u64,
    pub working: u64,
    pub blocked: u64,
    pub done: u64,
    pub unknown: u64,
}

impl SnapshotCounters {
    #[must_use]
    pub const fn workspaces(self) -> u64 {
        self.workspaces
    }

    #[must_use]
    pub const fn tabs(self) -> u64 {
        self.tabs
    }

    #[must_use]
    pub const fn panes(self) -> u64 {
        self.panes
    }

    #[must_use]
    pub const fn agents(self) -> u64 {
        self.agents
    }

    #[must_use]
    pub const fn idle(self) -> u64 {
        self.idle
    }

    #[must_use]
    pub const fn working(self) -> u64 {
        self.working
    }

    #[must_use]
    pub const fn blocked(self) -> u64 {
        self.blocked
    }

    #[must_use]
    pub const fn done(self) -> u64 {
        self.done
    }

    #[must_use]
    pub const fn unknown(self) -> u64 {
        self.unknown
    }

    #[must_use]
    pub const fn count_for(self, status: AgentStatus) -> u64 {
        match status {
            AgentStatus::Idle => self.idle,
            AgentStatus::Working => self.working,
            AgentStatus::Blocked => self.blocked,
            AgentStatus::Done => self.done,
            AgentStatus::Unknown => self.unknown,
        }
    }
}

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
    pub issue_key: Option<crate::state::TicketKey>,
    #[serde(default)]
    pub repository: Option<crate::state::RepositoryId>,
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
    issue_key: Option<crate::state::TicketKey>,
    repository: Option<crate::state::RepositoryId>,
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
    pub const fn repository(&self) -> Option<&crate::state::RepositoryId> {
        self.repository.as_ref()
    }

    #[must_use]
    pub const fn issue_key(&self) -> Option<&crate::state::TicketKey> {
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
    pub active_issue_sessions: Vec<crate::state::TicketKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "HerdrSnapshotInput")]
pub struct HerdrSnapshot {
    schema_version: u32,
    herdr_version: NonEmptyText,
    protocol: NonZeroU32,
    counters: SnapshotCounters,
    agents: Vec<AgentSnapshot>,
    active_issue_sessions: Vec<crate::state::TicketKey>,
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
        })
    }

    #[must_use]
    pub const fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[must_use]
    pub fn active_issue_sessions(&self) -> &[crate::state::TicketKey] {
        &self.active_issue_sessions
    }

    pub(super) fn set_active_issue_sessions(
        &mut self,
        identities: BTreeMap<HerdrId, super::sessions::WorkspaceIdentity>,
    ) {
        for agent in &mut self.agents {
            if let Some(identity) = identities.get(&agent.workspace_id) {
                agent.issue_key.clone_from(&identity.issue);
                agent.repository = Some(identity.repository.clone());
            }
        }
        self.active_issue_sessions = identities
            .into_values()
            .filter_map(|identity| identity.active.then_some(identity.issue).flatten())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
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

impl TryFrom<HerdrSnapshotInput> for HerdrSnapshot {
    type Error = ValidationError;

    fn try_from(input: HerdrSnapshotInput) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}
