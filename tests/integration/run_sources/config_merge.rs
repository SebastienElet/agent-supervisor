use std::{collections::BTreeMap, error::Error, fs};

use serde_json::{Value, json};

use super::Harness;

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
    let tickets: BTreeMap<_, _> = plan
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
        BTreeMap::from([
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
