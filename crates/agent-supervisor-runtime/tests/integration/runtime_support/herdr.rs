use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    num::NonZeroU32,
};

use agent_supervisor_domain::{
    AgentStatus, HerdrId, NonEmptyText, RepositoryId, SCHEMA_VERSION, TicketKey,
};
use agent_supervisor_process::herdr::{
    ActiveWorktree, AgentSnapshot, AgentSnapshotInput, HerdrError, HerdrSnapshot,
    HerdrSnapshotInput, SnapshotCounters, parse_snapshot_str,
};
use agent_supervisor_runtime::run::HerdrSource;

pub(crate) const HERDR_EMPTY_FIXTURE: &str =
    include_str!("../../../../../tests/fixtures/herdr/snapshot_no_agents.json");

pub(crate) fn empty_herdr() -> Result<HerdrSnapshot, Box<dyn Error>> {
    Ok(parse_snapshot_str(HERDR_EMPTY_FIXTURE)?)
}

pub(crate) fn herdr_snapshot(agents: Vec<AgentSnapshot>) -> Result<HerdrSnapshot, Box<dyn Error>> {
    let mut counts = [0_u64; 5];
    let mut workspaces = BTreeSet::new();
    let mut tabs = BTreeSet::new();
    for agent in &agents {
        workspaces.insert(agent.workspace_id());
        tabs.insert(agent.tab_id());
        let idx = match agent.status() {
            AgentStatus::Idle => 0,
            AgentStatus::Working => 1,
            AgentStatus::Blocked => 2,
            AgentStatus::Done => 3,
            AgentStatus::Unknown => 4,
        };
        if let Some(slot) = counts.get_mut(idx) {
            *slot = slot.saturating_add(1);
        }
    }
    let count = u64::try_from(agents.len())?;
    let workspace_count = u64::try_from(workspaces.len())?.max(1);
    let tab_count = u64::try_from(tabs.len())?.max(1);
    let protocol = NonZeroU32::new(22).ok_or("non-zero protocol")?;
    Ok(HerdrSnapshot::new(HerdrSnapshotInput {
        active_issue_sessions: Vec::new(),
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol,
        counters: SnapshotCounters {
            workspaces: workspace_count,
            tabs: tab_count,
            panes: count.max(1),
            agents: count,
            idle: counts[0],
            working: counts[1],
            blocked: counts[2],
            done: counts[3],
            unknown: counts[4],
        },
        agents,
    })?)
}

pub(crate) fn blocked_agent(
    terminal_id: &str,
    workspace_id: &str,
    repo: Option<&str>,
    issue_key: Option<&str>,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:tab"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:pane"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Blocked,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
        issue_key: issue_key.map(TicketKey::parse).transpose()?,
        repository: repo.map(RepositoryId::parse).transpose()?,
    }))
}

pub(crate) struct StaticHerdr {
    snapshot: Result<HerdrSnapshot, String>,
    worktrees: Vec<ActiveWorktree>,
    recent_output: BTreeMap<String, String>,
}

impl StaticHerdr {
    pub(crate) fn ok() -> Result<Self, Box<dyn Error>> {
        Ok(Self::from_snapshot(empty_herdr()?))
    }

    pub(crate) const fn from_snapshot(snapshot: HerdrSnapshot) -> Self {
        Self {
            snapshot: Ok(snapshot),
            worktrees: Vec::new(),
            recent_output: BTreeMap::new(),
        }
    }

    pub(crate) fn failing(message: &str) -> Self {
        Self {
            snapshot: Err(message.to_owned()),
            worktrees: Vec::new(),
            recent_output: BTreeMap::new(),
        }
    }

    pub(crate) fn with_worktrees(mut self, worktrees: Vec<ActiveWorktree>) -> Self {
        self.worktrees = worktrees;
        self
    }

    pub(crate) fn with_recent_output(mut self, terminal_id: &str, output: &str) -> Self {
        self.recent_output
            .insert(terminal_id.to_owned(), output.to_owned());
        self
    }
}

impl HerdrSource for StaticHerdr {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        match &self.snapshot {
            Ok(snapshot) => Ok(snapshot.clone()),
            Err(message) => Err(HerdrError::CommandFailed {
                status_code: Some(1),
                stderr: message.clone(),
            }),
        }
    }

    fn read_snapshot_with_worktrees(
        &self,
    ) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), HerdrError> {
        Ok((self.read_snapshot()?, self.worktrees.clone()))
    }

    fn read_recent_agent_output(&self, agent: &AgentSnapshot) -> Option<String> {
        self.recent_output
            .get(agent.terminal_id().as_str())
            .cloned()
    }
}
