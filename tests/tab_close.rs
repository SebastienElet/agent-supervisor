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
    head: String,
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
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = std::env::temp_dir().join(format!(
            "supervisor-tab-close-cli-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("bin"))?;
        let root = root.canonicalize()?;
        let repo = root.join("repo");
        let remote = root.join("remote.git");
        let checkout = root.join("wt-eng-42");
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
                "git@bitbucket.org:acme-corp/web.git",
            ],
        )?;
        git(
            &repo,
            &[
                "config",
                &format!("url.{}.insteadOf", remote.display()),
                "git@bitbucket.org:acme-corp/web.git",
            ],
        )?;
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "ENG-42-workflow",
                checkout.to_str().ok_or("path")?,
            ],
        )?;
        fs::write(checkout.join("feature.txt"), "feature\n")?;
        git(&checkout, &["add", "."])?;
        git(&checkout, &["commit", "-m", "feature"])?;
        let head = git(&checkout, &["rev-parse", "HEAD"])?;
        git(&repo, &["push", "origin", "main", "ENG-42-workflow"])?;
        let fixture = Self {
            root,
            repo,
            checkout,
            remote,
            head,
        };
        fixture.write_config_and_sources()?;
        fixture.write_herdr_fixtures()?;
        fixture.write_commands()?;
        Ok(fixture)
    }

    fn write_config_and_sources(&self) -> Result<(), Box<dyn Error>> {
        fs::write(
            self.root.join("config.toml"),
            r#"version = 1

[bitbucket]
bkt_context = "work"
poll_interval_secs = 36
max_requests_per_pass = 10

[linear]
team = "ENG"
workspace = "work"
assignee_id = "linear-user"

[linear.targets]
"ENG-42" = ["acme-corp/web"]

[contexts.work]
bot = "{bot-uuid}"

[contexts.work.repositories."acme-corp/web"]
forge = "bitbucket"
policy = "assigned"
user = "linear-user"
"#,
        )?;
        fs::write(
            self.root.join("linear.json"),
            serde_json::to_vec(&json!({
                "data": {
                    "issues": {
                        "nodes": [{
                            "id": "lin-42",
                            "identifier": "ENG-42",
                            "title": "Close finished Herdr tabs",
                            "updatedAt": "2026-12-15T13:00:00Z",
                            "createdAt": "2026-12-15T12:00:00Z",
                            "description": "body",
                            "priority": 2,
                            "creator": {"id": "linear-user"},
                            "assignee": {"id": "linear-user"},
                            "state": {"type": "started", "name": "In Progress"},
                            "labels": {"nodes": [], "pageInfo": {"hasNextPage": false}},
                            "comments": {"nodes": [], "pageInfo": {"hasNextPage": false}}
                        }],
                        "pageInfo": {"hasNextPage": false, "endCursor": null}
                    }
                }
            }))?,
        )?;
        fs::write(
            self.root.join("bkt_prs.json"),
            serde_json::to_vec(&json!({
                "values": [{
                    "id": 12,
                    "title": "ENG-42: feature",
                    "state": "OPEN",
                    "draft": false,
                    "updated_on": "2026-12-15T13:30:00+00:00",
                    "source": {
                        "branch": {"name": "ENG-42-workflow"},
                        "commit": {"hash": self.head}
                    },
                    "destination": {"repository": {"full_name": "acme-corp/web"}},
                    "author": {"uuid": "{bot-uuid}"},
                    "comment_count": 0,
                    "task_count": 0
                }]
            }))?,
        )?;
        Ok(())
    }

    fn write_herdr_fixtures(&self) -> Result<(), Box<dyn Error>> {
        let workspace = json!({
            "workspace_id": "w2",
            "agent_status": "done",
            "number": 2,
            "label": "ENG-42",
            "focused": false,
            "pane_count": 1,
            "tab_count": 1,
            "active_tab_id": "w2:t1",
            "worktree": {
                "checkout_path": self.checkout,
                "repo_root": self.repo,
                "is_linked_worktree": true
            }
        });
        let snapshot = json!({
            "id": "cli:api:snapshot",
            "result": {
                "type": "session_snapshot",
                "snapshot": {
                    "version": "0.9.5",
                    "protocol": 22,
                    "focused_workspace_id": "w2",
                    "focused_tab_id": "w2:t1",
                    "focused_pane_id": "w2:p1",
                    "workspaces": [workspace],
                    "tabs": [{
                        "tab_id": "w2:t1",
                        "workspace_id": "w2",
                        "number": 1,
                        "label": "ENG-42",
                        "focused": false,
                        "pane_count": 1,
                        "agent_status": "done"
                    }],
                    "panes": [{
                        "pane_id": "w2:p1",
                        "terminal_id": "term_1",
                        "workspace_id": "w2",
                        "tab_id": "w2:t1",
                        "focused": false,
                        "agent": "codex",
                        "agent_status": "done",
                        "revision": 1
                    }],
                    "layouts": [],
                    "agents": [{
                        "terminal_id": "term_1",
                        "workspace_id": "w2",
                        "tab_id": "w2:t1",
                        "pane_id": "w2:p1",
                        "agent": "codex",
                        "agent_status": "done",
                        "focused": false,
                        "revision": 1,
                        "state_change_seq": 2,
                        "completion_seq": 1
                    }]
                }
            }
        });
        fs::write(
            self.root.join("snapshot.json"),
            serde_json::to_vec(&snapshot)?,
        )?;
        fs::write(
            self.root.join("workspaces.json"),
            serde_json::to_vec(&json!({"result": {"workspaces": [workspace]}}))?,
        )?;
        Ok(())
    }

    fn write_commands(&self) -> Result<(), Box<dyn Error>> {
        support::write_executable(
            &self.root.join("bin/herdr"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys
r = pathlib.Path(os.environ['TAB_CLOSE_FIXTURE'])
if sys.argv[1:3] == ['api', 'snapshot']:
    print((r/'snapshot.json').read_text())
elif sys.argv[1:3] == ['workspace', 'list']:
    print((r/'workspaces.json').read_text())
elif sys.argv[1:3] == ['workspace', 'close']:
    wid = sys.argv[3]
    with (r/'closed_workspaces').open('a') as f:
        f.write(wid + '\n')
    (r/'workspaces.json').write_text('{"result":{"workspaces":[]}}')
    snap = json.loads((r/'snapshot.json').read_text())
    snap['result']['snapshot']['focused_workspace_id'] = None
    snap['result']['snapshot']['focused_tab_id'] = None
    snap['result']['snapshot']['focused_pane_id'] = None
    snap['result']['snapshot']['workspaces'] = []
    snap['result']['snapshot']['tabs'] = []
    snap['result']['snapshot']['panes'] = []
    snap['result']['snapshot']['agents'] = []
    (r/'snapshot.json').write_text(json.dumps(snap))
    print(json.dumps({"result":{"type":"workspace_closed","workspace_id":wid}}))
elif sys.argv[1:3] == ['worktree', 'remove']:
    (r/'forbidden_worktree_remove').write_text(' '.join(sys.argv[1:]))
    sys.exit(1)
else:
    sys.exit(2)
"#,
        )?;
        support::write_executable(
            &self.root.join("bin/bkt"),
            r#"#!/usr/bin/env python3
import os, pathlib, sys
r = pathlib.Path(os.environ['TAB_CLOSE_FIXTURE'])
path = sys.argv[2] if len(sys.argv) > 2 else ''
if path == '/user':
    print('{"uuid":"{bot-uuid}"}')
elif '/pullrequests' in path:
    print((r/'bkt_prs.json').read_text())
elif '/statuses' in path or '/pipelines' in path:
    print('{"values":[]}')
else:
    print('{}')
"#,
        )?;
        support::write_executable(
            &self.root.join("bin/linear"),
            r"#!/usr/bin/env python3
import os, pathlib
r = pathlib.Path(os.environ['TAB_CLOSE_FIXTURE'])
print((r/'linear.json').read_text())
",
        )?;
        support::write_executable(&self.root.join("bin/codexbar"), "#!/bin/sh\nexit 69\n")?;
        Ok(())
    }

    fn seed_existing_state(
        &self,
        mode: agent_supervisor_store::store::RunMode,
    ) -> Result<(), Box<dyn Error>> {
        let store = agent_supervisor_store::store::StateStore::new(self.root.join("state"), mode);
        let path = store.paths().state_file();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            path,
            serde_json::to_vec(&json!({
                "planning": {
                    "executions": {
                        "ENG-42": {
                            "decision_id": "dec-existing-42",
                            "workflow": "ticket",
                            "step": "start",
                            "terminal_id": "term_1",
                            "before_seq": 1,
                            "before_completion": null,
                            "submitted": true,
                            "verified": true,
                            "expects_pr": true
                        }
                    }
                },
                "cleanups": [],
                "schema_version": 1,
                "mode": if mode == agent_supervisor_store::store::RunMode::DryRun { "dry_run" } else { "live" },
                "updated_at": "2026-12-15T13:55:00Z",
                "adapter_memory": {},
                "decisions": [],
                "history": []
            }))?,
        )?;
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
            .env("TAB_CLOSE_FIXTURE", &self.root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
    }

    fn run_live(&self) -> Result<Value, Box<dyn Error>> {
        let output = self.command(&[
            "run",
            "--observation-only",
            "--json",
            "--config",
            self.root.join("config.toml").to_str().ok_or("path")?,
        ])?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn status(&self) -> Result<Value, Box<dyn Error>> {
        let output = self.command(&["status", "--json"])?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cli_closes_existing_bitbucket_linear_tab_keeps_worktree_and_exposes_status_json()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.seed_existing_state(agent_supervisor_store::store::RunMode::Live)?;

    fs::write(fixture.checkout.join("untracked.txt"), "dirty\n")?;
    fixture.run_live()?;
    assert!(!fixture.root.join("closed_workspaces").exists());
    assert!(!fixture.root.join("forbidden_worktree_remove").exists());
    let dirty_events = fixture
        .status()?
        .get("tab_close_events")
        .cloned()
        .ok_or("tab_close_events")?;
    assert_eq!(dirty_events.as_array().map(Vec::len), Some(1));
    assert_eq!(
        dirty_events.pointer("/0/outcome"),
        Some(&json!("skipped:dirty_worktree"))
    );

    fs::remove_file(fixture.checkout.join("untracked.txt"))?;
    fs::write(fixture.checkout.join("feature.txt"), "local unpushed\n")?;
    git(&fixture.checkout, &["commit", "-am", "unpushed"])?;
    fixture.run_live()?;
    assert!(!fixture.root.join("closed_workspaces").exists());
    let unpushed_events = fixture
        .status()?
        .get("tab_close_events")
        .cloned()
        .ok_or("tab_close_events")?;
    assert!(unpushed_events.as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row.get("outcome") == Some(&json!("skipped:unpushed_commits")))
    }));

    git(&fixture.checkout, &["push", "origin", "ENG-42-workflow"])?;
    fixture.run_live()?;
    assert_eq!(
        fs::read_to_string(fixture.root.join("closed_workspaces"))?.trim(),
        "w2"
    );
    assert!(!fixture.root.join("forbidden_worktree_remove").exists());
    assert!(fixture.checkout.exists());
    assert!(
        git(&fixture.repo, &["branch", "--list", "ENG-42-workflow"])?.contains("ENG-42-workflow")
    );
    assert!(
        !git(&fixture.remote, &["branch", "--list", "ENG-42-workflow"])?
            .trim()
            .is_empty()
    );

    let events_after_close = fixture
        .status()?
        .get("tab_close_events")
        .cloned()
        .ok_or("tab_close_events")?;
    assert!(events_after_close.as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row.get("outcome") == Some(&json!("workspace_closed:open_pr")))
    }));

    fixture.run_live()?;
    assert_eq!(
        fixture.status()?.get("tab_close_events"),
        Some(&events_after_close)
    );
    let top = fixture.command(&["top", "--snapshot"])?;
    assert!(top.status.success());
    let top_out = String::from_utf8(top.stdout)?;
    assert!(
        top_out.contains("Tab close") || top_out.contains("workspace_closed:open_pr"),
        "{top_out}"
    );
    Ok(())
}

#[test]
fn cli_dry_run_and_pause_prevent_closing_finished_tabs() -> Result<(), Box<dyn Error>> {
    for mode in ["dry-run", "paused"] {
        let fixture = Fixture::new()?;
        fixture.seed_existing_state(if mode == "dry-run" {
            agent_supervisor_store::store::RunMode::DryRun
        } else {
            agent_supervisor_store::store::RunMode::Live
        })?;
        if mode == "paused" {
            let store = agent_supervisor_store::store::StateStore::new(
                fixture.root.join("state"),
                agent_supervisor_store::store::RunMode::Live,
            );
            agent_supervisor_runtime::control::set_paused(store.paths(), true)?;
        }
        let config = fixture.root.join("config.toml");
        let mut args = vec![
            "run",
            "--observation-only",
            "--json",
            "--config",
            config.to_str().ok_or("path")?,
        ];
        if mode == "dry-run" {
            args.push("--dry-run");
        }
        let output = fixture.command(&args)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !fixture.root.join("closed_workspaces").exists(),
            "mode={mode}"
        );
        assert!(fixture.checkout.exists(), "mode={mode}");
    }
    Ok(())
}
