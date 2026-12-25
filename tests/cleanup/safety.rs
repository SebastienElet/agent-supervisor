use super::*;

#[test]
fn failed_fetch_keeps_everything() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    git(
        &fixture.repo,
        &[
            "config",
            &format!("url.{}.insteadOf", fixture.remote.display()),
            "disabled",
        ],
    )?;
    git(
        &fixture.repo,
        &[
            "config",
            &format!(
                "url.{}.insteadOf",
                fixture.root.join("absent.git").display()
            ),
            "https://github.com/acme-corp/service.git",
        ],
    )?;
    fixture.observe_merge()?;
    fixture.assert_preserved("git_mutation_failed")?;
    Ok(())
}

#[test]
fn malformed_metadata_and_workspace_lists_fail_closed() -> Result<(), Box<dyn Error>> {
    for name in ["pr.json", "workspaces.json"] {
        let fixture = Fixture::new(false)?;
        fs::write(fixture.root.join(name), "{}")?;
        fixture.observe_merge()?;
        fixture.assert_preserved(if name == "pr.json" {
            "invalid_pull_request"
        } else {
            "invalid_workspace_list"
        })?;
    }
    Ok(())
}

#[test]
fn staged_changes_keep_workspace() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fs::write(fixture.checkout.join("feature.txt"), "staged change\n")?;
    git(&fixture.checkout, &["add", "feature.txt"])?;
    fixture.observe_merge()?;
    fixture.assert_preserved("dirty_worktree")?;
    Ok(())
}

#[test]
fn dry_run_pause_and_cli_only_sources_never_clean_up() -> Result<(), Box<dyn Error>> {
    for mode in ["dry-run", "paused", "cli-only"] {
        let fixture = Fixture::new(false)?;
        let config = fixture.root.join("config.toml");
        let mut args = vec![
            "run",
            "--observation-only",
            "--json",
            "--no-issues",
            "--config",
            config.to_str().ok_or("path")?,
        ];
        if mode == "dry-run" {
            args.push("--dry-run");
        }
        if mode == "cli-only" {
            fs::write(&config, "version = 1\n")?;
            args.extend(["--repo", "acme-corp/service"]);
        }
        assert!(fixture.command(&args)?.status.success());
        fixture.hide_pr()?;
        if mode == "paused" {
            let store = agent_supervisor_store::store::StateStore::new(
                fixture.root.join("state"),
                agent_supervisor_store::store::RunMode::Live,
            );
            agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
        }
        assert!(fixture.command(&args)?.status.success());
        assert!(fixture.checkout.exists());
        assert!(fixture.local_branch_exists()?);
        assert!(!fixture.root.join("removed").exists());
    }
    Ok(())
}

#[test]
fn disappearing_open_or_closed_pr_is_not_a_merge() -> Result<(), Box<dyn Error>> {
    for state in ["OPEN", "CLOSED"] {
        let fixture = Fixture::new(false)?;
        fixture.edit("pr.json", |pr| {
            *pr.pointer_mut("/state").ok_or("fixture field")? = json!(state);
            *pr.pointer_mut("/mergeCommit").ok_or("fixture field")? = Value::Null;
            Ok(())
        })?;
        fixture.observe_merge()?;
        assert!(fixture.checkout.exists());
        assert!(fixture.local_branch_exists()?);
        assert_eq!(fixture.events()?, json!([]));
    }
    Ok(())
}

#[test]
fn duplicate_workspace_and_primary_checkout_are_never_removed() -> Result<(), Box<dyn Error>> {
    for duplicate in [false, true] {
        let fixture = Fixture::new(false)?;
        fixture.edit("workspaces.json", |value| {
            if duplicate {
                let mut other = value
                    .pointer("/result/workspaces/0")
                    .ok_or("fixture workspace")?
                    .clone();
                *other
                    .get_mut("workspace_id")
                    .ok_or("fixture workspace ID")? = json!("w3");
                if let Some(workspaces) = value
                    .pointer_mut("/result/workspaces")
                    .and_then(Value::as_array_mut)
                {
                    workspaces.push(other);
                }
            } else {
                *value
                    .pointer_mut("/result/workspaces/0/worktree/checkout_path")
                    .ok_or("fixture field")? = json!(fixture.repo);
                *value
                    .pointer_mut("/result/workspaces/0/worktree/is_linked_worktree")
                    .ok_or("fixture field")? = json!(false);
            }
            Ok(())
        })?;
        fixture.observe_merge()?;
        fixture.assert_preserved(if duplicate {
            "ambiguous_workspace"
        } else {
            "workspace_not_found"
        })?;
    }
    Ok(())
}

#[test]
fn local_branch_delete_failure_keeps_remote_and_recovers() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fs::write(
        fixture.repo.join(".git/refs/heads/issue-41-feature.lock"),
        "",
    )?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(fixture.local_branch_exists()?);
    assert!(!git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    fs::remove_file(fixture.repo.join(".git/refs/heads/issue-41-feature.lock"))?;
    fixture.run()?;
    assert!(!fixture.local_branch_exists()?);
    Ok(())
}

#[test]
fn remote_pushurl_cannot_redirect_branch_deletion() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    let foreign = fixture.root.join("other.git");
    git(
        &fixture.root,
        &[
            "clone",
            "--bare",
            fixture.remote.to_str().ok_or("path")?,
            foreign.to_str().ok_or("path")?,
        ],
    )?;
    git(
        &fixture.repo,
        &[
            "config",
            "remote.origin.pushurl",
            foreign.to_str().ok_or("path")?,
        ],
    )?;
    fixture.observe_merge()?;
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    assert!(!git(&foreign, &["branch", "--list", "issue-41-feature"])?.is_empty());
    Ok(())
}

#[test]
fn squash_deletions_renames_and_literal_pathnames_clean_up() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(true)?;
    git(&fixture.checkout, &["mv", "feature.txt", ":(glob)*.txt"])?;
    git(&fixture.checkout, &["rm", "shared.txt"])?;
    git(&fixture.checkout, &["commit", "-m", "rename and delete"])?;
    git(&fixture.checkout, &["push", "origin", "issue-41-feature"])?;
    git(&fixture.repo, &["merge", "--squash", "issue-41-feature"])?;
    git(
        &fixture.repo,
        &["commit", "-m", "squash rename and deletion"],
    )?;
    git(&fixture.repo, &["push", "origin", "main"])?;
    fixture.edit("pr.json", |value| {
        *value.pointer_mut("/headRefOid").ok_or("fixture field")? =
            json!(git(&fixture.checkout, &["rev-parse", "HEAD"]).ok());
        *value
            .pointer_mut("/mergeCommit/oid")
            .ok_or("fixture field")? = json!(git(&fixture.repo, &["rev-parse", "HEAD"]).ok());
        Ok(())
    })?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
    assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    Ok(())
}

#[test]
fn checkout_switched_to_another_branch_is_preserved() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(true)?;
    fs::write(fixture.root.join("refuse"), "")?;
    fixture.observe_merge()?;
    fs::remove_file(fixture.root.join("refuse"))?;
    git(&fixture.checkout, &["checkout", "-b", "other-branch"])?;
    fixture.run()?;
    fixture.assert_preserved("checkout_branch_changed")?;
    Ok(())
}

#[test]
fn substituted_git_directory_is_refused_after_a_partial_attempt() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fs::write(fixture.root.join("refuse"), "")?;
    fixture.observe_merge()?;
    git(&fixture.root, &["init", "-b", "main", "foreign"])?;
    fs::write(
        fixture.checkout.join(".git"),
        format!("gitdir: {}\n", fixture.root.join("foreign/.git").display()),
    )?;
    fixture.run()?;
    fixture.assert_preserved("foreign_checkout")?;
    Ok(())
}

#[test]
fn existing_state_without_cleanup_records_can_observe_a_merge() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(false)?;
    fixture.run()?;
    let store = agent_supervisor_store::store::StateStore::new(
        fixture.root.join("state"),
        agent_supervisor_store::store::RunMode::Live,
    );
    let path = store.paths().state_file();
    let mut previous: Value = serde_json::from_slice(&fs::read(path)?)?;
    previous.as_object_mut().ok_or("state")?.remove("cleanups");
    fs::write(path, serde_json::to_vec(&previous)?)?;
    fixture.hide_pr()?;
    fixture.run()?;
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
    Ok(())
}

#[test]
fn reviewed_merge_metric_uses_confirmed_cleanup_after_open_only_collection()
-> Result<(), Box<dyn Error>> {
    for reviewed in [false, true] {
        let fixture = Fixture::new(false)?;
        if reviewed {
            fixture.edit("graphql.json", |graphql| {
                *graphql.pointer_mut("/data/r0/pullRequests/nodes/0/reviews/nodes").ok_or("reviews")? = json!([{
                    "id":"work-bot-review", "state":"APPROVED", "submittedAt":"2026-12-15T13:55:00Z", "author":{"login":"review-bot"}
                }]);
                Ok(())
            })?;
        }
        fixture.run()?;
        assert_eq!(
            fixture.status()?.pointer("/metrics/reviewed_then_merged"),
            Some(&json!(0))
        );
        fixture.hide_pr()?;
        fixture.run()?;
        assert!(!fixture.checkout.exists());
        let expected = usize::from(reviewed);
        assert_eq!(
            fixture.status()?.pointer("/metrics/reviewed_then_merged"),
            Some(&json!(expected))
        );
        fixture.run()?;
        assert_eq!(
            fixture.status()?.pointer("/metrics/reviewed_then_merged"),
            Some(&json!(expected))
        );
    }
    Ok(())
}
