use std::error::Error;

use agent_supervisor_config::{Harness as AgentHarness, ProviderPoolQuota, WorkflowForge};

use crate::workflow_support::{BASE, Harness};

#[test]
fn profiles_share_a_pool_and_follow_step_rule_precedence() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let base = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofile = \"qwen\"",
    );
    harness.write(&format!(
        r#"{base}
[profiles.qwen]
harness = "claude"
model = "qwen3-coder"
provider_pool = "local"
[profiles.oss]
harness = "claude"
model = "gpt-oss-120b"
provider_pool = "local"
[contexts.work.repositories."acme-corp/api".steps.ticket.start]
profile = "oss"
"#
    ))?;
    let config = harness.load()?;
    for (repo, name, model, origin) in [
        (
            "acme-corp/api",
            "oss",
            "gpt-oss-120b",
            "contexts.work.repositories.acme-corp/api",
        ),
        ("acme-corp/web", "qwen", "qwen3-coder", "global.workflow"),
    ] {
        let resolved =
            config.resolve_with_origins("work", WorkflowForge::Github, repo, Some("work-bot"))?;
        let profile = resolved.profile("ticket", "start").ok_or("profile")?;
        assert_eq!(profile.name, name);
        assert_eq!(profile.origin, origin);
        assert_eq!(profile.definition.model.as_deref(), Some(model));
        assert_eq!(profile.definition.provider_pool, "local");
        assert_eq!(profile.definition.harness, AgentHarness::Claude);
        assert!(resolved.resolved.permissions.is_empty());
    }
    Ok(())
}

#[test]
fn ordered_profile_lists_resolve_with_rule_precedence_and_clear_opposite_field()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let base = BASE.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofiles = [\"agy\", \"codex\"]",
    );
    harness.write(&format!(
        r#"{base}
[profiles.agy]
harness = "agy"
model = "gemini-4-neon-high"
provider_pool = "antigravity"
[profiles.codex]
harness = "codex"
model = "gpt-5"
provider_pool = "codex"
[profiles.cursor]
harness = "cursor"
model = "grok-4.7"
provider_pool = "cursor"
[contexts.work.repositories."acme-corp/api".steps.ticket.start]
profiles = ["cursor", "codex"]
[contexts.work.repositories."acme-corp/web".steps.ticket.start]
profile = "codex"
"#
    ))?;
    let config = harness.load()?;

    let api = config.resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?;
    let api_profiles = api.profiles("ticket", "start");
    let api_names: Vec<_> = api_profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(api_names, vec!["cursor", "codex"]);
    assert_eq!(
        api_profiles.first().map(|p| p.origin.as_str()),
        Some("contexts.work.repositories.acme-corp/api")
    );
    assert!(api.fields.contains_key("steps.ticket.start.profiles"));
    assert!(!api.fields.contains_key("steps.ticket.start.profile"));

    let web = config.resolve_with_origins("work", WorkflowForge::Github, "acme-corp/web", None)?;
    let web_profile = web.profile("ticket", "start").ok_or("web profile")?;
    assert_eq!(web_profile.name, "codex");
    assert_eq!(
        web_profile.origin,
        "contexts.work.repositories.acme-corp/web"
    );
    assert!(web.fields.contains_key("steps.ticket.start.profile"));
    assert!(!web.fields.contains_key("steps.ticket.start.profiles"));

    let personal = config.resolve_with_origins(
        "personal",
        WorkflowForge::Github,
        "personal-org/tool",
        None,
    )?;
    let personal_profiles = personal.profiles("ticket", "start");
    let personal_names: Vec<_> = personal_profiles.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(personal_names, vec!["agy", "codex"]);
    assert_eq!(
        personal_profiles.first().map(|p| p.origin.as_str()),
        Some("global.workflow")
    );
    Ok(())
}

#[test]
fn provider_pools_resolve_with_provenance_and_remain_opt_in() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(BASE)?;
    let default_config = harness.load()?;
    assert!(default_config.provider_pools().is_empty());

    harness.write(&format!(
        r#"{BASE}
[provider_pools.local]
active_agents = 1
failure_threshold = 3
cooldown_secs = 300
quota = "none"

[provider_pools.codex]
active_agents = 2
"#
    ))?;
    let config = harness.load()?;
    let local = config
        .provider_pools()
        .get("local")
        .ok_or("missing local pool")?;
    assert_eq!(local.active_agents, Some(1));
    assert_eq!(local.failure_threshold, Some(3));
    assert_eq!(local.cooldown_secs, Some(300));
    assert_eq!(local.quota, ProviderPoolQuota::None);

    let resolved =
        config.resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?;
    assert_eq!(resolved.resolved.provider_pools.len(), 2);
    let cap = resolved
        .fields
        .get("provider_pools.local.active_agents")
        .ok_or("expected provider_pools.local.active_agents provenance")?;
    assert_eq!(cap.winner, "global.provider_pool");
    assert_eq!(cap.value.as_u64(), Some(1));
    let cooldown = resolved
        .fields
        .get("provider_pools.local.cooldown_secs")
        .ok_or("expected provider_pools.local.cooldown_secs provenance")?;
    assert_eq!(cooldown.winner, "global.provider_pool");
    assert_eq!(cooldown.value.as_u64(), Some(300));
    Ok(())
}
