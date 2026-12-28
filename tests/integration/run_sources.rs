use crate::support;

use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::run::RunReport;
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};
use std::{
    error::Error,
    fmt::Write,
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

struct Harness(PathBuf);

impl Harness {
    fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "supervisor-sources-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let harness = Self(root);
        support::write_executable(
            &harness.0.join("herdr"),
            &format!(
                "#!/bin/sh\ncat <<'JSON'\n{}\nJSON\n",
                include_str!("../fixtures/herdr/snapshot_no_agents.json")
            ),
        )?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "../fixtures/linear/complete.json"
        ))?)?;
        let original: Value = serde_json::from_str(
            &include_str!("../fixtures/bitbucket_cloud.json").replace("acme/", "acme-corp/"),
        )?;
        let mut responses = original.as_object().ok_or("fixture object")?.clone();
        for (path, response) in original.as_object().ok_or("fixture object")? {
            responses.insert(path.replace("/service/", "/web/"), response.clone());
        }
        responses.insert("/user".into(), json!({"uuid":"{user-id}"}));
        responses.insert(
            "/user/workspaces?pagelen=100".into(),
            json!({"values":[{"workspace":{"slug":"acme-corp"}}]}),
        );
        responses.insert("/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=50".into(), json!({"values":[
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/service"}}},
            {"state":"OPEN","author":{"uuid":"{user-id}"},"destination":{"repository":{"full_name":"acme-corp/web"}}}
        ]}));
        harness.responses(&Value::Object(responses))?;
        Ok(harness)
    }

    fn linear_response(&self, response: &Value) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("linear.json"), response.to_string())?;
        support::write_executable(
            &self.0.join("linear"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$4\" > '{}/linear-variables.json'\nprintf '%s\\n' \"$*\" > '{}/linear-call'\ncat '{}/linear.json'\n",
                self.0.display(),
                self.0.display(),
                self.0.display()
            ),
        )?;
        Ok(())
    }

    fn responses(&self, responses: &Value) -> Result<(), Box<dyn Error>> {
        fs::write(self.0.join("responses.json"), responses.to_string())?;
        let mut script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}/calls'\ncase \"$2\" in\n",
            self.0.display()
        );
        for (index, (path, response)) in responses
            .as_object()
            .ok_or("responses object")?
            .iter()
            .enumerate()
        {
            let file = self.0.join(format!("response-{index}.json"));
            fs::write(&file, response.to_string())?;
            writeln!(script, "'{path}') cat '{}' ;;", file.display())?;
        }
        script.push_str("*) exit 1 ;;\nesac\n");
        support::write_executable(&self.0.join("bkt"), &script)?;
        Ok(())
    }

    fn run(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .env_clear()
            .args(["run", "--dry-run", "--json", "--state-dir"])
            .arg(self.0.join("state"))
            .args(args)
            .env("HOME", &self.0)
            .env("PATH", format!("{}:/usr/bin:/bin", self.0.display()))
            .output()?)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn run_collects_explicit_and_discovered_repositories_once_with_linear() -> Result<(), Box<dyn Error>>
{
    let harness = Harness::new()?;
    let output = harness.run(&[
        "--bitbucket-repo",
        "acme-corp/service",
        "--bitbucket-repo",
        "ACME-CORP/SERVICE",
        "--bitbucket-discover",
        "--linear-team",
        "ENG",
    ])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report.counters.events_detected, 0);
    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("state")?;
    let bitbucket = state
        .adapter_memory(AdapterId::Bitbucket)
        .ok_or("Bitbucket")?;
    assert_eq!(bitbucket.pull_requests().count(), 2);
    assert_eq!(bitbucket.api_consumption.consumed(), 15);
    assert_eq!(
        state
            .adapter_memory(AdapterId::Linear)
            .ok_or("Linear")?
            .tickets()
            .count(),
        1
    );
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.contains("/service/pullrequests?state"))
            .count(),
        1
    );
    let repeated = harness.run(&["--bitbucket-discover", "--linear-team", "ENG"])?;
    assert!(repeated.status.success());
    let repeated: RunReport = serde_json::from_slice(&repeated.stdout)?;
    assert_eq!(repeated.counters.events_detected, 0);
    assert_eq!(fs::read_to_string(harness.0.join("calls"))?, calls);
    Ok(())
}

impl Harness {
    fn report(&self, args: &[&str]) -> Result<RunReport, Box<dyn Error>> {
        let output = self.run(args)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn make_due(&self) -> Result<(), Box<dyn Error>> {
        let store = agent_supervisor_store::store::StateStore::new(
            self.0.join("state"),
            agent_supervisor_store::store::RunMode::DryRun,
        );
        let agent_supervisor_store::store::RunLockAcquisition::Acquired(lock) =
            store.try_acquire_run_lock()?
        else {
            return Err("busy".into());
        };
        let mut state: Value = serde_json::to_value(lock.load_state()?.ok_or("dry-run state")?)?;
        for adapter in state
            .get_mut("adapter_memory")
            .ok_or("adapters")?
            .as_object_mut()
            .ok_or("adapters")?
            .values_mut()
        {
            adapter["collected_at"] = "2000-01-01T00:00:00Z".into();
        }
        let updated: agent_supervisor_store::store::MachineState = serde_json::from_value(state)?;
        lock.save_state(&updated)?;
        lock.release()?;
        Ok(())
    }

    fn response_values(&self) -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_str(&fs::read_to_string(
            self.0.join("responses.json"),
        )?)?)
    }
}

#[test]
fn overlap_emits_each_new_event_once_and_preserves_partial_repository_facts()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let args = [
        "--bitbucket-discover",
        "--bitbucket-repo",
        "acme-corp/service",
        "--linear-team",
        "ENG",
    ];
    let _ = harness.report(&args)?;
    let mut responses = harness.response_values()?;
    let comments = responses
        .get_mut("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100")
        .and_then(|response| response.get_mut("values"))
        .ok_or("comments")?;
    comments.as_array_mut().ok_or("comments")?.push(json!({"id":99,"user":{"uuid":"{reviewer}"},"created_on":"2026-12-16T11:00:00Z","updated_on":"2026-12-16T11:00:00Z","deleted":false}));
    harness.responses(&responses)?;
    harness.make_due()?;
    let changed = harness.report(&args)?;
    assert_eq!(
        changed
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["bitbucket:acme-corp/service#42:comment=99"]
    );
    assert_eq!(changed.counters.decisions_created, 1);
    let repeated = harness.report(&args)?;
    assert_eq!(repeated.counters.events_detected, 0);
    harness.make_due()?;
    responses
        .get_mut("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100")
        .and_then(Value::as_object_mut)
        .ok_or("comments")?
        .insert("next".into(), "https://api.bitbucket.org/2.0/more".into());
    harness.responses(&responses)?;
    let partial = harness.report(&args)?;
    assert_eq!(partial.counters.events_detected, 0);
    assert_eq!(partial.counters.decisions_deferred, 1);
    assert!(!partial.partial_errors.is_empty());
    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("state")?;
    assert_eq!(
        state
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .pull_requests()
            .count(),
        2
    );
    let skipped = harness.report(&args)?;
    assert_eq!(skipped.counters.decisions_deferred, 1);
    assert_eq!(skipped.counters.events_detected, 0);
    responses
        .get_mut("/repositories/acme-corp/service/pullrequests/42/comments?pagelen=100")
        .ok_or("comments")?
        .as_object_mut()
        .ok_or("comments response")?
        .remove("next");
    harness.responses(&responses)?;
    harness.make_due()?;
    assert_eq!(harness.report(&args)?.counters.events_detected, 0);
    Ok(())
}

#[test]
fn discovery_reads_bitbucket_attachment_status_in_observation_mode() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let path = harness.0.join("config.toml");
    fs::write(
        &path,
        r#"version = 1

[linear]
discover = true
assignee_id = "user-id"

[bitbucket]
bkt_context = "example"
"#,
    )?;
    let ticket = |number, state_type, state_name| {
        json!({
            "id": format!("issue-{number}"),
            "identifier": format!("ENG-{number}"),
            "title": "Example ticket",
            "state": {"type": state_type, "name": state_name},
            "createdAt": "2026-12-01T10:00:00Z",
            "updatedAt": "2026-12-01T10:00:00Z",
            "priority": 2,
            "creator": {"id": "user-2"},
            "assignee": {"id": "user-id"},
            "labels": {"nodes": [], "pageInfo": {"hasNextPage": false}},
            "comments": {"nodes": [], "pageInfo": {"hasNextPage": false}},
            "attachments": {"nodes": [{
                "url": format!("https://bitbucket.org/example/service/pull-requests/{number}"),
                "metadata": {}
            }], "pageInfo": {"hasNextPage": false}},
            "inverseRelations": {"nodes": [], "pageInfo": {"hasNextPage": false}}
        })
    };
    harness.linear_response(&json!({"data": {"issues": {
        "nodes": [ticket(1, "started", "In Progress"), ticket(2, "unstarted", "Todo"), ticket(3, "started", "In Progress")],
        "pageInfo": {"hasNextPage": false}
    }}}))?;
    harness.responses(&json!({
        "/repositories/example/service/pullrequests/1": {"state": "MERGED"},
        "/repositories/example/service/pullrequests/2": {"state": "DECLINED"},
        "/repositories/example/service/pullrequests/3": {"state": "OPEN"},
    }))?;
    let report = harness.report(&["--config", path.to_str().ok_or("config path")?])?;
    assert_eq!(report.partial_errors.len(), 0);
    let plan = report.plan.ok_or("plan missing")?;
    let tickets: std::collections::BTreeMap<_, _> = plan
        .items
        .iter()
        .map(|item| {
            let candidate = &item.candidate;
            (
                candidate.work_id.as_str(),
                (candidate.linked_pr, candidate.metadata_complete),
            )
        })
        .collect();
    assert_eq!(
        tickets,
        std::collections::BTreeMap::from([
            ("ENG-1", (false, true)),
            ("ENG-2", (false, true)),
            ("ENG-3", (true, true)),
        ])
    );
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    assert_eq!(calls.lines().count(), 3);
    assert!(
        calls
            .lines()
            .all(|line| line.ends_with("--method GET --context example"))
    );
    Ok(())
}

#[test]
fn config_merges_sources_and_cli_overrides_linear_options() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let path = harness.0.join("config.toml");
    fs::write(
        &path,
        r#"version = 1

[bitbucket]
discover = true

[linear]
team = "OLD"
workspace = "work"
assignee_id = "user-id"

[contexts.work]
bots = ["work-bot"]

[contexts.work.repositories."acme-corp/service"]
forge = "bitbucket"

[contexts.work.repositories."acme-corp/api"]
forge = "github"
collect = false

[contexts.work.repositories."acme-corp/web"]
forge = "github"
collect = false
"#,
    )?;
    let report = harness.report(&[
        "--config",
        path.to_str().ok_or("path")?,
        "--bitbucket-repo",
        "acme-corp/web",
        "--linear-team",
        "ENG",
        "--bkt-context",
        "work",
    ])?;
    assert!(report.partial_errors.is_empty());
    let variables: Value = serde_json::from_str(&fs::read_to_string(
        harness.0.join("linear-variables.json"),
    )?)?;
    assert_eq!(
        variables.pointer("/filter/team/key/eq"),
        Some(&json!("ENG"))
    );
    assert_eq!(
        variables.pointer("/filter/assignee/id/eq"),
        Some(&json!("user-id"))
    );
    assert!(fs::read_to_string(harness.0.join("linear-call"))?.contains("--workspace work"));
    assert_eq!(
        fs::read_to_string(harness.0.join("calls"))?.lines().count(),
        15
    );
    assert!(
        fs::read_to_string(harness.0.join("calls"))?
            .lines()
            .all(|line| line.ends_with("--method GET --context work"))
    );
    let default = harness.0.join(".config/agent-supervisor/config.toml");
    fs::create_dir_all(default.parent().ok_or("parent")?)?;
    fs::write(default, fs::read(&path)?)?;
    assert_eq!(harness.report(&[])?.counters.events_detected, 0);
    Ok(())
}

#[test]
fn missing_default_retains_explicit_sources_and_invalid_configs_fail_before_collection()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    assert!(
        harness
            .report(&["--linear-team", "ENG"])?
            .partial_errors
            .is_empty()
    );
    let path = harness.0.join("invalid.toml");
    for body in [
        "[",
        "version = 1\nbitbucket_repo = [\"acme-corp/service\"]",
        "version = 1\n[bitbucket]\ndiscover = \"bad\"",
        "version = 1\n[contexts.work.repositories.\"bad\"]\nforge = \"bitbucket\"",
        "version = 1\n[linear]\nworkspace = \"work\"",
        "version = 1\n[caps]\nactive_agents = 0\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\n",
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"trusted\"\n",
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"assigned\"\nuser = \"acme-user\"\n[contexts.work.repositories.\"acme-corp/service\".caps]\nactive_per_repo = 0\n",
        "version = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"github\"\npolicy = \"invalid\"\n",
        "version = 1\n",
    ] {
        fs::write(&path, body)?;
        let output = harness.run(&["--config", path.to_str().ok_or("path")?])?;
        assert!(!output.status.success(), "{body}");
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert!(!harness.0.join("calls").exists());
    }
    fs::remove_file(&path)?;
    let missing = harness.run(&[
        "--config",
        path.to_str().ok_or("path")?,
        "--bitbucket-discover",
    ])?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("cannot read"));
    fs::create_dir(&path)?;
    let unreadable = harness.run(&[
        "--config",
        path.to_str().ok_or("path")?,
        "--bitbucket-discover",
    ])?;
    assert!(!unreadable.status.success());
    assert!(String::from_utf8_lossy(&unreadable.stderr).contains("cannot read"));
    let default = harness.0.join(".config/agent-supervisor/config.toml");
    fs::create_dir_all(default.parent().ok_or("parent")?)?;
    fs::write(&default, "invalid = [")?;
    assert!(!harness.run(&["--bitbucket-discover"])?.status.success());
    fs::remove_file(&default)?;
    fs::create_dir(default)?;
    assert!(!harness.run(&["--bitbucket-discover"])?.status.success());
    assert!(!harness.0.join("calls").exists());
    Ok(())
}

fn init_git_checkout(dir: &std::path::Path, remote: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    for args in [
        vec!["init", "--quiet", "--initial-branch", "main"],
        vec!["remote", "add", "origin", remote],
    ] {
        assert!(
            Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()?
                .success()
        );
    }
    Ok(())
}

fn multi_workspace_blocked_snapshot(
    configured_checkout: &std::path::Path,
    unrelated_checkout: &std::path::Path,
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

    let snapshot_file = harness.0.join("herdr-snapshot.json");
    fs::write(
        &snapshot_file,
        multi_workspace_blocked_snapshot(&configured_checkout, &unrelated_checkout).to_string(),
    )?;
    support::write_executable(
        &harness.0.join("herdr"),
        &format!("#!/bin/sh\n/bin/cat '{}'\n", snapshot_file.display()),
    )?;

    let report = harness.report(&["--bitbucket-repo", "acme-corp/service"])?;
    assert_eq!(report.counters.decisions_created, 1);

    let dry_store = agent_supervisor_store::store::StateStore::new(
        harness.0.join("state"),
        agent_supervisor_store::store::RunMode::DryRun,
    );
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

mod discovery;

mod polling;
