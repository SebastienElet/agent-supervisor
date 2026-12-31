use std::{collections::BTreeMap, path::PathBuf};

use agent_supervisor_domain::TicketKey;
use agent_supervisor_runtime::run::BlockedScope;
use agent_supervisor_store::planning::Execution;

use super::helpers::{active_worktree, agent_for_repo};
use super::*;

fn test_execution(decision_id: &str, terminal_id: &str) -> Execution {
    Execution {
        profile: None,
        decision_id: decision_id.to_owned(),
        workflow: "ticket".to_owned(),
        step: "start".to_owned(),
        terminal_id: terminal_id.to_owned(),
        runtime: agent_supervisor_domain::HerdrRuntime::Tui,
        before_seq: 0,
        before_completion: None,
        submitted: true,
        verified: true,
        expects_pr: true,
        completion: None,
    }
}

fn agent_with_issue(
    terminal_id: &str,
    workspace_id: &str,
    issue_key: &str,
) -> Result<AgentSnapshot, Box<dyn Error>> {
    Ok(AgentSnapshot::new(AgentSnapshotInput {
        terminal_id: HerdrId::parse(terminal_id)?,
        workspace_id: HerdrId::parse(workspace_id)?,
        tab_id: HerdrId::parse(format!("{workspace_id}:t1"))?,
        pane_id: HerdrId::parse(format!("{workspace_id}:p1"))?,
        agent: Some(NonEmptyText::parse("codex")?),
        status: AgentStatus::Blocked,
        focused: false,
        revision: 1,
        state_change_seq: 1,
        completion_seq: None,
        issue_key: Some(TicketKey::parse(issue_key)?),
        repository: None,
    }))
}

#[test]
fn empty_scope_root_worktree_and_fallback_identities_behave_fail_closed()
-> Result<(), Box<dyn Error>> {
    let mut scope_with_root = BlockedScope::default();
    scope_with_root.worktrees.insert(PathBuf::from("/"));

    let agent_repo = agent_for_repo(
        "term_repo",
        "w1",
        "w1:p1",
        AgentStatus::Blocked,
        5,
        Some("acme/service"),
    )?;
    let agent_unlinked = agent_for_repo(
        "term_unlinked",
        "w2",
        "w2:p1",
        AgentStatus::Blocked,
        5,
        None,
    )?;
    let wt_unlinked = active_worktree(
        "w2",
        PathBuf::from("/tmp/some-project"),
        None,
        AgentStatus::Blocked,
        None,
    )?;
    let empty_execs = BTreeMap::new();

    assert!(!BlockedScope::default().matches_herdr_agent(&agent_repo, &[], &empty_execs));
    assert!(!scope_with_root.matches_herdr_agent(
        &agent_unlinked,
        std::slice::from_ref(&wt_unlinked),
        &empty_execs,
    ));

    let scope = BlockedScope::from_repositories([RepositoryId::parse("acme/service")?]);
    let agent_issue = agent_with_issue("term_issue", "w3", "acme/service#42")?;
    let agent_linear = agent_with_issue("term_linear", "w4", "ENG-42")?;
    assert!(scope.matches_herdr_agent(&agent_issue, &[], &empty_execs));
    assert!(!scope.matches_herdr_agent(&agent_linear, &[], &empty_execs));

    let execs = BTreeMap::from([(
        "acme/service#99".to_owned(),
        test_execution("d1", "term_unlinked"),
    )]);
    assert!(scope.matches_herdr_agent(&agent_unlinked, &[], &execs));

    let other_execs = BTreeMap::from([(
        "other/repo#99".to_owned(),
        test_execution("d2", "term_unlinked"),
    )]);
    assert!(!scope.matches_herdr_agent(&agent_unlinked, &[], &other_execs));
    Ok(())
}
