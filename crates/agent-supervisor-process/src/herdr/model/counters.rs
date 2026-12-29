use serde::{Deserialize, Serialize};

use agent_supervisor_domain::AgentStatus;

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

    pub(super) const fn matches_statuses(self, total: u64, counts: AgentStatusCounts) -> bool {
        self.agents == total
            && self.idle == counts.idle
            && self.working == counts.working
            && self.blocked == counts.blocked
            && self.done == counts.done
            && self.unknown == counts.unknown
    }

    pub(super) const fn set_statuses(&mut self, counts: AgentStatusCounts) {
        self.idle = counts.idle;
        self.working = counts.working;
        self.blocked = counts.blocked;
        self.done = counts.done;
        self.unknown = counts.unknown;
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct AgentStatusCounts {
    pub idle: u64,
    pub working: u64,
    pub blocked: u64,
    pub done: u64,
    pub unknown: u64,
}

impl AgentStatusCounts {
    pub(super) fn tally(statuses: impl IntoIterator<Item = AgentStatus>) -> Self {
        let mut counts = Self::default();
        for status in statuses {
            counts.record(status);
        }
        counts
    }

    pub(super) const fn record(&mut self, status: AgentStatus) {
        match status {
            AgentStatus::Idle => self.idle = self.idle.saturating_add(1),
            AgentStatus::Working => self.working = self.working.saturating_add(1),
            AgentStatus::Blocked => self.blocked = self.blocked.saturating_add(1),
            AgentStatus::Done => self.done = self.done.saturating_add(1),
            AgentStatus::Unknown => self.unknown = self.unknown.saturating_add(1),
        }
    }
}
