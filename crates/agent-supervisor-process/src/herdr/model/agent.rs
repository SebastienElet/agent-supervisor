use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NonEmptyText, RepositoryId, TicketKey, ValidationError,
};

use super::super::sessions::WorkspaceIdentity;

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
    pub issue_key: Option<TicketKey>,
    #[serde(default)]
    pub repository: Option<RepositoryId>,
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
    issue_key: Option<TicketKey>,
    repository: Option<RepositoryId>,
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
    pub const fn repository(&self) -> Option<&RepositoryId> {
        self.repository.as_ref()
    }

    #[must_use]
    pub const fn issue_key(&self) -> Option<&TicketKey> {
        self.issue_key.as_ref()
    }

    pub(super) fn apply_identity(&mut self, identity: &WorkspaceIdentity) {
        self.issue_key.clone_from(&identity.issue);
        self.repository = Some(identity.repository.clone());
    }

    pub(super) fn mark_unresolved(&mut self) {
        self.status = AgentStatus::Unknown;
        self.issue_key = None;
        self.repository = None;
    }

    pub(super) const fn is_active_issue_session(&self) -> bool {
        if self.agent.is_none() {
            return false;
        }
        match self.status {
            AgentStatus::Done => false,
            AgentStatus::Idle => self.completion_seq.is_none(),
            AgentStatus::Working | AgentStatus::Blocked | AgentStatus::Unknown => true,
        }
    }
}

impl TryFrom<AgentSnapshotInput> for AgentSnapshot {
    type Error = ValidationError;

    fn try_from(input: AgentSnapshotInput) -> Result<Self, Self::Error> {
        Ok(Self::new(input))
    }
}
