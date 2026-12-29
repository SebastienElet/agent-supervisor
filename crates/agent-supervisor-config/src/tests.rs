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
        prompt_files = ["prompts/criteria.md"]
        skills = ["implement"]
        entry_skill = "implement"
        entry_skill_args = "{{repo}}"
        variables = ["repo"]
        required_variables = ["repo"]
        next = { done = "wait_ci", blocked = "human" }
    "#,
    )?;
    let patch: Step = toml::from_str(
        r#"
        when = []
        priority = 100
        prompt_files = []
        skills = ["review"]
        entry_skill = "review"
        entry_skill_args = "{{repo}} — review"
        variables = []
        required_variables = []
        next = { done = "human" }
    "#,
    )?;
    step.apply(&patch);
    assert_eq!(step.on, Some(vec!["issue_ready".to_owned()]));
    assert_eq!(step.when, Some(vec![]));
    assert_eq!(step.prompt_files, Some(vec![]));
    assert_eq!(step.skills, Some(vec!["review".to_owned()]));
    assert_eq!(step.entry_skill.as_deref(), Some("review"));
    assert_eq!(step.entry_skill_args.as_deref(), Some("{{repo}} — review"));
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

#[test]
fn legacy_session_events_section_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let document: super::ConfigDocument = toml::from_str(
        r#"
        version = 1

        [session_events]
        enabled = true
        max_retained_events = 256
        max_seen_ids = 1024
        max_sessions = 64
        max_age_secs = 86400
        unknown_legacy_key = "ignored"
    "#,
    )?;
    assert_eq!(document.version, 1);
    let rendered = toml::to_string_pretty(&document)?;
    assert!(!rendered.contains("session_events"), "{rendered}");
    Ok(())
}

fn load_lifecycle_test_config(
    label: &str,
    body: &str,
) -> Result<Result<super::WorkflowConfig, super::ConfigError>, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!(
        "agent-supervisor-config-lifecycle-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("config.toml");
    std::fs::write(&path, body)?;
    let loaded = super::WorkflowConfig::load_file(&path);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(loaded)
}

#[test]
fn github_lifecycle_mode_defaults_to_legacy_and_supports_shadow_pilot_and_rollback()
-> Result<(), Box<dyn Error>> {
    use super::GithubLifecycleMode;

    let legacy_cfg = load_lifecycle_test_config(
        "default-legacy",
        r#"
version = 1
[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "work-bot"
"#,
    )??;
    assert_eq!(
        legacy_cfg.github_lifecycle_mode("acme/service"),
        GithubLifecycleMode::Legacy
    );
    assert!(legacy_cfg.github_lifecycle_modes().is_empty());

    let shadow_cfg = load_lifecycle_test_config(
        "shadow",
        r#"
version = 1
[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "work-bot"
lifecycle_mode = "shadow"
"#,
    )??;
    assert_eq!(
        shadow_cfg.github_lifecycle_mode("acme/service"),
        GithubLifecycleMode::Shadow
    );

    let pilot_cfg = load_lifecycle_test_config(
        "pilot",
        r#"
version = 1
[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "work-bot"
checkout = "/tmp/acme-service"
lifecycle_mode = "pilot"
"#,
    )??;
    assert_eq!(
        pilot_cfg.github_lifecycle_mode("acme/service"),
        GithubLifecycleMode::Pilot
    );

    let rollback_cfg = load_lifecycle_test_config(
        "rollback",
        r#"
version = 1
[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "work-bot"
checkout = "/tmp/acme-service"
lifecycle_mode = "legacy"
"#,
    )??;
    assert_eq!(
        rollback_cfg.github_lifecycle_mode("acme/service"),
        GithubLifecycleMode::Legacy
    );
    Ok(())
}

#[test]
fn github_lifecycle_mode_rejects_missing_checkout_non_github_and_invalid_values()
-> Result<(), Box<dyn Error>> {
    let pilot_no_checkout = load_lifecycle_test_config(
        "pilot-no-checkout",
        r#"
version = 1
[contexts.work.repositories."acme/service"]
forge = "github"
policy = "trusted"
user = "work-bot"
lifecycle_mode = "pilot"
"#,
    )?;
    assert!(pilot_no_checkout.is_err());

    let bitbucket_shadow = load_lifecycle_test_config(
        "bitbucket-shadow",
        r#"
version = 1
[contexts.work.repositories."team/repo"]
forge = "bitbucket"
policy = "observe"
lifecycle_mode = "shadow"
"#,
    )?;
    assert!(bitbucket_shadow.is_err());

    let invalid_mode = load_lifecycle_test_config(
        "invalid-mode",
        r#"
version = 1
[contexts.work.repositories."acme/service"]
forge = "github"
policy = "observe"
lifecycle_mode = "bogus"
"#,
    )?;
    assert!(invalid_mode.is_err());
    Ok(())
}

#[test]
fn legacy_incidents_config_section_is_discarded_on_load() -> Result<(), Box<dyn Error>> {
    let config = load_lifecycle_test_config(
        "legacy-incidents",
        r#"
version = 1

[incidents]
enabled = true
target = "acme/harness"
labels = ["supervisor-incident"]
max_open_issues = 3

[contexts.work.repositories."acme/service"]
forge = "github"
"#,
    )??;
    let rendered = toml::to_string_pretty(config.document())?;
    assert!(!rendered.contains("incidents"), "{rendered}");
    assert!(!rendered.contains("acme/harness"), "{rendered}");
    Ok(())
}
