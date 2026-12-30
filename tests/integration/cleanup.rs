use std::num::NonZeroU32;

use agent_supervisor_domain::{HerdrId, NonEmptyText, SCHEMA_VERSION};
use agent_supervisor_process::herdr::{
    AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrSnapshot, HerdrSnapshotInput,
    SnapshotCounters,
};

mod completion_confirm;
mod completion_confirm_basic;
mod completion_confirm_transitions;
mod fixture;
mod guards;
mod human_questions;
mod launch_questions;
mod legacy_recovery;
mod missing_worktree;
mod ports;
mod publication;
mod recovery;
mod review_followup;
mod review_merge;
mod review_merge_basic;
mod review_merge_forges;
mod review_merge_guards;
mod review_stop;
mod review_stop_guards;
mod review_verdict;
mod squash;
mod stale_decisions;
mod working_branch;

pub(crate) fn snapshot_with_seq(
    status: AgentStatus,
    unresolved: bool,
    completion_seq: Option<u64>,
) -> ports::TestResult<HerdrSnapshot> {
    let agent = AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse("terminal-1")?,
        workspace_id: HerdrId::parse("w1")?,
        tab_id: HerdrId::parse("w1:t1")?,
        pane_id: HerdrId::parse("w1:p1")?,
        status,
        agent: Some(NonEmptyText::parse("codex")?),
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq,
        repository: None,
        issue_key: None,
    });
    let snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("test")?,
        protocol: NonZeroU32::MIN,
        counters: SnapshotCounters {
            workspaces: 1,
            tabs: 1,
            panes: 1,
            agents: 1,
            idle: u64::from(status == AgentStatus::Idle),
            working: u64::from(status == AgentStatus::Working),
            blocked: u64::from(status == AgentStatus::Blocked),
            done: u64::from(status == AgentStatus::Done),
            unknown: u64::from(status == AgentStatus::Unknown),
        },
        agents: vec![agent],
        active_issue_sessions: Vec::new(),
    })?;
    Ok(if unresolved {
        snapshot.with_unresolved_workspaces(vec![HerdrId::parse("w1")?], Vec::new())
    } else {
        snapshot
    })
}
