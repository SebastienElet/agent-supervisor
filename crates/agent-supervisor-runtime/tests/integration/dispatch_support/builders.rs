use std::fs;

use serde_json::{Value, json};

use super::{Harness, REPO, TestResult};

pub(crate) fn flag_value<'a>(words: &[&'a str], flag: &str) -> Option<&'a str> {
    words
        .windows(2)
        .find(|pair| pair.first() == Some(&flag))
        .and_then(|pair| pair.get(1))
        .copied()
}

pub(crate) fn configure_profile(harness: &mut Harness, model: &str, pool: &str) -> TestResult {
    let path = harness.root.join("config.toml");
    let original = fs::read_to_string(&path)?;
    let settings = harness.root.join("claude.json");
    fs::write(
        &settings,
        r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"fixture-secret"}}"#,
    )?;
    let body = original
        .split("\n[profiles.worker]")
        .next()
        .ok_or("workflow")?
        .replace("profile = \"worker\"\n", "")
        .replace(
            "[workflows.ticket.steps.start]",
            "[workflows.ticket.steps.start]\nprofile = \"worker\"",
        );
    fs::write(
        path,
        format!(
            "{body}\n[profiles.worker]\nharness = \"claude\"\nmodel = {model:?}\nprovider_pool = {pool:?}\nsettings = {:?}\n",
            settings.to_string_lossy()
        ),
    )?;
    harness.config()?.configure_policy(&mut harness.policy)?;
    Ok(())
}

pub(crate) fn ci_pr_json(head_sha: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": "PR with failing CI",
        "state": "open",
        "is_draft": false,
        "head_sha": head_sha,
        "author": "work-bot",
        "updated_at": "2026-12-15T14:00:00Z",
        "ci_runs": [{
            "id": "10",
            "name": "test",
            "attempt": 1,
            "status": status,
            "conclusion": conclusion,
            "updated_at": null
        }],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": []
    })
}

pub(crate) fn review_pr_json(head_sha: &str, title: &str) -> Value {
    json!({
        "forge": "github",
        "repository": REPO,
        "number": 7,
        "title": title,
        "state": "open",
        "is_draft": false,
        "head_sha": head_sha,
        "author": "teammate",
        "requested_reviewers": ["work-bot"],
        "updated_at": "2026-12-15T14:00:00Z",
        "ci_runs": [],
        "reviews": [],
        "comments": [],
        "threads": [],
        "tasks": []
    })
}
