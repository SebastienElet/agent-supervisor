use super::*;

#[test]
fn merged_pr_removes_only_its_checkout_and_branches_once() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(fixture.repo.exists());
    assert!(!fixture.local_branch_exists()?);
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    let events = fixture.events()?;
    assert!(events.as_array().is_some_and(|events| events.len() >= 3));
    fixture.run()?;
    assert_eq!(fixture.events()?, events);
    let top = fixture.command(&["top", "--snapshot"])?;
    assert!(String::from_utf8(top.stdout)?.contains("cleanup"));
    Ok(())
}

#[test]
fn squash_merge_cleans_up_when_unrelated_commits_land_on_main() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(true)?;
    fs::write(fixture.repo.join("shared.txt"), "later main change\n")?;
    git(&fixture.repo, &["commit", "-am", "unrelated main change"])?;
    git(&fixture.repo, &["push", "origin", "main"])?;
    fixture.observe_merge()?;
    assert!(fixture.root.join("removed").exists());
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    Ok(())
}

#[test]
fn dirty_or_untracked_checkout_keeps_workspace_until_clean() -> Result<(), Box<dyn Error>> {
    for (name, contents) in [("feature.txt", "modified"), ("untracked.txt", "untracked")] {
        let fixture = Fixture::new(false)?;
        fs::write(fixture.checkout.join(name), contents)?;
        fixture.observe_merge()?;
        fixture.assert_preserved("dirty_worktree")?;
        if name == "feature.txt" {
            git(&fixture.checkout, &["restore", "feature.txt"])?;
        } else {
            fs::remove_file(fixture.checkout.join(name))?;
        }
        fixture.run()?;
        assert!(!fixture.checkout.exists());
        assert!(!fixture.local_branch_exists()?);
    }
    Ok(())
}

#[test]
fn working_agent_keeps_workspace_until_settled() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fixture.edit("workspaces.json", |value| {
        *value
            .pointer_mut("/result/workspaces/0/agent_status")
            .ok_or("fixture field")? = json!("working");
        Ok(())
    })?;
    fixture.observe_merge()?;
    fixture.assert_preserved("agent_working")?;
    fixture.edit("workspaces.json", |value| {
        *value
            .pointer_mut("/result/workspaces/0/agent_status")
            .ok_or("fixture field")? = json!("done");
        Ok(())
    })?;
    fixture.run()?;
    assert!(!fixture.checkout.exists());
    Ok(())
}

#[test]
fn locked_worktree_keeps_workspace() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    git(
        &fixture.repo,
        &["worktree", "lock", fixture.checkout.to_str().ok_or("path")?],
    )?;
    fixture.observe_merge()?;
    fixture.assert_preserved("worktree_locked")?;
    Ok(())
}

#[test]
fn merge_commit_must_be_reachable_from_fetched_main() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    git(&fixture.repo, &["branch", "unmerged-result"])?;
    git(&fixture.repo, &["checkout", "unmerged-result"])?;
    git(
        &fixture.repo,
        &["commit", "--allow-empty", "-m", "not on main"],
    )?;
    let unmerged = git(&fixture.repo, &["rev-parse", "HEAD"])?;
    git(&fixture.repo, &["checkout", "main"])?;
    fixture.edit("pr.json", |pr| {
        *pr.pointer_mut("/mergeCommit/oid").ok_or("fixture merge")? = json!(unmerged);
        Ok(())
    })?;
    fixture.observe_merge()?;
    fixture.assert_preserved("merge_not_on_main")?;
    Ok(())
}

#[test]
fn metadata_timeout_keeps_checkout_and_workspace() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fixture.run()?;
    fixture.hide_pr()?;
    fs::write(fixture.root.join("delay"), "")?;
    let config = fixture.root.join("sources.toml");
    let output = fixture.command(&[
        "run",
        "--observation-only",
        "--no-issues",
        "--timeout-secs",
        "1",
        "--config",
        config.to_str().ok_or("path")?,
    ])?;
    assert!(output.status.success());
    assert!(fixture.checkout.exists());
    assert!(fixture.local_branch_exists()?);
    assert!(!fixture.root.join("removed").exists());
    assert!(fixture.events()?.as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event.get("outcome") == Some(&json!("skipped:command_timeout")))
    }));
    fs::remove_file(fixture.root.join("delay"))?;
    fixture.run()?;
    assert!(!fixture.checkout.exists());
    Ok(())
}

#[test]
fn squash_merge_cleans_up_when_main_moves_ahead_on_same_file() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(true)?;
    fs::write(fixture.repo.join("feature.txt"), "changed since squash\n")?;
    git(&fixture.repo, &["commit", "-am", "change merged file"])?;
    git(&fixture.repo, &["push", "origin", "main"])?;
    fixture.observe_merge()?;
    assert!(fixture.root.join("removed").exists());
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    let events = fixture.events()?;
    assert!(events.as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event.get("outcome") == Some(&json!("remote_branch_deleted")))
    }));
    fixture.run()?;
    assert_eq!(fixture.events()?, events);
    Ok(())
}

#[test]
fn failed_removal_keeps_branches_and_can_be_retried() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fs::write(fixture.root.join("refuse"), "")?;
    fixture.observe_merge()?;
    fixture.assert_preserved("worktree_removal_failed")?;
    fs::remove_file(fixture.root.join("refuse"))?;
    fixture.run()?;
    assert!(!fixture.local_branch_exists()?);
    Ok(())
}

#[test]
fn interrupted_successful_removal_recovers_from_persisted_target() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fs::write(fixture.root.join("interrupt"), "")?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(fixture.local_branch_exists()?);
    fixture.run()?;
    assert!(!fixture.local_branch_exists()?);
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    Ok(())
}

#[test]
fn failed_remote_delete_recovers_after_local_branch_is_gone() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    support::write_executable(
        &fixture.remote.join("hooks/pre-receive"),
        "#!/bin/sh\nexit 1\n",
    )?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
    assert!(!git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    fs::remove_file(fixture.remote.join("hooks/pre-receive"))?;
    fixture.run()?;
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    Ok(())
}

#[test]
fn reused_local_or_remote_branch_is_preserved() -> Result<(), Box<dyn Error>> {
    for squash in [false, true] {
        for remote in [false, true] {
            let fixture = Fixture::new(squash)?;
            if remote {
                git(
                    &fixture.remote,
                    &[
                        "update-ref",
                        "refs/heads/issue-41-feature",
                        &git(&fixture.repo, &["rev-parse", "main"])?,
                    ],
                )?;
            } else {
                fs::write(fixture.checkout.join("new.txt"), "unmerged\n")?;
                git(&fixture.checkout, &["add", "."])?;
                git(&fixture.checkout, &["commit", "-m", "new work"])?;
            }
            fixture.observe_merge()?;
            if remote {
                assert!(
                    !git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty()
                );
                assert!(fixture.events()?.as_array().is_some_and(|events| {
                    events.iter().any(|event| {
                        event.get("outcome") == Some(&json!("skipped:remote_branch_changed"))
                    })
                }));
            } else {
                fixture.assert_preserved("branch_changed")?;
            }
        }
    }
    Ok(())
}

#[test]
fn already_deleted_remote_branch_is_success() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    git(&fixture.remote, &["branch", "-D", "issue-41-feature"])?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
    let events = fixture.events()?;
    fixture.run()?;
    assert_eq!(fixture.events()?, events);
    Ok(())
}

#[test]
fn different_branch_or_repository_never_matches_workspace() -> Result<(), Box<dyn Error>> {
    for foreign_repo in [false, true] {
        let fixture = Fixture::new(false)?;
        if foreign_repo {
            git(
                &fixture.repo,
                &[
                    "config",
                    "remote.origin.url",
                    "https://github.com/acme-corp/other.git",
                ],
            )?;
        } else {
            fixture.edit("pr.json", |value| {
                *value.pointer_mut("/headRefName").ok_or("fixture field")? =
                    json!("another-branch");
                Ok(())
            })?;
        }
        fixture.observe_merge()?;
        fixture.assert_preserved("workspace_not_found")?;
    }
    Ok(())
}

#[test]
fn unsupported_merge_targets_and_forks_are_skipped() -> Result<(), Box<dyn Error>> {
    for fork in [false, true] {
        let fixture = Fixture::new(false)?;
        fixture.edit("pr.json", |value| {
            if fork {
                *value
                    .pointer_mut("/isCrossRepository")
                    .ok_or("fixture field")? = json!(true);
            } else {
                *value.pointer_mut("/baseRefName").ok_or("fixture field")? = json!("develop");
            }
            Ok(())
        })?;
        fixture.observe_merge()?;
        fixture.assert_preserved("unsupported_pull_request")?;
    }
    Ok(())
}
