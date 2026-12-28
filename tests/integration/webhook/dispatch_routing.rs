use super::*;

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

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

#[cfg(unix)]
fn write_dispatch_config(
    config_dir: &Path,
    work_checkout: &Path,
    personal_checkout: &Path,
    work_url: &str,
    personal_url: &str,
    work_secret: &str,
    personal_secret: &str,
) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(config_dir.join("prompts/start.md"), "Work on {{repo}}.")?;
    let work_secret_path = config_dir.join("work-webhook-secret");
    let personal_secret_path = config_dir.join("personal-webhook-secret");
    fs::write(&work_secret_path, format!("{work_secret}\n"))?;
    fs::write(&personal_secret_path, format!("{personal_secret}\n"))?;
    set_mode(&work_secret_path, 0o600)?;
    set_mode(&personal_secret_path, 0o400)?;
    fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement"]
prohibited = ["merge"]

[dispatch]
completion_confirm_secs = 60

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 1
new_starts_per_pass = 2

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]

[webhooks.work_bot]
url = "{work_url}"
secret_file = "work-webhook-secret"
timeout_secs = 15

[webhooks.personal_bot]
url = "{personal_url}"
secret_file = "personal-webhook-secret"
timeout_secs = 15

[contexts.work]
webhook = "work_bot"
bots = ["work-bot"]

[contexts.work.repositories."acme/service"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "work-bot"

[contexts.personal]
webhook = "personal_bot"

[contexts.personal.repositories."acme/docs"]
forge = "github"
checkout = "{}"
policy = "trusted"
user = "work-bot"
"#,
            work_checkout.display(),
            personal_checkout.display(),
        ),
    )?;
    Ok(())
}

pub fn write_dispatch_stubs(
    root: &Path,
    bin_dir: &Path,
    work_checkout: &Path,
    personal_checkout: &Path,
) -> Result<(), Box<dyn Error>> {
    let gh_empty_file = root.join("gh_empty.json");
    let codex_usage_file = root.join("codex_usage.json");
    let codex_guard_file = root.join("codex_guard.json");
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
    fs::write(&codex_usage_file, CODEX_USAGE_OK)?;
    fs::write(&codex_guard_file, CODEX_GUARD_OK)?;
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
    write_executable(
        &bin_dir.join("codexbar"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = \"guard\" ]; then cat '{}'; exit 0; fi\nexit 1\n",
            codex_usage_file.display(),
            codex_guard_file.display()
        ),
    )?;
    Ok(())
}

fn assert_dispatch_inspect_surfaces(
    root: &Path,
    state_root: &Path,
    path_env: &str,
    pass_outputs: &[&str],
    forbidden: &[&str],
) -> Result<(), Box<dyn Error>> {
    let inspect = |args: &[&str]| -> Result<String, Box<dyn Error>> {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(args)
            .arg("--state-dir")
            .arg(state_root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", path_env)
            .output()?;
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    };

    let explain_human = inspect(&["explain"])?;
    assert!(
        explain_human.contains("destination=work_bot context=work"),
        "{explain_human}"
    );
    assert!(
        explain_human.contains("destination=personal_bot context=personal"),
        "{explain_human}"
    );

    let top_webhooks = inspect(&["top", "--snapshot", "--view", "webhooks"])?;
    assert!(
        top_webhooks.contains("work_bot · HTTP 200"),
        "{top_webhooks}"
    );
    assert!(
        top_webhooks.contains("personal_bot · HTTP 202"),
        "{top_webhooks}"
    );

    let status_human = inspect(&["status"])?;
    assert!(
        status_human.contains("work_bot [work] HTTP 200"),
        "{status_human}"
    );
    assert!(
        status_human.contains("personal_bot [personal] HTTP 202"),
        "{status_human}"
    );

    let status_json = inspect(&["status", "--json"])?;
    let status_val: serde_json::Value = serde_json::from_str(&status_json)?;
    assert_eq!(
        status_val
            .get("deliveries")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2),
        "{status_json}"
    );

    let store = agent_supervisor_store::store::StateStore::new(
        state_root,
        agent_supervisor_store::store::RunMode::Live,
    );
    let state_disk = serde_json::to_string(&store.load_state()?.ok_or("state")?)?;
    let obs_disk = serde_json::to_string(
        &store
            .load_observations::<serde_json::Value>()?
            .ok_or("observations")?,
    )?;
    let journal_disk = serde_json::to_string(&store.load_pass_journal(None)?)?;
    let raw_db = String::from_utf8_lossy(&fs::read(store.paths().database_file())?).into_owned();
    for surface in pass_outputs.iter().copied().chain([
        explain_human.as_str(),
        top_webhooks.as_str(),
        status_human.as_str(),
        status_json.as_str(),
        state_disk.as_str(),
        obs_disk.as_str(),
        journal_disk.as_str(),
        raw_db.as_str(),
    ]) {
        for secret in forbidden {
            assert!(!surface.contains(secret), "leaked sensitive value");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn cli_dispatch_enabled_routes_two_contexts_with_secret_files_and_surfaces_status()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("dispatch-two-contexts-cli")?;
    let root = tmp.path();
    let bin_dir = root.join("bin");
    let state_root = root.join("state");
    let config_dir = root.join("config");
    let checkout_work = root.join("checkouts/service");
    let checkout_personal = root.join("checkouts/docs");
    fs::create_dir_all(&bin_dir)?;
    fs::create_dir_all(&checkout_work)?;
    fs::create_dir_all(&checkout_personal)?;

    let work_secret = ephemeral_test_key("dispatch-work-secret-file");
    let personal_secret = ephemeral_test_key("dispatch-personal-secret-file");
    let work_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(200, "OK", "{}")])?;
    let personal_server =
        LocalWebhookServer::start(vec![PlannedHttpResponse::status(202, "Accepted", "{}")])?;
    let work_url = work_server.url("/dispatch/work");
    let personal_url = personal_server.url("/dispatch/personal");

    write_dispatch_config(
        &config_dir,
        &checkout_work,
        &checkout_personal,
        &work_url,
        &personal_url,
        &work_secret,
        &personal_secret,
    )?;
    write_dispatch_stubs(root, &bin_dir, &checkout_work, &checkout_personal)?;

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        env::var("PATH").unwrap_or_default()
    );
    let run_once = |extra: &[&str]| -> Result<std::process::Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .arg("run")
            .args(extra)
            .args(["--no-issues", "--blocked-after-secs", "1", "--config"])
            .arg(config_dir.join("config.toml"))
            .arg("--state-dir")
            .arg(&state_root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", &path_env)
            .output()?)
    };

    let baseline = run_once(&["--json"])?;
    assert!(
        baseline.status.success(),
        "baseline failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    thread::sleep(Duration::from_millis(1100));

    let pass = run_once(&[])?;
    assert!(
        pass.status.success(),
        "pass failed: {}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_human = String::from_utf8(pass.stdout)?;
    let pass_stderr = String::from_utf8(pass.stderr)?;
    assert!(
        pass_human.contains("destination=work_bot context=work status=200"),
        "{pass_human}"
    );
    assert!(
        pass_human.contains("destination=personal_bot context=personal status=202"),
        "{pass_human}"
    );

    let work_reqs = work_server.requests();
    let personal_reqs = personal_server.requests();
    assert_eq!(work_reqs.len(), 1);
    assert_eq!(personal_reqs.len(), 1);
    assert_eq!(
        work_reqs
            .first()
            .and_then(|req| req.headers.get("authorization")),
        Some(&format!("Bearer {work_secret}"))
    );
    assert_eq!(
        personal_reqs
            .first()
            .and_then(|req| req.headers.get("authorization")),
        Some(&format!("Bearer {personal_secret}"))
    );

    assert_dispatch_inspect_surfaces(
        root,
        &state_root,
        &path_env,
        &[&pass_human, &pass_stderr],
        &[&work_secret, &personal_secret, &work_url, &personal_url],
    )
}
