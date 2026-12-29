use std::error::Error;

use agent_supervisor_config::WorkflowForge;
use serde_json::json;

use crate::workflow_support::{BASE, Harness};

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
fn omitted_global_caps_record_default_origin_while_explicit_caps_record_global_caps()
-> Result<(), Box<dyn Error>> {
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
