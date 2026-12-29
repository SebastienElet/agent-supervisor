use std::{error::Error, fs};

use agent_supervisor_domain::AdapterId;
use agent_supervisor_runtime::run::RunReport;
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

use super::Harness;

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
