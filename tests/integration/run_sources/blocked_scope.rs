use std::{error::Error, fs, path::Path};

use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

use crate::{temp::run_git, tools::write_fake_herdr};

use super::Harness;

fn init_git_checkout(dir: &Path, remote: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "--quiet", "--initial-branch", "main"])?;
    run_git(dir, &["remote", "add", "origin", remote])?;
    Ok(())
}

fn multi_workspace_blocked_snapshot(
    configured_checkout: &Path,
    unrelated_checkout: &Path,
) -> Value {
    json!({
        "id": "cli:api:snapshot",
        "result": {
            "type": "session_snapshot",
            "snapshot": {
                "version": "0.9.5",
                "protocol": 22,
                "focused_workspace_id": "w1",
                "focused_tab_id": "w1:t1",
                "focused_pane_id": "w1:p1",
                "workspaces": [
                    {
                        "workspace_id": "w1",
                        "active_tab_id": "w1:t1",
                        "tab_count": 1,
                        "pane_count": 1,
                        "agent_status": "blocked",
                        "worktree": {
                            "checkout_path": configured_checkout,
                            "repo_root": configured_checkout,
                            "is_linked_worktree": false
                        }
                    },
                    {
                        "workspace_id": "w2",
                        "active_tab_id": "w2:t1",
                        "tab_count": 1,
                        "pane_count": 1,
                        "agent_status": "blocked",
                        "worktree": {
                            "checkout_path": unrelated_checkout,
                            "repo_root": unrelated_checkout,
                            "is_linked_worktree": false
                        }
                    },
                    {
                        "workspace_id": "w3",
                        "active_tab_id": "w3:t1",
                        "tab_count": 1,
                        "pane_count": 1,
                        "agent_status": "blocked",
                        "worktree": null
                    }
                ],
                "tabs": [
                    {"tab_id": "w1:t1", "workspace_id": "w1", "pane_count": 1, "agent_status": "blocked"},
                    {"tab_id": "w2:t1", "workspace_id": "w2", "pane_count": 1, "agent_status": "blocked"},
                    {"tab_id": "w3:t1", "workspace_id": "w3", "pane_count": 1, "agent_status": "blocked"}
                ],
                "panes": [
                    {"pane_id": "w1:p1", "terminal_id": "term_configured", "workspace_id": "w1", "tab_id": "w1:t1", "agent_status": "blocked"},
                    {"pane_id": "w2:p1", "terminal_id": "term_unrelated", "workspace_id": "w2", "tab_id": "w2:t1", "agent_status": "blocked"},
                    {"pane_id": "w3:p1", "terminal_id": "term_manual", "workspace_id": "w3", "tab_id": "w3:t1", "agent_status": "blocked"}
                ],
                "layouts": [],
                "agents": [
                    {"terminal_id": "term_configured", "workspace_id": "w1", "tab_id": "w1:t1", "pane_id": "w1:p1", "agent": "codex", "agent_status": "blocked", "focused": true, "revision": 1, "state_change_seq": 3},
                    {"terminal_id": "term_unrelated", "workspace_id": "w2", "tab_id": "w2:t1", "pane_id": "w2:p1", "agent": "codex", "agent_status": "blocked", "focused": false, "revision": 1, "state_change_seq": 4},
                    {"terminal_id": "term_manual", "workspace_id": "w3", "tab_id": "w3:t1", "pane_id": "w3:p1", "agent": "codex", "agent_status": "blocked", "focused": false, "revision": 1, "state_change_seq": 5}
                ]
            }
        }
    })
}

#[test]
fn cli_run_scopes_herdr_blocked_observation_to_configured_repositories()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let configured_checkout = harness.0.join("repo-configured");
    let unrelated_checkout = harness.0.join("repo-unrelated");
    init_git_checkout(
        &configured_checkout,
        "git@bitbucket.org:acme-corp/service.git",
    )?;
    init_git_checkout(
        &unrelated_checkout,
        "git@github.com:other-org/unrelated.git",
    )?;

    write_fake_herdr(
        harness.path(),
        harness.path(),
        &multi_workspace_blocked_snapshot(&configured_checkout, &unrelated_checkout).to_string(),
    )?;

    let report = harness.report(&["--bitbucket-repo", "acme-corp/service"])?;
    assert_eq!(report.counters.decisions_created, 1);

    let dry_store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
    let blocked_json: Value = dry_store
        .read_blocked_file()?
        .ok_or("expected blocked state")?;
    let works = blocked_json
        .get("works")
        .and_then(Value::as_object)
        .ok_or("works object")?;
    assert!(works.contains_key("herdr:term_configured"));
    assert!(!works.contains_key("herdr:term_unrelated"));
    assert!(!works.contains_key("herdr:term_manual"));
    Ok(())
}
