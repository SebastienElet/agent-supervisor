use crate::workflow_support;

use std::{error::Error, fs};

use agent_supervisor_config::WorkflowForge;
use workflow_support::{BASE, Harness};

#[test]
fn omitted_variable_declarations_never_allow_template_variables() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(
        &BASE
            .replace("variables = [\"repo\", \"ticket.id\"]", "")
            .replace("required_variables = [\"repo\"]", ""),
    )?;
    harness.rejects("not declared")?;
    Ok(())
}

#[test]
fn rejects_each_workflow_failure_in_cli_and_resolver() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (body, diagnostic) in [
        (
            BASE.replace("when = [\"assigned\"]", "when = [\"{{unknown}}\"]"),
            "unknown variable",
        ),
        (
            BASE.replace(
                "variables = [\"repo\", \"ticket.id\"]",
                "variables = [\"steps.missing.start.result\"]",
            ),
            "unknown variable",
        ),
        (
            BASE.replace("prompt = \"prompts/start.md\"", ""),
            "missing prompt",
        ),
        (
            BASE.replace("prompts/start.md", "prompts/missing.md"),
            "prompt",
        ),
        (
            BASE.replace("pr_opened = \"wait_ci\"", "pr_opened = \"\""),
            "without target",
        ),
        (
            BASE.replace("pr_opened = \"wait_ci\"", "pr_opened = \"missing\""),
            "unknown target",
        ),
        (BASE.replace("max_visits = 3", ""), "unbounded cycle"),
        (
            BASE.replace("max_visits = 3", "max_visits = 0"),
            "max_visits must be positive",
        ),
        (
            BASE.replace("version = 1", "version = 2"),
            "unsupported config version",
        ),
        (
            BASE.replace("skills = [\"implement\"]", "skills = [\"missing\"]"),
            "unknown skill",
        ),
        (
            BASE.replace(
                "variables = [\"repo\", \"ticket.id\"]",
                "variables = [\"unknown\"]",
            ),
            "unknown variable",
        ),
        (
            BASE.replace(
                "required_variables = [\"repo\"]",
                "required_variables = [\"ticket.title\"]",
            ),
            "not declared",
        ),
        (
            BASE.replace("priority = 60", "unknown = 60"),
            "unknown field",
        ),
        (
            BASE.replace("action = \"agent\"", "action = \"shell\""),
            "unknown variant",
        ),
        (
            BASE.replace("on = [\"ticket_ready\"]", "on = [\"\"]"),
            "empty list entry",
        ),
        (
            BASE.replace(
                "on = [\"ticket_ready\"]",
                "on = [\"ticket_ready\", \"ticket_ready\"]",
            ),
            "duplicate",
        ),
        (
            BASE.replace("active_agents = 3", "active_agents = 0"),
            "cap active_agents",
        ),
    ] {
        harness.write(&body)?;
        harness.rejects(diagnostic)?;
    }
    harness.write(BASE)?;
    for (prompt, diagnostic) in [
        ("{{unknown}}", "unknown variable"),
        ("{{ticket.title}}", "not declared"),
        ("{{repo", "unterminated variable"),
        ("repo}}", "unmatched variable delimiter"),
        ("", "missing prompt content"),
    ] {
        fs::write(harness.0.join("prompts/start.md"), prompt)?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}

#[test]
fn rejects_each_invalid_override_in_cli_and_resolver() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for (owner, diagnostic) in [
        ("acme*", "invalid owner identity"),
        ("missing", "unknown owner reference"),
    ] {
        harness.write(&format!(
            "{BASE}\n[contexts.work.owners.\"{owner}\"]\nworkflows = [\"ticket\"]\n"
        ))?;
        harness.rejects(diagnostic)?;
    }

    for (suffix, diagnostic) in [
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"*\"]\nworkflows = [\"ticket\"]",
            "invalid bot identity",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"Work Bot\"]\nworkflows = [\"ticket\"]",
            "invalid bot identity",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"work-bot\"]\nworkflows = [\"missing\"]",
            "unknown workflow reference",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.missing.start]\npriority = 5",
            "unknown workflow reference",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.missing]\npriority = 5",
            "unknown step reference",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nprompt = \"prompts/missing.md\"",
            "prompt",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nnext = { done = \"\" }",
            "without target",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".steps.ticket.start]\nnext = { done = \"start\" }",
            "unbounded cycle",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"work-bot\"]\npermissions = [\"merge\"]",
            "prohibited globally",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".caps]\nopen_tasks = 7",
            "global hard cap",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".caps]\nactive_per_repo = 2",
            "global hard cap",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".caps]\nnew_starts_per_pass = 2",
            "global hard cap",
        ),
        (
            "\n[contexts.work.repositories.\"acme-corp/api\".bots.\"work-bot\"]\nprohibited = []",
            "unknown field",
        ),
    ] {
        harness.write(&format!("{BASE}{suffix}"))?;
        harness.rejects(diagnostic)?;
    }

    for (snippet, diagnostic) in [
        (
            BASE.replace(
                "[contexts.work]\nbots = [\"work-bot\"]",
                "[contexts.work]\nbots = [\"work-bot\"]\npermissions = [\"approve\"]",
            ),
            "unknown field",
        ),
        (
            format!("{BASE}\n[contexts.work.owners.\"acme-corp\"]\npermissions = [\"publish\"]\n"),
            "unknown field",
        ),
        (
            BASE.replace(
                "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"",
                "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"\npermissions = [\"approve\"]",
            ),
            "unknown field",
        ),
    ] {
        harness.write(&snippet)?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}

#[test]
fn rejects_invalid_definitions_even_when_overridden_or_unused() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(&BASE.replace("max_visits = 3", "").replace(
        "[contexts.work]\nbots = [\"work-bot\"]",
        "[contexts.work]\nbots = [\"work-bot\"]\nworkflows = []",
    ))?;
    harness.rejects("unbounded cycle")?;
    harness.write(&format!(
        "{BASE}\n[workflows.unused.steps.bad]\non=[]\npriority=0\naction='agent'"
    ))?;
    harness.rejects("missing prompt")?;
    Ok(())
}

#[test]
fn unrelated_bounds_do_not_hide_self_or_disconnected_cycles() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for transition in ["again='human'", "done='start'"] {
        harness.write(&format!(
            "{BASE}\n[workflows.ticket.steps.human.next]\n{transition}"
        ))?;
        harness.rejects("unbounded cycle")?;
    }
    harness.write(&format!("{BASE}\n[workflows.ticket.steps.unreachable]\non=[]\naction='wait'\npriority=0\nnext={{again='unreachable'}}"))?;
    harness.rejects("unbounded cycle")?;
    Ok(())
}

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

#[test]
fn rejects_unknown_webhook_destination_invalid_env_vars_and_inline_secrets()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let catalog = r#"
[webhooks.personal_bot]
url_env = "PERSONAL_WEBHOOK_URL"
secret_env = "PERSONAL_WEBHOOK_SECRET"
"#;

    harness.write(&format!(
        "{}{catalog}",
        BASE.replace(
            "[contexts.work]\nbots = [\"work-bot\"]",
            "[contexts.work]\nwebhook = \"missing_bot\"\nbots = [\"work-bot\"]"
        )
    ))?;
    harness.rejects("unknown webhook destination")?;

    for (webhook_toml, diagnostic) in [
        (
            "[webhooks.\"bad name\"]\nurl_env = \"A_URL\"\nsecret_env = \"A_SECRET\"\n",
            "invalid webhook destination identity",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"\"\nsecret_env = \"A_SECRET\"\n",
            "invalid environment variable",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"1BAD\"\nsecret_env = \"A_SECRET\"\n",
            "invalid environment variable",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"A_URL\"\nsecret_env = \"BAD-NAME\"\n",
            "invalid environment variable",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"SAME_VAR\"\nsecret_env = \"SAME_VAR\"\n",
            "must be distinct",
        ),
        (
            "[webhooks.work_bot]\nurl_env = \"A_URL\"\nsecret_env = \"A_SECRET\"\nsecret = \"inline\"\n",
            "unknown field",
        ),
        (
            "[webhooks.work_bot]\nurl = \"http://example.invalid/hook\"\nsecret_env = \"A_SECRET\"\n",
            "cleartext",
        ),
        (
            "[webhooks.work_bot]\nurl = \"https://example.invalid/hook\"\nurl_env = \"A_URL\"\nsecret_env = \"A_SECRET\"\n",
            "cannot set both url and url_env",
        ),
        (
            "[webhooks.work_bot]\nurl = \"https://example.invalid/hook\"\nsecret_file = \"webhook-secret\"\nsecret_env = \"A_SECRET\"\n",
            "cannot set both secret_file and secret_env",
        ),
        (
            "[webhooks.work_bot]\nurl = \"https://example.invalid/hook\"\nsecret_env = \"A_SECRET\"\ntimeout_secs = 0\n",
            "timeout_secs must be >= 1",
        ),
    ] {
        harness.write(&format!("{BASE}\n{webhook_toml}"))?;
        harness.rejects(diagnostic)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let secret_path = harness.0.join("webhook-secret");
        std::fs::write(&secret_path, "top-secret-token\n")?;
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644))?;
        harness.write(&format!(
            "{BASE}\n[webhooks.work_bot]\nurl = \"https://hooks.example.com/work\"\nsecret_file = \"webhook-secret\"\ntimeout_secs = 20\n"
        ))?;
        harness.rejects("0600")?;

        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600))?;
        harness.load()?;

        let link_path = harness.0.join("webhook-secret-link");
        symlink(&secret_path, &link_path)?;
        harness.write(&format!(
            "{BASE}\n[webhooks.work_bot]\nurl = \"https://hooks.example.com/work\"\nsecret_file = \"webhook-secret-link\"\n"
        ))?;
        harness.rejects("symlink")?;
    }
    Ok(())
}

#[test]
fn rejects_invalid_provider_pool_policies_and_measured_quota_bypass() -> Result<(), Box<dyn Error>>
{
    let harness = Harness::new()?;
    for (pool_toml, diagnostic) in [
        (
            "[provider_pools.\"bad pool\"]\nactive_agents = 1\n",
            "invalid pool identity",
        ),
        (
            "[provider_pools.local]\nactive_agents = 0\n",
            "active_agents must be positive",
        ),
        (
            "[provider_pools.local]\nactive_agents = 10\n",
            "cannot exceed global hard cap",
        ),
        (
            "[provider_pools.local]\nfailure_threshold = 3\n",
            "configured together",
        ),
        (
            "[provider_pools.local]\ncooldown_secs = 300\n",
            "configured together",
        ),
        (
            "[provider_pools.local]\nfailure_threshold = 0\ncooldown_secs = 300\n",
            "failure_threshold must be positive",
        ),
        (
            "[provider_pools.local]\nfailure_threshold = 3\ncooldown_secs = 0\n",
            "cooldown_secs must be between",
        ),
        (
            "[provider_pools.codex]\nquota = \"none\"\n",
            "cannot disable quota guards",
        ),
        (
            "[provider_pools.antigravity]\nquota = \"none\"\n",
            "cannot disable quota guards",
        ),
        (
            "[provider_pools.cursor]\nquota = \"none\"\n",
            "cannot disable quota guards",
        ),
        ("[provider_pools.local]\nunknown_key = 1\n", "unknown field"),
    ] {
        harness.write(&format!("{BASE}\n{pool_toml}"))?;
        harness.rejects(diagnostic)?;
    }
    Ok(())
}
