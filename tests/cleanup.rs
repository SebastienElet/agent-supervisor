mod support;

use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Value, json};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    checkout: PathBuf,
    remote: PathBuf,
}

fn git(path: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Fixture {
    fn new(squash: bool) -> Result<Self, Box<dyn Error>> {
        let root = std::env::temp_dir().join(format!(
            "supervisor-cleanup-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("bin"))?;
        let root = root.canonicalize()?;
        let repo = root.join("repo");
        let remote = root.join("remote.git");
        let checkout = root.join("checkout");
        git(&root, &["init", "--bare", "remote.git"])?;
        git(&root, &["init", "-b", "main", "repo"])?;
        git(&repo, &["config", "user.name", "Fixture"])?;
        git(&repo, &["config", "user.email", "fixture@example.test"])?;
        git(&repo, &["config", "commit.gpgsign", "false"])?;
        fs::write(repo.join("shared.txt"), "initial\n")?;
        git(&repo, &["add", "."])?;
        git(&repo, &["commit", "-m", "initial"])?;
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme-corp/service.git",
            ],
        )?;
        git(
            &repo,
            &[
                "config",
                &format!("url.{}.insteadOf", remote.display()),
                "https://github.com/acme-corp/service.git",
            ],
        )?;
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "issue-41-feature",
                checkout.to_str().ok_or("path")?,
            ],
        )?;
        fs::write(checkout.join("feature.txt"), "feature\n")?;
        git(&checkout, &["add", "."])?;
        git(&checkout, &["commit", "-m", "feature"])?;
        let head = git(&checkout, &["rev-parse", "HEAD"])?;
        git(&repo, &["push", "origin", "main", "issue-41-feature"])?;
        if squash {
            git(&repo, &["merge", "--squash", "issue-41-feature"])?;
            git(&repo, &["commit", "-m", "squash feature"])?;
        } else {
            git(
                &repo,
                &[
                    "merge",
                    "--no-ff",
                    "issue-41-feature",
                    "-m",
                    "merge feature",
                ],
            )?;
        }
        git(&repo, &["push", "origin", "main"])?;
        let merge = git(&repo, &["rev-parse", "HEAD"])?;
        let fixture = Self {
            root,
            repo,
            checkout,
            remote,
        };
        fixture.write_adapters(&head, &merge)?;
        fixture.write_commands()?;
        Ok(fixture)
    }

    fn write_adapters(&self, head: &str, merge: &str) -> Result<(), Box<dyn Error>> {
        fs::write(
            self.root.join("pr.json"),
            serde_json::to_vec(&json!({
                "state": "MERGED", "baseRefName": "main", "headRefName": "issue-41-feature",
                "headRefOid": head, "isCrossRepository": false, "mergeCommit": {"oid": merge}
            }))?,
        )?;
        let mut graphql: Value =
            serde_json::from_str(include_str!("fixtures/github_graphql_complete.json"))?;
        *graphql
            .pointer_mut("/data/r0/nameWithOwner")
            .ok_or("fixture field")? = json!("acme-corp/service");
        let mut pr = graphql
            .pointer("/data/r0/pullRequests/nodes/0")
            .ok_or("fixture PR")?
            .clone();
        *pr.pointer_mut("/headRefOid").ok_or("fixture field")? = json!(head);
        *pr.pointer_mut("/commits/nodes").ok_or("fixture field")? = json!([]);
        *pr.pointer_mut("/comments/nodes").ok_or("fixture field")? = json!([]);
        *pr.pointer_mut("/reviews/nodes").ok_or("fixture field")? = json!([]);
        *pr.pointer_mut("/reviewThreads/nodes")
            .ok_or("fixture field")? = json!([]);
        *graphql
            .pointer_mut("/data/r0/pullRequests/nodes")
            .ok_or("fixture field")? = json!([pr]);
        fs::write(
            self.root.join("graphql.json"),
            serde_json::to_vec(&graphql)?,
        )?;
        fs::write(
            self.root.join("sources.json"),
            r#"{"github_repos":["acme-corp/service"],"planning":{"repositories":{"acme-corp/service":{"policy":"trusted","user":"acme-user"}}}}"#,
        )?;
        let snapshot: Value =
            serde_json::from_str(include_str!("fixtures/herdr/snapshot_no_agents.json"))?;
        let workspace = json!({
            "workspace_id": "w2", "agent_status": "done", "number":2, "label":"feature",
            "focused":false,"pane_count":0,"tab_count":0,"active_tab_id":null,
            "worktree": {"checkout_path": self.checkout, "repo_root": self.repo, "is_linked_worktree": true}
        });
        fs::write(
            self.root.join("snapshot.json"),
            serde_json::to_vec(&snapshot)?,
        )?;
        fs::write(
            self.root.join("workspaces.json"),
            serde_json::to_vec(&json!({"result":{"workspaces":[workspace]}}))?,
        )?;
        Ok(())
    }

    fn write_commands(&self) -> Result<(), Box<dyn Error>> {
        support::write_executable(
            &self.root.join("bin/gh"),
            r"#!/usr/bin/env python3
import json, os, pathlib, sys
r = pathlib.Path(os.environ['CLEANUP_FIXTURE'])
if sys.argv[1:3] == ['api', 'graphql']:
    sys.stdin.read()
    print('HTTP/2.0 200 OK\n\n' + (r/'graphql.json').read_text())
elif sys.argv[1:3] == ['pr', 'view']:
    if (r/'delay').exists():
        import time
        time.sleep(5)
    print((r/'pr.json').read_text())
else:
    sys.exit(2)
",
        )?;
        support::write_executable(
            &self.root.join("bin/herdr"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
r = pathlib.Path(os.environ['CLEANUP_FIXTURE'])
if sys.argv[1:3] == ['api', 'snapshot']:
    print((r/'snapshot.json').read_text())
elif sys.argv[1:3] == ['workspace', 'list']:
    print((r/'workspaces.json').read_text())
elif sys.argv[1:] == ['worktree', 'remove', '--workspace', 'w2']:
    if (r/'refuse').exists():
        sys.exit(1)
    subprocess.run(['git', '-C', str(r/'repo'), 'worktree', 'remove', str(r/'checkout')], check=True)
    (r/'removed').write_text('w2')
    (r/'workspaces.json').write_text('{"result":{"workspaces":[]}}')
    if (r/'interrupt').exists():
        sys.exit(1)
    print('{"result":{"type":"worktree_removed","forced":false}}')
else:
    sys.exit(2)
"#,
        )?;
        support::write_executable(&self.root.join("bin/codexbar"), "#!/bin/sh\nexit 69\n")?;
        Ok(())
    }

    fn command(&self, args: &[&str]) -> Result<Output, io::Error> {
        Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(args)
            .arg("--state-dir")
            .arg(self.root.join("state"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root.join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("CLEANUP_FIXTURE", &self.root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
    }

    fn run(&self) -> Result<(), Box<dyn Error>> {
        let output = self.command(&[
            "run",
            "--observation-only",
            "--json",
            "--no-issues",
            "--config",
            self.root.join("sources.json").to_str().ok_or("path")?,
        ])?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn observe_merge(&self) -> Result<(), Box<dyn Error>> {
        self.run()?;
        self.hide_pr()?;
        self.run()
    }

    fn hide_pr(&self) -> Result<(), Box<dyn Error>> {
        let mut graphql: Value =
            serde_json::from_slice(&fs::read(self.root.join("graphql.json"))?)?;
        *graphql
            .pointer_mut("/data/r0/pullRequests/nodes")
            .ok_or("fixture field")? = json!([]);
        fs::write(
            self.root.join("graphql.json"),
            serde_json::to_vec(&graphql)?,
        )?;
        Ok(())
    }

    fn status(&self) -> Result<Value, Box<dyn Error>> {
        let output = self.command(&["status", "--json"])?;
        assert!(output.status.success());
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn events(&self) -> Result<Value, Box<dyn Error>> {
        self.status()?
            .get("cleanup_events")
            .cloned()
            .ok_or_else(|| "missing cleanup events".into())
    }

    fn local_branch_exists(&self) -> Result<bool, Box<dyn Error>> {
        Ok(
            git(&self.repo, &["branch", "--list", "issue-41-feature"])?
                .contains("issue-41-feature"),
        )
    }

    fn edit(
        &self,
        name: &str,
        change: impl FnOnce(&mut Value) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        let path = self.root.join(name);
        let mut value = serde_json::from_slice(&fs::read(&path)?)?;
        change(&mut value)?;
        fs::write(path, serde_json::to_vec(&value)?)?;
        Ok(())
    }

    fn assert_preserved(&self, reason: &str) -> Result<(), Box<dyn Error>> {
        assert!(self.checkout.exists());
        assert!(!self.root.join("removed").exists());
        assert!(self.local_branch_exists()?);
        assert!(!git(&self.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
        let events = self.events()?;
        assert!(
            events.as_array().is_some_and(|events| events
                .iter()
                .any(|event| event.get("outcome") == Some(&json!(format!("skipped:{reason}"))))),
            "{events}"
        );
        let top = self.command(&["top", "--snapshot"])?;
        assert!(String::from_utf8(top.stdout)?.contains(reason));
        self.run()?;
        assert_eq!(self.events()?, events);
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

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
fn squash_merge_compares_changed_files_and_allows_unrelated_main_changes()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(true)?;
    fs::write(fixture.repo.join("shared.txt"), "later main change\n")?;
    git(&fixture.repo, &["commit", "-am", "unrelated main change"])?;
    git(&fixture.repo, &["push", "origin", "main"])?;
    fixture.observe_merge()?;
    assert!(!fixture.checkout.exists());
    assert!(!fixture.local_branch_exists()?);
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
    let config = fixture.root.join("sources.json");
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
fn squash_merge_keeps_branch_if_any_changed_file_differs_on_main() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new(true)?;
    fs::write(fixture.repo.join("feature.txt"), "changed since squash\n")?;
    git(&fixture.repo, &["commit", "-am", "change merged file"])?;
    git(&fixture.repo, &["push", "origin", "main"])?;
    fixture.observe_merge()?;
    fixture.assert_preserved("branch_differs_from_main")?;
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
    for remote in [false, true] {
        let fixture = Fixture::new(false)?;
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
            assert!(!git(&fixture.remote, &["branch", "--list", "issue-41-feature"])?.is_empty());
            assert!(
                fixture
                    .events()?
                    .as_array()
                    .is_some_and(|events| events.iter().any(|event| event.get("outcome")
                        == Some(&json!("skipped:remote_branch_changed"))))
            );
        } else {
            fixture.assert_preserved("branch_changed")?;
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
        let config = fixture.root.join("sources.json");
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
            fs::write(&config, "{}")?;
            args.extend(["--repo", "acme-corp/service"]);
        }
        assert!(fixture.command(&args)?.status.success());
        fixture.hide_pr()?;
        if mode == "paused" {
            let store = agent_supervisor::store::StateStore::new(
                fixture.root.join("state"),
                agent_supervisor::store::RunMode::Live,
            );
            agent_supervisor::control::set_paused(store.paths(), true)?;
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
fn squash_deletions_renames_and_literal_pathnames_are_compared() -> Result<(), Box<dyn Error>> {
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
    let store = agent_supervisor::store::StateStore::new(
        fixture.root.join("state"),
        agent_supervisor::store::RunMode::Live,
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
