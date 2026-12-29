use std::{error::Error, fs, path::Path};

use crate::{
    fakes::{CODEX_GUARD_OK, CODEX_USAGE_OK},
    support::write_executable,
    tools::write_fake_codexbar,
};

fn blocked_workspace_entries(
    ws: &str,
    term: &str,
    number: u64,
    label: &str,
    repo_name: &str,
    checkout: &Path,
    focused: bool,
) -> (
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
    serde_json::Value,
) {
    let path = checkout.display().to_string();
    let tab = format!("{ws}:t1");
    let pane = format!("{ws}:p1");
    (
        serde_json::json!({
            "workspace_id": ws, "number": number, "label": label, "focused": focused,
            "pane_count": 1, "tab_count": 1, "active_tab_id": tab, "agent_status": "blocked",
            "worktree": {
                "checkout_path": path, "is_linked_worktree": false,
                "repo_key": format!("{path}/.git"), "repo_name": repo_name, "repo_root": path
            }
        }),
        serde_json::json!({
            "tab_id": tab, "workspace_id": ws, "number": 1, "label": "t1",
            "focused": focused, "pane_count": 1, "agent_status": "blocked"
        }),
        serde_json::json!({
            "pane_id": pane, "terminal_id": term, "workspace_id": ws, "tab_id": tab,
            "focused": focused, "agent": "codex", "agent_status": "blocked", "revision": 1
        }),
        serde_json::json!({
            "terminal_id": term, "workspace_id": ws, "tab_id": tab, "pane_id": pane,
            "agent": "codex", "agent_status": "blocked", "focused": focused,
            "revision": 1, "state_change_seq": 1
        }),
    )
}

fn blocked_herdr_snapshot_json(work_checkout: &Path, personal_checkout: &Path) -> String {
    let (w_ws, w_tab, w_pane, w_agent) = blocked_workspace_entries(
        "ws_work",
        "term_work",
        1,
        "work",
        "service",
        work_checkout,
        true,
    );
    let (p_ws, p_tab, p_pane, p_agent) = blocked_workspace_entries(
        "ws_personal",
        "term_personal",
        2,
        "personal",
        "docs",
        personal_checkout,
        false,
    );
    serde_json::json!({
        "id": "cli:api:snapshot",
        "result": {
            "type": "session_snapshot",
            "snapshot": {
                "version": "0.9.5",
                "protocol": 22,
                "focused_workspace_id": "ws_work",
                "focused_tab_id": "ws_work:t1",
                "focused_pane_id": "ws_work:p1",
                "workspaces": [w_ws, p_ws],
                "tabs": [w_tab, p_tab],
                "panes": [w_pane, p_pane],
                "layouts": [],
                "agents": [w_agent, p_agent]
            }
        }
    })
    .to_string()
}

pub(super) fn write_dispatch_stubs(
    root: &Path,
    bin_dir: &Path,
    work_checkout: &Path,
    personal_checkout: &Path,
) -> Result<(), Box<dyn Error>> {
    let gh_empty_file = root.join("gh_empty.json");
    let herdr_fixture_file = root.join("herdr_blocked.json");
    let empty_gh = serde_json::json!({
        "data": {
            "rateLimit": {
                "cost": 1,
                "remaining": 4999,
                "limit": 5000,
                "resetAt": "2026-12-31T23:59:59Z"
            },
            "r0": {
                "nameWithOwner": "acme/service",
                "pullRequests": { "nodes": [], "pageInfo": { "hasNextPage": false } }
            }
        }
    });
    fs::write(&gh_empty_file, serde_json::to_vec(&empty_gh)?)?;
    fs::write(
        &herdr_fixture_file,
        blocked_herdr_snapshot_json(work_checkout, personal_checkout),
    )?;

    write_executable(
        &bin_dir.join("herdr"),
        &format!(
            "#!/bin/sh\ncase $3 in\n  ws_work:p1) printf '• The first check needs a decision.\nAuthorization: Bearer fake-credential\nWhich option should I use?\n';;\n  ws_personal:p1) printf '• The second check needs a decision.\nWhere should I continue?\n';;\n  *) cat '{}' ;;\nesac\n",
            herdr_fixture_file.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("git"),
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *remote.origin.url*)\n\
             case \"$*\" in\n\
               *checkouts/docs*) echo 'git@github.com:acme/docs.git' ;;\n\
               *) echo 'git@github.com:acme/service.git' ;;\n\
             esac ;;\n\
           *symbolic-ref*)\n\
             case \"$*\" in\n\
               *checkouts/docs*) echo 'issue-22-workflow' ;;\n\
               *) echo 'issue-11-workflow' ;;\n\
             esac ;;\n\
           *) exit 0 ;;\n\
         esac\n",
    )?;
    write_executable(
        &bin_dir.join("gh"),
        &format!(
            "#!/bin/sh\nbody=$(cat)\nprintf 'HTTP/2.0 200 OK\\r\\nContent-Type: application/json\\r\\n\\r\\n'\ncase \"$body\" in\n  *docs*) sed 's|acme/service|acme/docs|g' '{}' ;;\n  *) cat '{}' ;;\nesac\n",
            gh_empty_file.display(),
            gh_empty_file.display(),
        ),
    )?;
    write_fake_codexbar(root, bin_dir, CODEX_USAGE_OK, CODEX_GUARD_OK, None)?;
    Ok(())
}
