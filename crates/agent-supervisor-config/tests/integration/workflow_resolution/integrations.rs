use std::{error::Error, path::PathBuf};

use agent_supervisor_config::{ReviewYieldPolicy, WorkflowForge};
use serde_json::json;

use crate::workflow_support::{BASE, Harness};

#[test]
fn webhook_destinations_bind_per_context_and_default_to_none_when_omitted()
-> Result<(), Box<dyn Error>> {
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
fn review_yield_is_opt_in_per_repository_and_records_provenance() -> Result<(), Box<dyn Error>> {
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
