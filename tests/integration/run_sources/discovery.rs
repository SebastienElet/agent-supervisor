use std::{error::Error, fs};

use agent_supervisor_domain::AdapterId;
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::json;

use super::Harness;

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
        let bitbucket = after
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?;
        assert_eq!(
            bitbucket.events,
            before
                .adapter_memory(AdapterId::Bitbucket)
                .ok_or("Bitbucket")?
                .events
        );
        assert_eq!(bitbucket.api_consumption.consumed().to_string(), budget);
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
    let discovery = "/workspaces/acme-corp/pullrequests/%7Buser-id%7D?state=OPEN&pagelen=50";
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
                .adapter_memory(AdapterId::Bitbucket)
                .ok_or("Bitbucket")?
                .pull_requests()
                .count(),
            2
        );
        assert_eq!(
            state
                .adapter_memory(AdapterId::Linear)
                .ok_or("Linear")?
                .tickets()
                .count(),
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
            .adapter_memory(AdapterId::Bitbucket)
            .ok_or("Bitbucket")?
            .pull_requests()
            .next()
            .is_none()
    );
    Ok(())
}

#[test]
fn bitbucket_source_config_table_is_applied_validated_and_overridden_by_cli()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let config_path = harness.0.join("config.toml");
    fs::write(
        &config_path,
        r#"version = 1

[bitbucket]
bkt_context = "from-toml"
poll_interval_secs = 900
requests_per_hour = 1000
max_requests_per_pass = 250

[contexts.work.repositories."acme-corp/service"]
forge = "bitbucket"
"#,
    )?;
    let config_arg = config_path.to_str().ok_or("config path")?;
    let report = harness.report(&["--config", config_arg])?;
    assert!(report.partial_errors.is_empty());
    let calls = fs::read_to_string(harness.0.join("calls"))?;
    assert!(
        calls
            .lines()
            .all(|line| line.ends_with("--method GET --context from-toml"))
    );

    fs::remove_file(harness.0.join("calls"))?;
    harness.make_due()?;
    let overridden = harness.report(&[
        "--config",
        config_arg,
        "--bkt-context",
        "from-cli",
        "--max-requests-per-pass",
        "1",
    ])?;
    assert!(!overridden.partial_errors.is_empty());
    let cli_calls = fs::read_to_string(harness.0.join("calls"))?;
    assert_eq!(cli_calls.lines().count(), 1);
    assert!(
        cli_calls
            .lines()
            .all(|line| line.ends_with("--method GET --context from-cli"))
    );

    for invalid_toml in [
        "version = 1\n[bitbucket]\nbkt_context = \"   \"\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"bitbucket\"\n",
        "version = 1\n[bitbucket]\nmax_requests_per_pass = 0\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"bitbucket\"\n",
        "version = 1\n[bitbucket]\nrequests_per_hour = 1001\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"bitbucket\"\n",
        "version = 1\n[bitbucket]\npoll_interval_secs = 120\nmax_requests_per_pass = 100\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"bitbucket\"\n",
        "version = 1\n[bitbucket]\nunknown = 1\n[contexts.work.repositories.\"acme-corp/service\"]\nforge = \"bitbucket\"\n",
    ] {
        let invalid_path = harness.0.join("invalid-bb.toml");
        fs::write(&invalid_path, invalid_toml)?;
        let output = harness.run(&["--config", invalid_path.to_str().ok_or("path")?])?;
        assert!(!output.status.success(), "{invalid_toml}");
    }
    Ok(())
}

#[test]
fn run_reuses_persisted_bitbucket_head_shas_from_adapter_memory_across_passes()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let short_sha = "aaaaaaaaaaaa";
    let full_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut responses = harness.response_values()?;
    let pr = responses
        .get_mut("/repositories/acme-corp/service/pullrequests?state=OPEN&pagelen=50")
        .and_then(|page| page.pointer_mut("/values/0"))
        .ok_or("PR 0")?;
    *pr.pointer_mut("/source/commit/hash").ok_or("hash")? = short_sha.into();
    pr.as_object_mut()
        .ok_or("pr obj")?
        .insert("comment_count".to_owned(), 0.into());
    pr.as_object_mut()
        .ok_or("pr obj")?
        .insert("task_count".to_owned(), 0.into());
    responses.as_object_mut().ok_or("responses")?.insert(
        format!("/repositories/acme-corp/service/commit/{short_sha}"),
        json!({ "type": "commit", "hash": full_sha }),
    );
    harness.responses(&responses)?;

    let first = harness.report(&["--bitbucket-repo", "acme-corp/service"])?;
    assert!(
        first.partial_errors.is_empty(),
        "{:?}",
        first.partial_errors
    );
    let pass1_calls = fs::read_to_string(harness.0.join("calls"))?;
    assert_eq!(
        pass1_calls
            .lines()
            .filter(|line| line.contains(&format!("/commit/{short_sha} ")))
            .count(),
        1
    );
    assert!(!pass1_calls.contains("/comments?"));
    assert!(!pass1_calls.contains("/tasks?"));

    fs::remove_file(harness.0.join("calls"))?;
    harness.make_due()?;
    let second = harness.report(&["--bitbucket-repo", "acme-corp/service"])?;
    assert!(
        second.partial_errors.is_empty(),
        "{:?}",
        second.partial_errors
    );
    let pass2_calls = fs::read_to_string(harness.0.join("calls"))?;
    assert!(
        !pass2_calls.contains(&format!("/commit/{short_sha} ")),
        "second pass must reuse persisted full commit SHA from AdapterMemory: {pass2_calls}"
    );
    assert!(!pass2_calls.contains("/comments?"));
    assert!(!pass2_calls.contains("/tasks?"));
    Ok(())
}
