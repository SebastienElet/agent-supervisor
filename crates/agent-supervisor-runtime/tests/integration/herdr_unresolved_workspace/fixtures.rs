use std::{error::Error, num::NonZeroU32, path::PathBuf};

use agent_supervisor_domain::{
    ErrorCode, HerdrId, NonEmptyText, PartialError, PartialErrorScope, RepositoryId,
    SCHEMA_VERSION, TicketKey,
};
use agent_supervisor_process::herdr::{
    ActiveWorktree, AgentSnapshot, AgentSnapshotInput, AgentStatus, HerdrSnapshot,
    HerdrSnapshotInput, SnapshotCounters,
};

pub(super) fn build_snapshot(
    w2_status: AgentStatus,
    w2_unresolved: bool,
) -> Result<(HerdrSnapshot, Vec<ActiveWorktree>), Box<dyn Error>> {
    let repo = RepositoryId::parse("acme-corp/service")?;
    let w1_id = HerdrId::parse("w1")?;
    let w2_id = HerdrId::parse("w2")?;
    let agents = vec![
        AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("term_0001")?,
            workspace_id: w1_id.clone(),
            tab_id: HerdrId::parse("w1:t1")?,
            pane_id: HerdrId::parse("w1:p1")?,
            agent: Some(NonEmptyText::parse("codex")?),
            status: AgentStatus::Working,
            focused: false,
            revision: 1,
            state_change_seq: 10,
            completion_seq: None,
            issue_key: Some(TicketKey::parse("acme-corp/service#11")?),
            repository: Some(repo.clone()),
        }),
        AgentSnapshot::new(AgentSnapshotInput {
            terminal_id: HerdrId::parse("term_0002")?,
            workspace_id: w2_id.clone(),
            tab_id: HerdrId::parse("w2:t1")?,
            pane_id: HerdrId::parse("w2:p1")?,
            agent: Some(NonEmptyText::parse("codex")?),
            status: w2_status,
            focused: false,
            revision: 2,
            state_change_seq: 20,
            completion_seq: Some(20),
            issue_key: (!w2_unresolved)
                .then(|| TicketKey::parse("acme-corp/service#22"))
                .transpose()?,
            repository: (!w2_unresolved).then_some(repo.clone()),
        }),
    ];
    let counters = SnapshotCounters {
        workspaces: 2,
        tabs: 2,
        panes: 2,
        agents: 2,
        idle: u64::from(w2_status == AgentStatus::Idle),
        working: 1 + u64::from(w2_status == AgentStatus::Working),
        blocked: u64::from(w2_status == AgentStatus::Blocked),
        done: u64::from(w2_status == AgentStatus::Done),
        unknown: u64::from(w2_status == AgentStatus::Unknown),
    };
    let mut snapshot = HerdrSnapshot::new(HerdrSnapshotInput {
        schema_version: SCHEMA_VERSION,
        herdr_version: NonEmptyText::parse("0.9.5")?,
        protocol: NonZeroU32::new(22).ok_or("protocol")?,
        counters,
        agents,
        active_issue_sessions: if w2_unresolved {
            vec![TicketKey::parse("acme-corp/service#11")?]
        } else {
            vec![
                TicketKey::parse("acme-corp/service#11")?,
                TicketKey::parse("acme-corp/service#22")?,
            ]
        },
    })?;
    if w2_unresolved {
        snapshot = snapshot.with_unresolved_workspaces(
            vec![w2_id.clone()],
            vec![PartialError::new(
                PartialErrorScope::HerdrWorkspace {
                    workspace_id: w2_id.clone(),
                },
                Some(ErrorCode::parse("herdr_git_command_timeout")?),
                NonEmptyText::parse(
                    "herdr workspace `w2` git command `config --local --get remote.origin.url` timed out after 2s",
                )?,
            )],
        );
    }
    let worktrees = vec![
        ActiveWorktree {
            workspace_id: w1_id,
            checkout_path: PathBuf::from("/tmp/ws1"),
            repo_root: Some(PathBuf::from("/tmp/repo")),
            agent_status: AgentStatus::Working,
            repository: Some(repo.clone()),
            issue_key: Some(TicketKey::parse("acme-corp/service#11")?),
        },
        ActiveWorktree {
            workspace_id: w2_id,
            checkout_path: PathBuf::from("/tmp/ws2"),
            repo_root: Some(PathBuf::from("/tmp/repo")),
            agent_status: if w2_unresolved {
                AgentStatus::Unknown
            } else {
                w2_status
            },
            repository: (!w2_unresolved).then_some(repo),
            issue_key: (!w2_unresolved)
                .then(|| TicketKey::parse("acme-corp/service#22"))
                .transpose()?,
        },
    ];
    Ok((snapshot, worktrees))
}
