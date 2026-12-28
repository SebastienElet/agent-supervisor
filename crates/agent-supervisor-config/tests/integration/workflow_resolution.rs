use crate::workflow_support;

use std::error::Error;

use agent_supervisor_config::{Action, Harness as AgentHarness, Permission, WorkflowForge};
use workflow_support::{BASE, Harness};

const CONTEXT_OVERRIDES: &str = r#"
[contexts.work.caps]
active_agents = 2
[contexts.work.steps.ticket.start]
on = ["issue_assigned"]
when = ["ready", "available"]
priority = 70
skills = ["review", "implement"]
"#;

const OWNER_OVERRIDES: &str = r#"
[contexts.work.owners."acme-corp".steps.ticket.start]
priority = 90
skills = ["review"]
"#;

const BOT_OVERRIDES: &str = r#"
[contexts.work.repositories."acme-corp/api".bots."work-bot"]
permissions = ["publish", "approve"]
[contexts.work.repositories."acme-corp/api".bots."work-bot".steps.ticket.start]
priority = 100
prompt = "prompts/api.md"
when = []
skills = []
next = { pr_opened = "human" }
"#;

#[test]
fn hierarchical_levels_resolve_fields_in_all_declaration_orders() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for overrides in [
        [CONTEXT_OVERRIDES, OWNER_OVERRIDES, BOT_OVERRIDES],
        [CONTEXT_OVERRIDES, BOT_OVERRIDES, OWNER_OVERRIDES],
        [OWNER_OVERRIDES, CONTEXT_OVERRIDES, BOT_OVERRIDES],
        [OWNER_OVERRIDES, BOT_OVERRIDES, CONTEXT_OVERRIDES],
        [BOT_OVERRIDES, CONTEXT_OVERRIDES, OWNER_OVERRIDES],
        [BOT_OVERRIDES, OWNER_OVERRIDES, CONTEXT_OVERRIDES],
    ] {
        harness.write(&format!("{BASE}{}", overrides.concat()))?;
        let config = harness.load()?;
        let api = config.resolve(
            "work",
            WorkflowForge::Github,
            "acme-corp/api",
            Some("work-bot"),
        )?;
        let web = config.resolve(
            "work",
            WorkflowForge::Github,
            "acme-corp/web",
            Some("work-bot"),
        )?;
        let start = api
            .workflows
            .get("ticket")
            .and_then(|w| w.steps.get("start"))
            .ok_or("start")?;
        assert_eq!(api.caps.active_agents, 2);
        assert_eq!(api.caps.open_tasks, 6);
        assert_eq!(api.permissions, [Permission::Publish, Permission::Approve]);
        assert_eq!(start.priority, Some(100));
        assert_eq!(start.prompt.as_deref(), Some("prompts/api.md"));
        assert_eq!(
            start.on.as_deref(),
            Some(["issue_assigned".to_owned()].as_slice())
        );
        assert_eq!(start.when.as_deref(), Some([].as_slice()));
        assert_eq!(start.skills.as_deref(), Some([].as_slice()));
        assert_eq!(start.action, Some(Action::Agent));
        assert_eq!(
            start.next.get("pr_opened").map(String::as_str),
            Some("human")
        );
        assert_eq!(start.next.get("blocked").map(String::as_str), Some("human"));

        let web_start = web
            .workflows
            .get("ticket")
            .and_then(|w| w.steps.get("start"))
            .ok_or("web start")?;
        assert_eq!(web_start.priority, Some(90));
        assert_eq!(
            web_start.skills.as_deref(),
            Some(["review".to_owned()].as_slice())
        );
        assert_eq!(web_start.prompt.as_deref(), Some("prompts/start.md"));
        assert!(web.permissions.is_empty());

        let isolated = config.resolve(
            "personal",
            WorkflowForge::Github,
            "personal-org/tool",
            Some("work-bot"),
        )?;
        assert_eq!(isolated.caps.active_agents, 3);
        assert!(isolated.permissions.is_empty());
        assert_eq!(
            isolated
                .workflows
                .get("ticket")
                .and_then(|w| w.steps.get("start"))
                .and_then(|s| s.priority),
            Some(60)
        );

        let anonymous = config.resolve("work", WorkflowForge::Github, "acme-corp/api", None)?;
        assert!(anonymous.permissions.is_empty());
        assert_eq!(
            anonymous
                .workflows
                .get("ticket")
                .and_then(|w| w.steps.get("start"))
                .and_then(|s| s.priority),
            Some(90)
        );
    }
    Ok(())
}

#[test]
fn resolution_rejects_undeclared_contexts_forges_repos_and_bots() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(&format!("{BASE}{CONTEXT_OVERRIDES}{OWNER_OVERRIDES}"))?;
    let config = harness.load()?;
    for (context, forge, repo, bot, message) in [
        (
            "work",
            WorkflowForge::Github,
            "acme-corp/missing",
            None,
            "unknown repository",
        ),
        (
            "work",
            WorkflowForge::Github,
            "acme-corporation/api",
            None,
            "unknown repository",
        ),
        (
            "missing",
            WorkflowForge::Github,
            "acme-corp/api",
            None,
            "unknown context",
        ),
        (
            "personal",
            WorkflowForge::Bitbucket,
            "personal-org/tool",
            None,
            "unknown repository",
        ),
        (
            "work",
            WorkflowForge::Github,
            "acme-corp/api",
            Some("wrong-bot"),
            "unknown bot identity",
        ),
        (
            "work",
            WorkflowForge::Github,
            "acme-corp/api",
            Some("*"),
            "unknown bot identity",
        ),
    ] {
        let result = config.resolve(context, forge, repo, bot);
        assert!(result.is_err());
        assert!(result.err().ok_or("error")?.to_string().contains(message));
    }
    Ok(())
}

#[test]
fn workflow_lists_replace_and_caps_cannot_be_lifted() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let cleared = BASE.replace(
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"",
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"\nworkflows = []\n[contexts.work.repositories.\"acme-corp/api\".caps]\nactive_agents = 3",
    );
    harness.write(&format!("{cleared}{CONTEXT_OVERRIDES}"))?;
    let resolved = harness.resolve()?;
    assert_eq!(resolved.caps.active_agents, 3);
    assert!(resolved.workflows.is_empty());

    let lifted = BASE.replace(
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"",
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"\n[contexts.work.repositories.\"acme-corp/api\".caps]\nactive_agents = 4",
    );
    harness.write(&format!("{lifted}{CONTEXT_OVERRIDES}"))?;
    harness.rejects("global hard cap")?;
    Ok(())
}

#[test]
fn resolve_with_origins_reports_winning_fields_and_inherited_transitions()
-> Result<(), Box<dyn Error>> {
    use serde_json::json;
    let harness = Harness::new()?;
    harness.write(&format!(
        "{BASE}{CONTEXT_OVERRIDES}{OWNER_OVERRIDES}{BOT_OVERRIDES}"
    ))?;
    let resolution = harness.load()?.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/api",
        Some("work-bot"),
    )?;
    for (field, value, winner) in [
        ("caps.active_agents", json!(2), "contexts.work"),
        ("caps.open_tasks", json!(6), "global.caps"),
        (
            "steps.ticket.start.priority",
            json!(100),
            "contexts.work.repositories.acme-corp/api.bots.work-bot",
        ),
        (
            "steps.ticket.start.on",
            json!(["issue_assigned"]),
            "contexts.work",
        ),
        (
            "steps.ticket.start.skills",
            json!([]),
            "contexts.work.repositories.acme-corp/api.bots.work-bot",
        ),
        (
            "steps.ticket.start.action",
            json!("agent"),
            "global.workflow",
        ),
        (
            "steps.ticket.start.next.pr_opened",
            json!("human"),
            "contexts.work.repositories.acme-corp/api.bots.work-bot",
        ),
        (
            "steps.ticket.start.next.blocked",
            json!("human"),
            "global.workflow",
        ),
        ("prohibited", json!(["merge"]), "global.prohibited"),
    ] {
        let resolved = resolution.fields.get(field).ok_or("field")?;
        assert_eq!(resolved.value, value, "{field}");
        assert_eq!(resolved.winner, winner, "{field}");
    }
    let web = harness.load()?.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/web",
        Some("work-bot"),
    )?;
    assert_eq!(
        web.fields
            .get("steps.ticket.start.priority")
            .ok_or("web score")?
            .winner,
        "contexts.work.owners.acme-corp"
    );
    Ok(())
}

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
fn budget_grok_bot_limit_is_optional_accepts_up_to_100_and_rejects_invalid()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    assert_eq!(harness.load()?.max_grok_bot_usage_percent(), None);

    harness.write(&format!("{BASE}\n[budget]\n"))?;
    assert_eq!(harness.load()?.max_grok_bot_usage_percent(), None);

    for (raw, expected) in [
        ("0.5", 0.5),
        ("85", 85.0),
        ("85.5", 85.5),
        ("95", 95.0),
        ("99.9", 99.9),
        ("100", 100.0),
        ("100.0", 100.0),
    ] {
        harness.write(&format!(
            "{BASE}\n[budget]\nmax_grok_bot_usage_percent = {raw}\n"
        ))?;
        let config = harness.load()?;
        let actual = config
            .max_grok_bot_usage_percent()
            .ok_or("expected configured max_grok_bot_usage_percent")?;
        assert!(
            (actual - expected).abs() < 1e-9,
            "raw={raw} actual={actual}"
        );
        let resolution =
            config.resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?;
        let field = resolution
            .fields
            .get("budget.max_grok_bot_usage_percent")
            .ok_or("expected provenance for budget.max_grok_bot_usage_percent")?;
        assert_eq!(field.winner, "global.budget");
        assert_eq!(field.value.as_f64(), Some(expected));
    }

    for (raw, diagnostic) in [
        ("0", "max_grok_bot_usage_percent"),
        ("0.0", "max_grok_bot_usage_percent"),
        ("-1", "max_grok_bot_usage_percent"),
        ("-0.01", "max_grok_bot_usage_percent"),
        ("100.01", "max_grok_bot_usage_percent"),
        ("101", "max_grok_bot_usage_percent"),
        ("nan", "max_grok_bot_usage_percent"),
        ("inf", "max_grok_bot_usage_percent"),
        ("-inf", "max_grok_bot_usage_percent"),
        ("\"95\"", "config.toml"),
        ("true", "config.toml"),
    ] {
        harness.write(&format!(
            "{BASE}\n[budget]\nmax_grok_bot_usage_percent = {raw}\n"
        ))?;
        harness.rejects(diagnostic)?;
    }

    harness.write(&format!("{BASE}\n[budget]\nunknown_limit = 90\n"))?;
    harness.rejects("unknown field")?;
    Ok(())
}

#[test]
fn webhook_destinations_bind_per_context_and_default_to_none_when_omitted()
-> Result<(), Box<dyn Error>> {
    use serde_json::json;

    let harness = Harness::new()?;
    let default_config = harness.load()?;
    assert!(default_config.webhooks().is_empty());
    assert!(default_config.context_webhooks().is_empty());
    let default_resolution = default_config.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/api",
        None,
    )?;
    assert_eq!(default_resolution.resolved.webhook, None);
    assert!(!default_resolution.fields.contains_key("webhook"));

    let with_webhooks = format!(
        r#"{}
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"

[webhooks.personal_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_PERSONAL"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_PERSONAL"
"#,
        BASE.replace(
            "[contexts.work]\nbots = [\"work-bot\"]",
            "[contexts.work]\nwebhook = \"work_bot\"\nbots = [\"work-bot\"]"
        )
    );
    harness.write(&with_webhooks)?;
    let config = harness.load()?;
    assert_eq!(config.webhooks().len(), 2);
    assert_eq!(
        config.context_webhooks().get("work").map(String::as_str),
        Some("work_bot")
    );
    assert_eq!(config.context_webhooks().get("personal"), None);

    let work = config.resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?;
    assert_eq!(work.resolved.webhook.as_deref(), Some("work_bot"));
    let field = work.fields.get("webhook").ok_or("webhook provenance")?;
    assert_eq!(field.value, json!("work_bot"));
    assert_eq!(field.winner, "contexts.work");

    let personal = config.resolve_with_origins(
        "personal",
        WorkflowForge::Github,
        "personal-org/tool",
        None,
    )?;
    assert_eq!(personal.resolved.webhook, None);
    assert!(!personal.fields.contains_key("webhook"));
    Ok(())
}

#[test]
fn self_update_is_optional_validates_checkout_and_records_provenance() -> Result<(), Box<dyn Error>>
{
    use std::path::PathBuf;

    let harness = Harness::new()?;
    assert_eq!(harness.load()?.self_update(), None);

    harness.write(&format!(
        "{BASE}\n[self_update]\ncheckout = \"/opt/agent-supervisor\"\n"
    ))?;
    let config = harness.load()?;
    let self_update = config
        .self_update()
        .ok_or("expected configured self_update")?;
    assert!(self_update.enabled);
    assert_eq!(
        self_update.checkout.as_deref(),
        Some(PathBuf::from("/opt/agent-supervisor").as_path())
    );
    let resolution =
        config.resolve_with_origins("work", WorkflowForge::Github, "acme-corp/api", None)?;
    let enabled = resolution
        .fields
        .get("self_update.enabled")
        .ok_or("expected self_update.enabled provenance")?;
    assert_eq!(enabled.winner, "global.self_update");
    assert_eq!(enabled.value.as_bool(), Some(true));
    let checkout = resolution
        .fields
        .get("self_update.checkout")
        .ok_or("expected self_update.checkout provenance")?;
    assert_eq!(checkout.winner, "global.self_update");
    assert_eq!(checkout.value.as_str(), Some("/opt/agent-supervisor"));

    harness.write(&format!("{BASE}\n[self_update]\nenabled = true\n"))?;
    let auto_config = harness.load()?;
    let auto = auto_config
        .self_update()
        .ok_or("expected self_update without explicit checkout")?;
    assert!(auto.enabled);
    assert_eq!(auto.checkout, None);

    harness.write(&format!("{BASE}\n[self_update]\nenabled = false\n"))?;
    let disabled_config = harness.load()?;
    let disabled = disabled_config
        .self_update()
        .ok_or("expected disabled self_update")?;
    assert!(!disabled.enabled);

    for (raw, diagnostic) in [
        ("checkout = \"relative/path\"", "self_update.checkout"),
        ("checkout = \"\"", "self_update.checkout"),
        ("checkout = \"/opt/../escape\"", "self_update.checkout"),
        (
            "enabled = false\ncheckout = \"relative/path\"",
            "self_update.checkout",
        ),
        ("branch = \"dev\"", "unknown field"),
    ] {
        harness.write(&format!("{BASE}\n[self_update]\n{raw}\n"))?;
        harness.rejects(diagnostic)?;
    }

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
    assert_eq!(
        local.quota,
        agent_supervisor_config::ProviderPoolQuota::None
    );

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

#[test]
fn omitted_global_caps_record_default_origin_while_explicit_caps_record_global_caps()
-> Result<(), Box<dyn Error>> {
    use serde_json::json;

    let harness = Harness::new()?;
    harness.write(&BASE.replace("new_starts_per_pass = 1\n", ""))?;
    let omitted = harness.load()?.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/api",
        None,
    )?;
    assert_eq!(omitted.resolved.caps.new_starts_per_pass, 1);
    let field = omitted
        .fields
        .get("caps.new_starts_per_pass")
        .ok_or("caps.new_starts_per_pass")?;
    assert_eq!(field.value, json!(1));
    assert_eq!(field.winner, "default");

    harness.write(&BASE.replace("new_starts_per_pass = 1", "new_starts_per_pass = 3"))?;
    let explicit = harness.load()?.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/api",
        None,
    )?;
    assert_eq!(explicit.resolved.caps.new_starts_per_pass, 3);
    let field = explicit
        .fields
        .get("caps.new_starts_per_pass")
        .ok_or("caps.new_starts_per_pass")?;
    assert_eq!(field.value, json!(3));
    assert_eq!(field.winner, "global.caps");
    Ok(())
}

#[test]
fn review_yield_is_opt_in_per_repository_and_records_provenance() -> Result<(), Box<dyn Error>> {
    use agent_supervisor_config::ReviewYieldPolicy;
    use serde_json::json;

    let harness = Harness::new()?;
    harness.write(&BASE.replace(
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"",
        "[contexts.work.repositories.\"acme-corp/api\"]\nforge = \"github\"\nreview_yield = \"withdraw\"",
    ))?;
    let loaded = harness.load()?;
    let api = loaded.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/api",
        Some("work-bot"),
    )?;
    let web = loaded.resolve_with_origins(
        "work",
        WorkflowForge::Github,
        "acme-corp/web",
        Some("work-bot"),
    )?;
    assert_eq!(api.resolved.review_yield, ReviewYieldPolicy::Withdraw);
    let field = api.fields.get("review_yield").ok_or("review_yield")?;
    assert_eq!(field.value, json!("withdraw"));
    assert_eq!(field.winner, "contexts.work.repositories.acme-corp/api");
    assert_eq!(web.resolved.review_yield, ReviewYieldPolicy::Disabled);
    assert!(!web.fields.contains_key("review_yield"));
    Ok(())
}
