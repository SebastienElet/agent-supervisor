use std::{fs, path::Path};

use agent_supervisor_domain::TicketKey;
use agent_supervisor_process::herdr::{HerdrId, HerdrSnapshot, HerdrSnapshotReader};
use serde_json::{Value, json};

use super::support::{
    MIXED_FIXTURE, NO_AGENTS_FIXTURE, TempDir, TestResult, init_git_checkout, parse_fixture_json,
    run_git, set_snapshot_field, set_snapshot_item_field, two_workspace_payload, write_executable,
    write_snapshot_herdr,
};

const GITHUB_REMOTE: &str = "https://github.com/acme-corp/service.git";

#[test]
fn surviving_worktree_requires_a_present_agent_to_count_as_an_active_issue_session() -> TestResult {
    let tmp = TempDir::new("surviving-worktree")?;
    let checkout = tmp.path().join("checkout");
    init_git_checkout(&checkout, "issue-11-status", GITHUB_REMOTE)?;

    let fixture = tmp.path().join("snapshot.json");
    let program = write_executable(
        tmp.path(),
        "herdr",
        &format!("#!/bin/sh\n/bin/cat '{}'\n", fixture.display()),
    )?;
    let reader = HerdrSnapshotReader::with_program(program);
    for (has_agent_row, agent, status, completion_seq, expected) in [
        (false, None, "unknown", None, false),
        (true, None, "unknown", None, false),
        (true, Some("codex"), "idle", None, true),
        (true, Some("codex"), "idle", Some(1), false),
        (true, Some("codex"), "working", Some(1), true),
        (true, Some("codex"), "blocked", None, true),
        (true, Some("codex"), "unknown", None, true),
        (true, Some("codex"), "done", Some(1), false),
    ] {
        let mut raw = parse_fixture_json(NO_AGENTS_FIXTURE)?;
        set_snapshot_item_field(
            &mut raw,
            "workspaces",
            0,
            "worktree",
            json!({ "checkout_path": checkout }),
        )?;
        if has_agent_row {
            let pane = raw.pointer("/result/snapshot/panes/0").ok_or("pane")?;
            let agents = json!([{
                "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
                "terminal_id": pane["terminal_id"], "pane_id": pane["pane_id"],
                "focused": pane["focused"], "revision": pane["revision"],
                "agent": agent, "agent_status": status, "state_change_seq": 2,
                "completion_seq": completion_seq,
            }]);
            set_snapshot_field(&mut raw, "agents", agents)?;
            set_snapshot_item_field(&mut raw, "panes", 0, "agent", json!(agent))?;
            set_snapshot_item_field(&mut raw, "panes", 0, "agent_status", json!(status))?;
        }
        fs::write(&fixture, serde_json::to_vec(&raw)?)?;
        let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;
        assert!(snapshot.partial_errors().is_empty());
        assert_eq!(
            snapshot
                .active_issue_sessions()
                .contains(&TicketKey::parse("acme-corp/service#11")?),
            expected,
            "{agent:?} {status}"
        );
        assert_eq!(snapshot.agents().len(), usize::from(has_agent_row));
        if agent.is_none() {
            assert_eq!(worktrees.len(), 1);
        }
    }
    Ok(())
}

#[test]
fn reader_correlates_live_issue_worktrees_using_local_git_without_retaining_paths() -> TestResult {
    let tmp = TempDir::new("issue-sessions")?;
    let checkout = tmp.path().join("checkout");
    init_git_checkout(&checkout, "issue-11-status", GITHUB_REMOTE)?;

    let mut raw: Value = serde_json::from_str(MIXED_FIXTURE)?;
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/checkout_path")
        .ok_or("checkout path")? = json!(checkout);
    let reader = HerdrSnapshotReader::with_program(write_snapshot_herdr(tmp.path(), &raw)?);
    let snapshot = reader.read_snapshot()?;
    assert_eq!(
        snapshot
            .active_issue_sessions()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["acme-corp/service#11"]
    );
    let blocked_agent = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0001")?)
        .ok_or("blocked agent")?;
    assert_eq!(
        blocked_agent
            .issue_key()
            .map(ToString::to_string)
            .as_deref(),
        Some("acme-corp/service#11")
    );
    let unrelated_agent = snapshot
        .agent_by_terminal(&HerdrId::parse("term_0004")?)
        .ok_or("unrelated agent")?;
    assert!(unrelated_agent.issue_key().is_none());
    let serialized = serde_json::to_string(&snapshot)?;
    assert!(!serialized.contains(checkout.to_str().ok_or("path")?));
    for (branch, remote) in [
        ("issue/11-status", "git@github.com:acme-corp/service.git"),
        (
            "issues/11-status",
            "ssh://git@github.com/acme-corp/service.git",
        ),
    ] {
        run_git(
            &checkout,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
        )?;
        run_git(&checkout, &["remote", "set-url", "origin", remote])?;
        assert_eq!(
            reader.read_snapshot()?.active_issue_sessions(),
            snapshot.active_issue_sessions()
        );
    }
    run_git(&checkout, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    assert_unlinked_repository(&reader.read_snapshot()?)?;
    Ok(())
}

#[test]
fn reader_returns_active_worktrees_including_unreadable_without_leaking_in_snapshot() -> TestResult
{
    let tmp = TempDir::new("active-worktrees")?;
    let checkout = tmp.path().join("checkout");
    init_git_checkout(&checkout, "issue-11-status", GITHUB_REMOTE)?;
    let missing = tmp.path().join("missing-checkout");
    let raw = two_workspace_payload(&checkout, &missing)?;
    let reader = HerdrSnapshotReader::with_program(write_snapshot_herdr(tmp.path(), &raw)?);
    let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;
    let serialized = serde_json::to_string(&snapshot)?;
    assert!(!serialized.contains(checkout.to_str().ok_or("path")?));
    assert_eq!(worktrees.len(), 2);
    let first = worktrees.first().ok_or("first worktree")?;
    assert_eq!(first.workspace_id.as_str(), "w1");
    assert_eq!(first.checkout_path, checkout);
    assert_eq!(
        first.issue_key.as_ref().map(ToString::to_string).as_deref(),
        Some("acme-corp/service#11")
    );
    let second = worktrees.get(1).ok_or("second worktree")?;
    assert_eq!(second.workspace_id.as_str(), "w2");
    assert_eq!(second.checkout_path, missing);
    Ok(())
}

fn assert_unlinked_repository(unlinked: &HerdrSnapshot) -> TestResult {
    assert!(unlinked.active_issue_sessions().is_empty());
    assert_eq!(
        unlinked
            .agent_by_terminal(&HerdrId::parse("term_0001")?)
            .and_then(|agent| agent.repository())
            .map(ToString::to_string)
            .as_deref(),
        Some("acme-corp/service")
    );
    assert!(
        unlinked
            .agents()
            .iter()
            .all(|agent| agent.issue_key().is_none())
    );
    Ok(())
}

#[test]
fn reader_resolves_bitbucket_remotes_and_repo_root_while_rejecting_foreign_hosts() -> TestResult {
    let tmp = TempDir::new("bitbucket-and-repo-root")?;
    let checkout = tmp.path().join("checkout");
    let repo_root = tmp.path().join("repo-root");
    init_git_checkout(
        &checkout,
        "issue-11-status",
        "git@bitbucket.org:acme-corp/service.git",
    )?;
    fs::create_dir(&repo_root)?;
    let mut raw: Value = serde_json::from_str(MIXED_FIXTURE)?;
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/checkout_path")
        .ok_or("checkout path")? = json!(checkout);
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/repo_root")
        .ok_or("repo_root")? = json!(repo_root);
    let reader = HerdrSnapshotReader::with_program(write_snapshot_herdr(tmp.path(), &raw)?);

    for (remote, expected_repo) in [
        (
            "git@bitbucket.org:acme-corp/service.git",
            Some("acme-corp/service"),
        ),
        (
            "https://user@bitbucket.org/acme-corp/service.git",
            Some("acme-corp/service"),
        ),
        (
            "ssh://git@bitbucket.org/acme-corp/service.git",
            Some("acme-corp/service"),
        ),
        ("https://evil-bitbucket.org/acme-corp/service.git", None),
        ("https://@bitbucket.org/acme-corp/service.git", None),
        ("https://gitlab.com/acme-corp/service.git", None),
    ] {
        run_git(&checkout, &["remote", "set-url", "origin", remote])?;
        let (snapshot, worktrees) = reader.read_snapshot_with_worktrees()?;
        let agent = snapshot
            .agent_by_terminal(&HerdrId::parse("term_0001")?)
            .ok_or("agent")?;
        assert_eq!(
            agent.repository().map(ToString::to_string).as_deref(),
            expected_repo,
            "unexpected repository for remote {remote}"
        );
        assert!(agent.issue_key().is_none());
        let first = worktrees.first().ok_or("first worktree")?;
        assert_eq!(first.repo_root.as_deref(), Some(repo_root.as_path()));
    }
    assert_linear_branch_on_bitbucket(&checkout, &reader)?;
    Ok(())
}

fn assert_linear_branch_on_bitbucket(checkout: &Path, reader: &HerdrSnapshotReader) -> TestResult {
    run_git(
        checkout,
        &[
            "remote",
            "set-url",
            "origin",
            "git@bitbucket.org:acme-corp/service.git",
        ],
    )?;
    run_git(
        checkout,
        &["symbolic-ref", "HEAD", "refs/heads/ACME-42-workflow"],
    )?;
    let (linear_snapshot, _) = reader.read_snapshot_with_worktrees()?;
    assert_eq!(
        linear_snapshot
            .active_issue_sessions()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["ACME-42"]
    );
    Ok(())
}
