use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::Forge;
use agent_supervisor_planning::CapacityCaps;

use super::{Step, WorkflowForge, model::CapOverrides};

#[test]
fn step_patch_retains_missing_fields_replaces_lists_and_merges_transitions()
-> Result<(), Box<dyn Error>> {
    let mut step: Step = toml::from_str(
        r#"
        on = ["issue_ready"]
        when = ["assigned"]
        priority = 60
        action = "agent"
        prompt = "prompts/start.md"
        skills = ["implement"]
        variables = ["repo"]
        required_variables = ["repo"]
        next = { done = "wait_ci", blocked = "human" }
    "#,
    )?;
    let patch: Step = toml::from_str(
        r#"
        when = []
        priority = 100
        skills = ["review"]
        variables = []
        required_variables = []
        next = { done = "human" }
    "#,
    )?;
    step.apply(&patch);
    assert_eq!(step.on, Some(vec!["issue_ready".to_owned()]));
    assert_eq!(step.when, Some(vec![]));
    assert_eq!(step.skills, Some(vec!["review".to_owned()]));
    assert_eq!(step.variables, Some(vec![]));
    assert_eq!(step.required_variables, Some(vec![]));
    assert_eq!(step.priority, Some(100));
    assert_eq!(step.prompt.as_deref(), Some("prompts/start.md"));
    assert_eq!(
        step.next,
        BTreeMap::from([
            ("done".to_owned(), "human".to_owned()),
            ("blocked".to_owned(), "human".to_owned()),
        ])
    );
    Ok(())
}

#[test]
fn cap_patch_retains_each_omitted_limit() {
    let mut caps = CapacityCaps::default();
    CapOverrides {
        open_tasks: Some(4),
        ..CapOverrides::default()
    }
    .apply(&mut caps);
    assert_eq!(
        caps,
        CapacityCaps {
            active_agents: 3,
            open_tasks: 4,
            active_per_repo: 1,
            new_starts_per_pass: 1
        }
    );
}

#[test]
fn workflow_forge_conversions_round_trip_supported_forges_and_reject_gitlab()
-> Result<(), Box<dyn Error>> {
    assert_eq!(Forge::from(WorkflowForge::Github), Forge::Github);
    assert_eq!(Forge::from(WorkflowForge::Bitbucket), Forge::Bitbucket);
    assert_eq!(
        WorkflowForge::try_from(Forge::Github)?,
        WorkflowForge::Github
    );
    assert_eq!(
        WorkflowForge::try_from(Forge::Bitbucket)?,
        WorkflowForge::Bitbucket
    );
    assert!(WorkflowForge::try_from(Forge::Gitlab).is_err());
    Ok(())
}

#[test]
fn legacy_worktree_overlaps_section_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let document: super::ConfigDocument = toml::from_str(
        r#"
        version = 1

        [worktree_overlaps]
        enabled = true
        base_refs = ["origin/main"]
        max_pairs = 64
        unknown_legacy_key = "ignored"
    "#,
    )?;
    let serialized = toml::to_string(&document)?;
    assert!(!serialized.contains("worktree_overlaps"), "{serialized}");
    Ok(())
}

#[test]
fn legacy_loop_detection_section_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let document: super::ConfigDocument = toml::from_str(
        r#"
        version = 1

        [loop_detection]
        enabled = true
        repeated_failure_threshold = 3
        oscillation_cycles = 2
        unknown_legacy_key = "ignored"
    "#,
    )?;
    let serialized = toml::to_string(&document)?;
    assert!(!serialized.contains("loop_detection"), "{serialized}");
    Ok(())
}

#[test]
fn legacy_outcome_metrics_config_section_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let document: super::ConfigDocument = toml::from_str(
        r"
        version = 1

        [outcome_metrics]
        enabled = true
        window_secs = 3600
        abandoned_after_secs = 1200
        max_tasks = 64
        max_attempts_per_task = 8
    ",
    )?;
    assert_eq!(document.version, 1);
    let rendered = toml::to_string_pretty(&document)?;
    assert!(!rendered.contains("outcome_metrics"), "{rendered}");
    Ok(())
}
