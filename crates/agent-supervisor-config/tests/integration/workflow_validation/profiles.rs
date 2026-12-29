use std::error::Error;

use agent_supervisor_config::WorkflowForge;

use crate::workflow_support::{BASE, Harness};

#[test]
fn rejects_unknown_profiles_and_unsupported_combinations() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let base = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofile = \"worker\"",
    );
    harness.write(&base)?;
    harness.rejects("unknown profile")?;
    for (definition, diagnostic) in [
        (
            "harness = \"codex\"\nmodel = \"gpt-5\"\nprovider_pool = \"cursor\"",
            "unsupported harness/provider pool",
        ),
        (
            "harness = \"claude\"\nmodel = \"--dangerously-skip-permissions\"\nprovider_pool = \"local\"",
            "invalid model",
        ),
        (
            "harness = \"codex\"\nmodel = \"gpt-5\"\nprovider_pool = \"codex\"\nsettings = \"/tmp/settings.json\"",
            "settings are supported only by Claude",
        ),
        (
            "harness = \"claude\"\nmodel = \"qwen\"\nprovider_pool = \"local\"\nsettings = \"relative.json\"",
            "settings path must be absolute",
        ),
        (
            "harness = \"claude\"\nmodel = \"qwen\"\nprovider_pool = \"local\"\napi_key = \"secret\"",
            "unknown field",
        ),
    ] {
        harness.write(&format!("{base}\n[profiles.worker]\n{definition}\n"))?;
        harness.rejects(diagnostic)?;
    }
    let base = BASE.replace(
        "[workflows.ticket.steps.wait_ci]",
        "[workflows.ticket.steps.wait_ci]\nprofile = \"worker\"",
    );
    harness.write(&format!("{base}\n[profiles.worker]\nharness = \"claude\"\nmodel = \"qwen\"\nprovider_pool = \"local\"\n"))?;
    harness.rejects("profiles require an agent action")?;
    Ok(())
}

#[test]
fn rejects_empty_invalid_duplicate_and_conflicting_profile_lists() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let catalog = r#"
[profiles.agy]
harness = "agy"
model = "gemini-4-neon-high"
provider_pool = "antigravity"

[profiles.codex]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"
"#;
    for (step_lines, diagnostic) in [
        ("profiles = []", "must not be empty"),
        ("profiles = [\"missing\"]", "unknown profile"),
        ("profiles = [\"agy\", \"missing\"]", "unknown profile"),
        ("profiles = [\"\"]", "invalid profile"),
        ("profiles = [\"agy\", \"   \"]", "invalid profile"),
        ("profiles = [\"bad name\"]", "invalid profile"),
        ("profiles = [\"agy\", \"agy\"]", "duplicate"),
        (
            "profile = \"agy\"\nprofiles = [\"codex\"]",
            "cannot set both profile and profiles",
        ),
    ] {
        let body = BASE.replace(
            "[workflows.ticket.steps.start]",
            &format!("[workflows.ticket.steps.start]\n{step_lines}"),
        );
        harness.write(&format!("{body}{catalog}"))?;
        harness.rejects(diagnostic)?;
    }

    let wait_list = BASE.replace(
        "[workflows.ticket.steps.wait_ci]",
        "[workflows.ticket.steps.wait_ci]\nprofiles = [\"agy\", \"codex\"]",
    );
    harness.write(&format!("{wait_list}{catalog}"))?;
    harness.rejects("profiles require an agent action")?;

    for (rule_lines, diagnostic) in [
        ("profiles = []", "must not be empty"),
        ("profiles = [\"missing\"]", "unknown profile"),
        ("profiles = [\"agy\", \"agy\"]", "duplicate"),
        (
            "profile = \"agy\"\nprofiles = [\"codex\"]",
            "cannot set both profile and profiles",
        ),
    ] {
        harness.write(&format!(
            "{BASE}{catalog}\n[contexts.work.steps.ticket.start]\n{rule_lines}\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprofiles = [\"codex\"]\n"
        ))?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}

#[test]
fn validates_omitted_and_explicit_models_for_codex_and_agy_profiles() -> Result<(), Box<dyn Error>>
{
    let harness = Harness::new()?;
    let ordered = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofiles = [\"agy\", \"codex\"]",
    );

    harness.write(&format!(
        "{ordered}\n[profiles.agy]\nharness = \"agy\"\nprovider_pool = \"antigravity\"\n[profiles.codex]\nharness = \"codex\"\nprovider_pool = \"codex\"\n"
    ))?;
    let resolved = harness.load()?.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/api",
        None,
    )?;
    let omitted_models: Vec<_> = resolved
        .profiles("ticket", "start")
        .into_iter()
        .map(|profile| (profile.name, profile.definition.model))
        .collect();
    assert_eq!(
        omitted_models,
        vec![("agy".to_owned(), None), ("codex".to_owned(), None)]
    );

    for (name, harness_name, pool, valid_model) in [
        ("codex", "codex", "codex", "gpt-5"),
        ("agy", "agy", "antigravity", "gemini-4-neon-high"),
    ] {
        let single = BASE.replace(
            "[workflows.ticket.steps.start]",
            &format!("[workflows.ticket.steps.start]\nprofile = {name:?}"),
        );
        harness.write(&format!(
            "{single}\n[profiles.{name}]\nharness = {harness_name:?}\nprovider_pool = {pool:?}\n"
        ))?;
        let single_profile = harness
            .load()?
            .resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?
            .profile("ticket", "start")
            .ok_or("single omitted-model profile")?;
        assert_eq!(single_profile.name, name);
        assert_eq!(single_profile.definition.model, None);

        harness.write(&format!(
            "{single}\n[profiles.{name}]\nharness = {harness_name:?}\nmodel = {valid_model:?}\nprovider_pool = {pool:?}\n"
        ))?;
        let valid_profile = harness
            .load()?
            .resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?
            .profile("ticket", "start")
            .ok_or("single explicit-model profile")?;
        assert_eq!(valid_profile.definition.model.as_deref(), Some(valid_model));
    }

    harness.write(&format!(
        "{ordered}\n[profiles.agy]\nharness = \"agy\"\nmodel = \"gemini-4-neon-high\"\nprovider_pool = \"antigravity\"\n[profiles.codex]\nharness = \"codex\"\nmodel = \"gpt-5\"\nprovider_pool = \"codex\"\n"
    ))?;
    let explicit_models: Vec<_> = harness
        .load()?
        .resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?
        .profiles("ticket", "start")
        .into_iter()
        .map(|profile| (profile.name, profile.definition.model))
        .collect();
    assert_eq!(
        explicit_models,
        vec![
            ("agy".to_owned(), Some("gemini-4-neon-high".to_owned())),
            ("codex".to_owned(), Some("gpt-5".to_owned())),
        ]
    );
    Ok(())
}

#[test]
fn rejects_invalid_models_for_codex_and_agy_profiles() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let ordered = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofiles = [\"agy\", \"codex\"]",
    );

    for (name, harness_name, pool, bad_model) in [
        ("codex", "codex", "codex", ""),
        ("codex", "codex", "codex", "   "),
        ("codex", "codex", "codex", "--dangerously-skip-permissions"),
        ("codex", "codex", "codex", "gpt 5"),
        ("agy", "agy", "antigravity", ""),
        ("agy", "agy", "antigravity", "   "),
        ("agy", "agy", "antigravity", "-bad-model"),
        ("agy", "agy", "antigravity", "gemini model"),
    ] {
        let single = BASE.replace(
            "[workflows.ticket.steps.start]",
            &format!("[workflows.ticket.steps.start]\nprofile = {name:?}"),
        );
        harness.write(&format!(
            "{single}\n[profiles.{name}]\nharness = {harness_name:?}\nmodel = {bad_model:?}\nprovider_pool = {pool:?}\n"
        ))?;
        harness.rejects("invalid model")?;

        let (other_name, other_harness, other_pool) = if name == "codex" {
            ("agy", "agy", "antigravity")
        } else {
            ("codex", "codex", "codex")
        };
        harness.write(&format!(
            "{ordered}\n[profiles.{name}]\nharness = {harness_name:?}\nmodel = {bad_model:?}\nprovider_pool = {pool:?}\n[profiles.{other_name}]\nharness = {other_harness:?}\nprovider_pool = {other_pool:?}\n"
        ))?;
        harness.rejects("invalid model")?;
    }

    Ok(())
}
