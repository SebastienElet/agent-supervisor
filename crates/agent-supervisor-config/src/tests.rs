use std::{collections::BTreeMap, error::Error};

use agent_supervisor_domain::Forge;
use agent_supervisor_planning::CapacityCaps;

use super::{Step, WorkflowForge, model::CapOverrides, resolve::matches_repo};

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
fn owner_matching_never_admits_a_prefix_or_nested_owner() {
    assert!(matches_repo("acme-corp/*", "acme-corp/api"));
    assert!(matches_repo("acme-corp/*", "acme-corp/web"));
    assert!(!matches_repo("acme-corp/*", "acme-corporation/api"));
    assert!(!matches_repo("acme-corp/*", "nested/acme-corp/api"));
    assert!(!matches_repo("acme-corp/api", "acme-corp/web"));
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
