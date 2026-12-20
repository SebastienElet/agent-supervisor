mod support;

use agent_supervisor::{
    run::RunReport,
    state::AdapterId,
    store::{RunMode, StateStore},
};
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
                include_str!("fixtures/herdr/snapshot_no_agents.json")
            ),
        )?;
        support::write_executable(&harness.0.join("codexbar"), "#!/bin/sh\nexit 1\n")?;
        harness.linear_response(&serde_json::from_str(include_str!(
            "fixtures/linear/complete.json"
        ))?)?;
        let original: Value = serde_json::from_str(
            &include_str!("fixtures/bitbucket_cloud.json").replace("acme/", "acme-corp/"),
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
        responses.insert("/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=100".into(), json!({"values":[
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
    let bitbucket = state.adapter(AdapterId::Bitbucket).ok_or("Bitbucket")?;
    assert_eq!(bitbucket.pull_requests().len(), 2);
    assert_eq!(bitbucket.api_consumption().consumed(), 15);
    assert_eq!(
        state
            .adapter(AdapterId::Linear)
            .ok_or("Linear")?
            .tickets()
            .len(),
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
        let path = self.0.join("state/dry-run/state.json");
        let mut state: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        for adapter in state
            .get_mut("adapters")
            .ok_or("adapters")?
            .as_object_mut()
            .ok_or("adapters")?
            .values_mut()
        {
            adapter["collected_at"] = "2000-01-01T00:00:00Z".into();
        }
        fs::write(path, state.to_string())?;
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
            .adapter(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .pull_requests()
            .len(),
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
fn config_merges_sources_and_cli_overrides_linear_options() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let path = harness.0.join("sources.json");
    fs::write(&path, json!({"bitbucket_repos":["acme-corp/service"],"bitbucket_discover":true,"linear_team":"OLD","linear_workspace":"work","linear_assignee_id":"user-id", "contexts":{"work":{"github":{"repos":["acme-corp/api","acme-corp/web"],"bots":["work-bot"]}}}}).to_string())?;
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
    let default = harness.0.join(".config/agent-supervisor/sources.json");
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
    let path = harness.0.join("invalid.json");
    for body in [
        "{",
        r#"{"bitbucket_repo":["acme-corp/service"]}"#,
        r#"{"bitbucket_repos":null}"#,
        r#"{"bitbucket_repos":["bad"]}"#,
        r#"{"linear_workspace":"work"}"#,
        r#"{"github_repos":["acme-corp/service"],"planning":{"caps":{"active_agents":0}}}"#,
        r#"{"github_repos":["acme-corp/service"],"planning":{"repositories":{"acme-corp/service":{"policy":"trusted"}}}}"#,
        r#"{"github_repos":["acme-corp/service"],"planning":{"repositories":{"acme-corp/service":{"policy":"assigned","user":"acme-user","active_cap":0}}}}"#,
        r#"{"github_repos":["acme-corp/service"],"planning":{"repositories":{"acme-corp/service":{"policy":"invalid"}}}}"#,
        "{}",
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
    let default = harness.0.join(".config/agent-supervisor/sources.json");
    fs::create_dir_all(default.parent().ok_or("parent")?)?;
    fs::write(&default, "invalid JSON")?;
    assert!(!harness.run(&["--bitbucket-discover"])?.status.success());
    fs::remove_file(&default)?;
    fs::create_dir(default)?;
    assert!(!harness.run(&["--bitbucket-discover"])?.status.success());
    assert!(!harness.0.join("calls").exists());
    Ok(())
}

#[test]
fn discovery_and_repository_reads_share_budget_and_preserve_facts_on_exhaustion()
-> Result<(), Box<dyn Error>> {
    for budget in ["1", "3", "9"] {
        let harness = Harness::new()?;
        let _ = harness.report(&["--bitbucket-discover"])?;
        let store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
        let before = store.load_state()?.ok_or("before")?;
        fs::remove_file(harness.0.join("calls"))?;
        harness.make_due()?;
        let exhausted =
            harness.report(&["--bitbucket-discover", "--max-requests-per-pass", budget])?;
        assert_eq!(exhausted.counters.events_detected, 0);
        assert!(!exhausted.partial_errors.is_empty());
        let after = store.load_state()?.ok_or("after")?;
        let bitbucket = after.adapter(AdapterId::Bitbucket).ok_or("Bitbucket")?;
        assert_eq!(
            bitbucket.pull_requests(),
            before
                .adapter(AdapterId::Bitbucket)
                .ok_or("Bitbucket")?
                .pull_requests()
        );
        assert_eq!(bitbucket.api_consumption().consumed().to_string(), budget);
        assert_eq!(
            fs::read_to_string(harness.0.join("calls"))?
                .lines()
                .count()
                .to_string(),
            budget
        );
    }
    let harness = Harness::new()?;
    for args in [
        vec!["--poll-interval-secs", "0"],
        vec!["--requests-per-hour", "1001"],
        vec!["--max-requests-per-pass", "0"],
        vec![
            "--poll-interval-secs",
            "120",
            "--max-requests-per-pass",
            "100",
        ],
    ] {
        let mut flags = vec!["--bitbucket-discover"];
        flags.extend(args);
        assert!(!harness.run(&flags)?.status.success());
        assert!(!harness.0.join("calls").exists());
    }
    Ok(())
}

#[test]
fn incomplete_discovery_preserves_previous_facts_and_ignores_non_authored_or_closed_prs()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let _ = harness.report(&["--bitbucket-discover"])?;
    let original = harness.response_values()?;
    let discovery = "/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=100";
    for (path, response) in [
        ("/user", json!({"uuid":null})),
        (
            "/user/workspaces?pagelen=100",
            json!({"values":[],"next":"https://api.bitbucket.org/2.0/more"}),
        ),
        (
            discovery,
            json!({"values":[],"next":"https://api.bitbucket.org/2.0/more"}),
        ),
        (
            discovery,
            json!({"values":[{"state":"OPEN","author":{"uuid":"{user-id}"},"destination":null}]}),
        ),
        (discovery, json!({"error":{"message":"unavailable"}})),
    ] {
        let mut responses = original.clone();
        *responses.get_mut(path).ok_or("response")? = response;
        harness.responses(&responses)?;
        harness.make_due()?;
        let report = harness.report(&["--bitbucket-discover", "--linear-team", "ENG"])?;
        assert_eq!(report.counters.events_detected, 0);
        assert!(!report.partial_errors.is_empty());
        let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
            .load_state()?
            .ok_or("state")?;
        assert_eq!(
            state
                .adapter(AdapterId::Bitbucket)
                .ok_or("Bitbucket")?
                .pull_requests()
                .len(),
            2
        );
        assert_eq!(
            state
                .adapter(AdapterId::Linear)
                .ok_or("Linear")?
                .tickets()
                .len(),
            1
        );
    }
    let mut responses = original;
    *responses.get_mut(discovery).ok_or("discovery")? = json!({"values":[
        {"state":"OPEN","author":{"uuid":"{someone-else}"}},
        {"state":"MERGED","author":{"uuid":"{user-id}"}}
    ]});
    harness.responses(&responses)?;
    harness.make_due()?;
    assert!(
        harness
            .report(&["--bitbucket-discover"])?
            .partial_errors
            .is_empty()
    );
    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("state")?;
    assert!(
        state
            .adapter(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .pull_requests()
            .is_empty()
    );
    Ok(())
}

#[test]
fn linear_keeps_polling_while_bitbucket_waits_until_its_exact_interval()
-> Result<(), Box<dyn Error>> {
    use agent_supervisor::{
        bitbucket::{BitbucketConfig, BktCliTransport},
        herdr::{HerdrError, HerdrSnapshot, parse_snapshot_str},
        linear::{LinearAdapterSource, LinearCliTransport, LinearConfig},
        route::{CodexbarRunner, CommandOutput, GuardWindow, Provider, RunnerError},
        run::{
            BitbucketAdapterSource, DisabledWakeupDispatcher, HerdrSource, RunPolicies,
            run_pass_with_sources,
        },
        state::Timestamp,
    };
    struct Herdr;
    impl HerdrSource for Herdr {
        fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
            parse_snapshot_str(include_str!("fixtures/herdr/snapshot_no_agents.json"))
        }
    }
    struct Codexbar;
    impl CodexbarRunner for Codexbar {
        fn run_usage(&self, _: Provider) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("unavailable".into()))
        }
        fn run_guard(&self, _: Provider, _: GuardWindow) -> Result<CommandOutput, RunnerError> {
            Err(RunnerError::SpawnFailed("unavailable".into()))
        }
    }
    let harness = Harness::new()?;
    let store = StateStore::new(harness.0.join("state"), RunMode::DryRun);
    let bitbucket = BitbucketAdapterSource::new(
        BitbucketConfig::cloud_sources(Vec::new(), true)?,
        BktCliTransport::with_binary(
            harness.0.join("bkt"),
            std::time::Duration::from_secs(5),
            None,
        ),
    );
    let linear = LinearAdapterSource::new(
        LinearConfig::new("ENG".into())?,
        LinearCliTransport::with_binary(
            harness.0.join("linear"),
            std::time::Duration::from_secs(5),
        ),
    );
    let collect = |at: &str| {
        run_pass_with_sources(
            &store,
            Timestamp::parse(at).map_err(agent_supervisor::run::RunError::Validation)?,
            &Herdr,
            &[&bitbucket, &linear],
            &Codexbar,
            &DisabledWakeupDispatcher,
            &RunPolicies::default(),
        )
    };
    let _ = collect("2026-12-15T14:00:00Z")?;
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    let mut response: Value = serde_json::from_str(include_str!("fixtures/linear/complete.json"))?;
    response.pointer_mut("/data/issues/nodes/0/comments/nodes").and_then(Value::as_array_mut).ok_or("comments")?.push(json!({"id":"new-comment","user":{"id":"reviewer"},"createdAt":"2026-12-15T14:01:00Z","updatedAt":"2026-12-15T14:01:00Z"}));
    harness.linear_response(&response)?;
    assert_eq!(collect("2026-12-15T14:01:59Z")?.counters.events_detected, 0);
    let linear_changed = collect("2026-12-15T14:02:00Z")?;
    assert_eq!(linear_changed.counters.events_detected, 1);
    assert!(
        linear_changed
            .new_events
            .iter()
            .all(|event| event.to_string().starts_with("linear:"))
    );
    assert_eq!(collect("2026-12-15T14:09:59Z")?.counters.events_detected, 0);
    assert_eq!(fs::read_to_string(harness.0.join("calls"))?, calls);
    let state = store.load_state()?.ok_or("state")?;
    assert_eq!(
        state
            .adapter(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .collected_at()
            .as_str(),
        "2026-12-15T14:00:00Z"
    );
    assert_eq!(collect("2026-12-15T14:10:00Z")?.counters.events_detected, 0);
    assert_eq!(
        fs::read_to_string(harness.0.join("calls"))?.lines().count(),
        30
    );
    Ok(())
}

#[test]
fn tick_dry_run_collects_without_creating_state_or_dispatch_configuration()
-> Result<(), Box<dyn Error>> {
    let h = Harness::new()?;
    let state = h.0.join("preview-state");
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(["tick", "--dry-run", "--json", "--state-dir"])
        .arg(&state)
        .args(["--linear-team", "ACME"])
        .env("HOME", &h.0)
        .env("PATH", format!("{}:/usr/bin:/bin", h.0.display()))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: RunReport = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report.plan.as_ref().ok_or("plan")?.items.len(), 1);
    assert_eq!(report.counters.wakeups, 0);
    assert!(report.preview);
    assert!(!state.exists());
    let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .env_clear()
        .args(["tick", "--json", "--state-dir"])
        .arg(&state)
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("--dry-run is required"));
    assert!(!state.exists());
    Ok(())
}
