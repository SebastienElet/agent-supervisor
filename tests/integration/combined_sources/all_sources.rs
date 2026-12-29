use agent_supervisor_domain::AdapterId;
use agent_supervisor_planning::CandidateKind;
use agent_supervisor_runtime::run::{RunReport, RunStatus};
use agent_supervisor_store::store::{RunMode, StateStore};
use serde_json::{Value, json};

use super::{Harness, TestResult};

fn assert_combined_diff_decisions(harness: &Harness, diff: &RunReport) -> TestResult {
    assert_eq!(diff.status, RunStatus::Evaluated);
    assert!(
        diff.partial_errors.is_empty(),
        "partial_errors={:?}",
        diff.partial_errors
    );
    let event_ids: Vec<String> = diff.new_events.iter().map(ToString::to_string).collect();
    assert_eq!(event_ids.len(), 3, "new_events={event_ids:?}");
    assert!(
        event_ids
            .iter()
            .any(|id| id == "github_issues:I_kwDO_service_101:comment=IC_kwDO_issue_101_2")
    );
    assert!(event_ids.iter().any(|id| {
        id == "linear:b6bfed59-57c4-458d-b954-5326e41066f2:comment=11111111-2222-4333-8444-555555555555"
    }));
    assert!(
        event_ids
            .iter()
            .any(|id| id == "bitbucket:acme-corp/service#42:comment=99")
    );
    assert_eq!(diff.counters.events_detected, 3);
    assert_eq!(diff.counters.decisions_created, 3);
    assert_eq!(diff.created_decisions.len(), 3);
    assert_eq!(diff.pending_decisions.len(), 3);

    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("state after diff")?;
    let gh_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("github_issues:"))
        })
        .ok_or("GitHub decision")?;
    let linear_decision = state
        .decisions()
        .iter()
        .find(|decision| {
            decision
                .event_ids()
                .iter()
                .any(|event| event.to_string().starts_with("linear:"))
        })
        .ok_or("Linear decision")?;
    assert_ne!(gh_decision.id(), linear_decision.id());

    let plan = diff.plan.as_ref().ok_or("diff plan")?;
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.id == gh_decision.id().as_str())
    );
    assert!(
        plan.items
            .iter()
            .any(|item| item.candidate.id == linear_decision.id().as_str())
    );
    Ok(())
}

fn assert_preview_and_partial_isolation(
    harness: &Harness,
    cfg_str: &str,
    mut github: Value,
) -> TestResult {
    github
        .pointer_mut("/data/r0/issues/nodes/0/comments/nodes")
        .and_then(Value::as_array_mut)
        .ok_or("github issue comments")?
        .push(json!({
            "id": "IC_kwDO_issue_101_3",
            "createdAt": "2026-12-15T14:20:00Z",
            "updatedAt": "2026-12-15T14:20:00Z",
            "author": {"login": "carol"}
        }));
    harness.github_response(&github)?;
    let isolated = harness.run_pass(&["--config", cfg_str])?;
    assert_eq!(
        isolated
            .new_events
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["github_issues:I_kwDO_service_101:comment=IC_kwDO_issue_101_3"]
    );
    assert_eq!(isolated.counters.decisions_created, 1);
    assert!(isolated.obsoleted_decisions.is_empty());
    assert_eq!(isolated.pending_decisions.len(), 4);
    assert!(!isolated.partial_errors.is_empty());

    let preview_state = harness.0.join("preview-state");
    let preview_out = harness.run_bin(&[
        "tick",
        "--dry-run",
        "--json",
        "--state-dir",
        preview_state.to_str().ok_or("preview state")?,
        "--config",
        cfg_str,
    ])?;
    assert!(
        preview_out.status.success(),
        "tick stderr={}",
        String::from_utf8_lossy(&preview_out.stderr)
    );
    let preview: RunReport = serde_json::from_slice(&preview_out.stdout)?;
    assert!(preview.preview);
    assert!(!preview_state.exists());
    let preview_plan = preview.plan.as_ref().ok_or("preview plan")?;
    assert!(
        preview_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::Issue)
    );
    assert!(
        preview_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::LinearIssue)
    );
    Ok(())
}

#[test]
fn combined_github_linear_and_bitbucket_config_validates_plans_and_evaluates_once() -> TestResult {
    let harness = Harness::new("all-three")?;
    let cfg_dir = harness.0.join("config");
    let cfg_path = Harness::write_config(
        &cfg_dir,
        r#"version = 1

[linear]
team = "ENG"
workspace = "work"

[contexts.work.repositories."acme-corp/gh-service"]
forge = "github"

[contexts.work.repositories."acme-corp/service"]
forge = "bitbucket"
"#,
    )?;
    let cfg_dir_str = cfg_dir.to_str().ok_or("cfg dir")?;
    let cfg_str = cfg_path.to_str().ok_or("cfg path")?;

    let validated = harness.run_bin(&["validate", "--config-dir", cfg_dir_str])?;
    assert!(
        validated.status.success(),
        "validate stderr={}",
        String::from_utf8_lossy(&validated.stderr)
    );

    let baseline = harness.run_pass(&["--config", cfg_str])?;
    assert_eq!(baseline.status, RunStatus::BaselineInitialized);
    assert!(baseline.partial_errors.is_empty());
    let baseline_plan = baseline.plan.as_ref().ok_or("baseline plan")?;
    assert!(
        baseline_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::Issue
                && item.candidate.work_id == "acme-corp/gh-service#101")
    );
    assert!(
        baseline_plan
            .items
            .iter()
            .any(|item| item.candidate.kind == CandidateKind::LinearIssue
                && item.candidate.work_id == "ENG-42")
    );

    let state = StateStore::new(harness.0.join("state"), RunMode::DryRun)
        .load_state()?
        .ok_or("persisted state")?;
    assert!(state.adapter_memory(AdapterId::Github).is_some());
    assert!(state.adapter_memory(AdapterId::Linear).is_some());
    assert!(state.adapter_memory(AdapterId::Bitbucket).is_some());

    let github = harness.add_events_on_all_sources()?;
    harness.make_due()?;
    let diff = harness.run_pass(&["--config", cfg_str])?;
    assert_combined_diff_decisions(&harness, &diff)?;

    harness.make_due()?;
    let repeated = harness.run_pass(&["--config", cfg_str])?;
    assert!(
        repeated.partial_errors.is_empty(),
        "repeated partial_errors={:?}",
        repeated.partial_errors
    );
    assert_eq!(repeated.counters.events_detected, 0);
    assert_eq!(repeated.counters.decisions_created, 0);
    assert_eq!(repeated.pending_decisions.len(), 3);

    assert_preview_and_partial_isolation(&harness, cfg_str, github)
}
