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
            self.root.join("sources.toml"),
            r#"github_repos = ["acme-corp/service"]

[planning.repositories."acme-corp/service"]
policy = "trusted"
user = "acme-user"
"#,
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
    specific = r / f'pr_{sys.argv[3]}.json'
    print((specific if specific.exists() else r/'pr.json').read_text())
elif sys.argv[1:3] == ['pr', 'list']:
    with (r/'pr_list_calls').open('a') as log:
        log.write(' '.join(sys.argv[1:]) + '\n')
    if (r/'fail_list').exists():
        sys.exit(1)
    if (r/'delay').exists():
        import time
        time.sleep(5)
    if (r/'pr_list.json').exists():
        print((r/'pr_list.json').read_text())
    else:
        head = sys.argv[sys.argv.index('--head') + 1] if '--head' in sys.argv else None
        raw = (r/'pr.json').read_text()
        pr = json.loads(raw)
        if not isinstance(pr, dict) or 'headRefName' not in pr:
            print(raw)
        elif head is not None and pr.get('headRefName') != head:
            print('[]')
        else:
            pr.setdefault('number', 41)
            print(json.dumps([pr]))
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
            self.root.join("sources.toml").to_str().ok_or("path")?,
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

    fn observe_missed_merge(&self) -> Result<(), Box<dyn Error>> {
        self.hide_pr()?;
        self.run()?;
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

#[path = "cleanup/discovery.rs"]
mod discovery;

#[path = "cleanup/removal.rs"]
mod removal;

#[path = "cleanup/safety.rs"]
mod safety;
