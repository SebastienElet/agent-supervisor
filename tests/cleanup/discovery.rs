use super::*;

fn assert_untouched(fixture: &Fixture) -> Result<(), Box<dyn Error>> {
    assert!(fixture.checkout.exists());
    assert!(!fixture.root.join("removed").exists());
    assert!(fixture.local_branch_exists()?);
    assert!(!git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
    assert_eq!(fixture.events()?, json!([]));
    Ok(())
}

#[test]
fn missed_merged_pr_is_discovered_and_cleaned_up_once() -> Result<(), Box<dyn Error>> {
    for squash in [false, true] {
        let fixture = Fixture::new(squash)?;
        fixture.observe_missed_merge()?;
        assert!(fixture.root.join("removed").exists());
        assert!(!fixture.checkout.exists());
        assert!(fixture.repo.exists());
        assert!(!fixture.local_branch_exists()?);
        assert!(git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
        let events = fixture.events()?;
        assert!(events.as_array().is_some_and(|events| events.len() >= 3));
        fixture.run()?;
        assert_eq!(fixture.events()?, events);
    }
    Ok(())
}

#[test]
fn non_configured_and_observe_only_repositories_are_untouched() -> Result<(), Box<dyn Error>> {
    let foreign = Fixture::new(false)?;
    git(
        &foreign.repo,
        &[
            "config",
            "remote.origin.url",
            "https://github.com/acme-corp/other.git",
        ],
    )?;
    foreign.observe_missed_merge()?;
    assert_untouched(&foreign)?;
    assert!(!foreign.root.join("pr_list_calls").exists());

    let observe_only = Fixture::new(false)?;
    fs::write(
        observe_only.root.join("sources.toml"),
        r#"github_repos = ["acme-corp/service"]

[planning.repositories."acme-corp/service"]
policy = "observe"
"#,
    )?;
    observe_only.observe_missed_merge()?;
    assert_untouched(&observe_only)?;
    assert!(!observe_only.root.join("pr_list_calls").exists());
    Ok(())
}

#[test]
fn main_checkouts_and_detached_worktrees_are_untouched() -> Result<(), Box<dyn Error>> {
    let primary = Fixture::new(false)?;
    primary.edit("workspaces.json", |value| {
        *value
            .pointer_mut("/result/workspaces/0/worktree/checkout_path")
            .ok_or("fixture field")? = json!(primary.repo);
        *value
            .pointer_mut("/result/workspaces/0/worktree/is_linked_worktree")
            .ok_or("fixture field")? = json!(false);
        Ok(())
    })?;
    primary.observe_missed_merge()?;
    assert_untouched(&primary)?;
    assert!(!primary.root.join("pr_list_calls").exists());

    let mislabeled_primary = Fixture::new(false)?;
    mislabeled_primary.edit("workspaces.json", |value| {
        *value
            .pointer_mut("/result/workspaces/0/worktree/checkout_path")
            .ok_or("fixture field")? = json!(mislabeled_primary.repo);
        Ok(())
    })?;
    mislabeled_primary.observe_missed_merge()?;
    assert_untouched(&mislabeled_primary)?;
    assert!(!mislabeled_primary.root.join("pr_list_calls").exists());

    let detached = Fixture::new(false)?;
    git(&detached.checkout, &["checkout", "--detach"])?;
    detached.observe_missed_merge()?;
    assert_untouched(&detached)?;
    assert!(!detached.root.join("pr_list_calls").exists());
    Ok(())
}

#[test]
fn manual_unmerged_fork_and_non_main_worktrees_are_untouched() -> Result<(), Box<dyn Error>> {
    for case in ["none", "open", "closed", "fork", "non-main"] {
        let fixture = Fixture::new(false)?;
        let pr: Value = serde_json::from_slice(&fs::read(fixture.root.join("pr.json"))?)?;
        let mut entry = pr;
        entry
            .as_object_mut()
            .ok_or("pr object")?
            .insert("number".to_owned(), json!(41));
        let list = match case {
            "none" => json!([]),
            "open" => {
                *entry.pointer_mut("/state").ok_or("state")? = json!("OPEN");
                *entry.pointer_mut("/mergeCommit").ok_or("merge")? = Value::Null;
                json!([entry])
            }
            "closed" => {
                *entry.pointer_mut("/state").ok_or("state")? = json!("CLOSED");
                *entry.pointer_mut("/mergeCommit").ok_or("merge")? = Value::Null;
                json!([entry])
            }
            "fork" => {
                *entry.pointer_mut("/isCrossRepository").ok_or("fork")? = json!(true);
                json!([entry])
            }
            _ => {
                *entry.pointer_mut("/baseRefName").ok_or("base")? = json!("develop");
                json!([entry])
            }
        };
        fs::write(
            fixture.root.join("pr_list.json"),
            serde_json::to_vec(&list)?,
        )?;
        fixture.observe_missed_merge()?;
        assert_untouched(&fixture)?;
    }
    Ok(())
}

#[test]
fn missed_merge_enforces_safety_guards() -> Result<(), Box<dyn Error>> {
    let not_on_main = Fixture::new(false)?;
    git(&not_on_main.repo, &["branch", "unmerged-result"])?;
    git(&not_on_main.repo, &["checkout", "unmerged-result"])?;
    git(
        &not_on_main.repo,
        &["commit", "--allow-empty", "-m", "not on main"],
    )?;
    let unmerged = git(&not_on_main.repo, &["rev-parse", "HEAD"])?;
    git(&not_on_main.repo, &["checkout", "main"])?;
    not_on_main.edit("pr.json", |pr| {
        *pr.pointer_mut("/mergeCommit/oid").ok_or("fixture merge")? = json!(unmerged);
        Ok(())
    })?;
    not_on_main.observe_missed_merge()?;
    not_on_main.assert_preserved("merge_not_on_main")?;

    let branch_changed = Fixture::new(false)?;
    fs::write(branch_changed.checkout.join("new.txt"), "unmerged\n")?;
    git(&branch_changed.checkout, &["add", "."])?;
    git(&branch_changed.checkout, &["commit", "-m", "new work"])?;
    branch_changed.observe_missed_merge()?;
    branch_changed.assert_preserved("branch_changed")?;

    let dirty = Fixture::new(false)?;
    fs::write(dirty.checkout.join("untracked.txt"), "untracked")?;
    dirty.observe_missed_merge()?;
    dirty.assert_preserved("dirty_worktree")?;
    fs::remove_file(dirty.checkout.join("untracked.txt"))?;
    dirty.run()?;
    assert!(!dirty.checkout.exists());
    assert!(!dirty.local_branch_exists()?);

    let working = Fixture::new(false)?;
    working.edit("workspaces.json", |value| {
        *value
            .pointer_mut("/result/workspaces/0/agent_status")
            .ok_or("fixture field")? = json!("working");
        Ok(())
    })?;
    working.observe_missed_merge()?;
    working.assert_preserved("agent_working")?;
    working.edit("workspaces.json", |value| {
        *value
            .pointer_mut("/result/workspaces/0/agent_status")
            .ok_or("fixture field")? = json!("done");
        Ok(())
    })?;
    working.run()?;
    assert!(!working.checkout.exists());

    let checkout_switched = Fixture::new(true)?;
    fs::write(checkout_switched.root.join("refuse"), "")?;
    checkout_switched.observe_missed_merge()?;
    fs::remove_file(checkout_switched.root.join("refuse"))?;
    git(&checkout_switched.checkout, &["checkout", "-b", "other"])?;
    checkout_switched.run()?;
    checkout_switched.assert_preserved("checkout_branch_changed")?;

    let remote_changed = Fixture::new(false)?;
    git(
        &remote_changed.remote,
        &[
            "update-ref",
            "refs/heads/issue-41-feature",
            &git(&remote_changed.repo, &["rev-parse", "main"])?,
        ],
    )?;
    remote_changed.observe_missed_merge()?;
    assert!(
        !git(
            &remote_changed.remote,
            &["branch", "--list", "issue-41-feature"]
        )?
        .is_empty()
    );
    assert!(remote_changed.events()?.as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event.get("outcome") == Some(&json!("skipped:remote_branch_changed")))
    }));
    Ok(())
}

#[test]
fn missed_merge_handles_branch_reuse_and_active_open_pr() -> Result<(), Box<dyn Error>> {
    let active_open = Fixture::new(false)?;
    let pr: Value = serde_json::from_slice(&fs::read(active_open.root.join("pr.json"))?)?;
    let mut old_merged = pr.clone();
    old_merged
        .as_object_mut()
        .ok_or("pr object")?
        .insert("number".to_owned(), json!(10));
    let mut open_pr = pr;
    open_pr
        .as_object_mut()
        .ok_or("pr object")?
        .insert("number".to_owned(), json!(42));
    *open_pr.pointer_mut("/state").ok_or("state")? = json!("OPEN");
    *open_pr.pointer_mut("/mergeCommit").ok_or("merge")? = Value::Null;
    fs::write(
        active_open.root.join("pr_list.json"),
        serde_json::to_vec(&json!([open_pr, old_merged]))?,
    )?;
    active_open.observe_missed_merge()?;
    assert_untouched(&active_open)?;

    let reused_branch = Fixture::new(false)?;
    let current_pr: Value = serde_json::from_slice(&fs::read(reused_branch.root.join("pr.json"))?)?;
    let mut older = current_pr.clone();
    older
        .as_object_mut()
        .ok_or("pr object")?
        .insert("number".to_owned(), json!(10));
    *older.pointer_mut("/headRefOid").ok_or("head")? =
        json!("1111111111111111111111111111111111111111");
    let mut newer = current_pr.clone();
    newer
        .as_object_mut()
        .ok_or("pr object")?
        .insert("number".to_owned(), json!(41));
    fs::write(
        reused_branch.root.join("pr_list.json"),
        serde_json::to_vec(&json!([older, newer]))?,
    )?;
    fs::write(
        reused_branch.root.join("pr_41.json"),
        serde_json::to_vec(&current_pr)?,
    )?;
    fs::write(reused_branch.root.join("pr_10.json"), "{}")?;
    reused_branch.observe_missed_merge()?;
    assert!(!reused_branch.checkout.exists());
    assert!(!reused_branch.local_branch_exists()?);
    assert!(reused_branch.events()?.as_array().is_some_and(|events| {
        events
            .iter()
            .all(|event| event.get("number") == Some(&json!(41)))
    }));
    Ok(())
}

#[test]
fn missed_merge_discovery_fails_closed_on_forge_lookup_errors() -> Result<(), Box<dyn Error>> {
    let failed_cli = Fixture::new(false)?;
    fs::write(failed_cli.root.join("fail_list"), "")?;
    failed_cli.observe_missed_merge()?;
    assert_untouched(&failed_cli)?;
    fs::remove_file(failed_cli.root.join("fail_list"))?;
    failed_cli.run()?;
    assert!(!failed_cli.checkout.exists());

    let malformed = Fixture::new(false)?;
    fs::write(malformed.root.join("pr_list.json"), "{not-an-array}")?;
    malformed.observe_missed_merge()?;
    assert_untouched(&malformed)?;
    Ok(())
}
