use super::*;

#[test]
fn reader_correlates_live_issue_worktrees_using_local_git_without_retaining_paths()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("issue-sessions")?;
    let checkout = tmp.path().join("checkout");
    fs::create_dir(&checkout)?;
    for args in [
        vec!["init", "--quiet", "--initial-branch", "issue-11-status"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/acme-corp/service.git",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&checkout)
                .args(args)
                .status()?
                .success()
        );
    }
    let mut raw: Value = serde_json::from_str(MIXED_FIXTURE)?;
    *raw.pointer_mut("/result/snapshot/workspaces/0/worktree/checkout_path")
        .ok_or("checkout path")? = json!(checkout);
    let fixture = tmp.path().join("snapshot.json");
    fs::write(&fixture, serde_json::to_vec(&raw)?)?;
    let program = tmp.path().join("herdr");
    support::write_executable(
        &program,
        &format!("#!/bin/sh\n/bin/cat '{}'\n", fixture.display()),
    )?;
    let reader = HerdrSnapshotReader::with_program(program);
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
        for args in [
            vec!["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
            vec!["remote", "set-url", "origin", remote],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&checkout)
                    .args(args)
                    .status()?
                    .success()
            );
        }
        assert_eq!(
            reader.read_snapshot()?.active_issue_sessions(),
            snapshot.active_issue_sessions()
        );
    }
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .status()?
            .success()
    );
    let unlinked = reader.read_snapshot()?;
    assert_unlinked_repository(&unlinked)?;
    Ok(())
}

fn assert_unlinked_repository(
    unlinked: &agent_supervisor_process::herdr::HerdrSnapshot,
) -> Result<(), Box<dyn Error>> {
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
