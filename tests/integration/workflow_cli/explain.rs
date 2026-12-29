use std::error::Error;

use serde_json::json;

use crate::workflow_fixtures::{
    BASE_WORKFLOW_TOML, CONTEXT_OVERRIDE_TOML, EXACT_BOT_OVERRIDE_TOML, OWNER_OVERRIDE_TOML,
};

use super::CliHarness;

#[test]
fn validate_rejects_unknown_context_webhook_and_explain_reports_bound_destination()
-> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    harness.write(&format!(
        r#"{}
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"
"#,
        BASE_WORKFLOW_TOML.replace(
            "[contexts.work]\nbots = [\"work-bot\"]",
            "[contexts.work]\nwebhook = \"unknown_bot\"\nbots = [\"work-bot\"]"
        )
    ))?;
    harness.assert_validate_rejects("unknown webhook destination")?;

    harness.write(&format!(
        r#"{}
[webhooks.work_bot]
url_env = "AGENT_SUPERVISOR_WEBHOOK_URL_WORK"
secret_env = "AGENT_SUPERVISOR_WEBHOOK_SECRET_WORK"
"#,
        BASE_WORKFLOW_TOML.replace(
            "[contexts.work]\nbots = [\"work-bot\"]",
            "[contexts.work]\nwebhook = \"work_bot\"\nbots = [\"work-bot\"]"
        )
    ))?;
    let valid = harness.validate()?;
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );

    let result = harness.explain_json(&["--repo", "acme-corp/api"])?;
    assert_eq!(
        result.pointer("/resolution/resolved/webhook"),
        Some(&json!("work_bot"))
    );
    assert_eq!(
        result.pointer("/resolution/fields/webhook/value"),
        Some(&json!("work_bot"))
    );
    assert_eq!(
        result.pointer("/resolution/fields/webhook/winner"),
        Some(&json!("contexts.work"))
    );
    Ok(())
}

#[test]
fn explain_reports_winning_fields_and_inherited_transitions() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    for overrides in [
        [
            CONTEXT_OVERRIDE_TOML,
            OWNER_OVERRIDE_TOML,
            EXACT_BOT_OVERRIDE_TOML,
        ],
        [
            EXACT_BOT_OVERRIDE_TOML,
            CONTEXT_OVERRIDE_TOML,
            OWNER_OVERRIDE_TOML,
        ],
    ] {
        harness.write(&format!("{BASE_WORKFLOW_TOML}{}", overrides.concat()))?;
        let result = harness.explain_json(&[
            "--context",
            "work",
            "--repo",
            "acme-corp/api",
            "--bot",
            "work-bot",
        ])?;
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
            let resolved = result
                .get("resolution")
                .and_then(|resolution| resolution.get("fields"))
                .and_then(|fields| fields.get(field))
                .ok_or("field")?;
            assert_eq!(resolved.get("value"), Some(&value), "{field}");
            assert_eq!(resolved.get("winner"), Some(&json!(winner)), "{field}");
        }
        assert!(!harness.0.join("state").exists());
    }
    Ok(())
}

#[test]
fn explain_reports_resolved_profile_and_origin() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    let base = BASE_WORKFLOW_TOML.replace(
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
    let explained = harness.explain_json(&["--context", "work", "--repo", "acme-corp/api"])?;
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profile/value"),
        Some(&json!("oss"))
    );
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profile/winner"),
        Some(&json!("contexts.work.repositories.acme-corp/api"))
    );
    assert_eq!(
        explained.pointer("/resolution/resolved/profiles/oss/model"),
        Some(&json!("gpt-oss-120b"))
    );
    Ok(())
}

#[test]
fn explain_reports_ordered_profile_list_and_origin() -> Result<(), Box<dyn Error>> {
    let harness = CliHarness::new()?;
    let base = BASE_WORKFLOW_TOML.replace(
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
"#
    ))?;
    let explained = harness.explain_json(&["--context", "work", "--repo", "acme-corp/api"])?;
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profiles/value"),
        Some(&json!(["cursor", "codex"]))
    );
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profiles/winner"),
        Some(&json!("contexts.work.repositories.acme-corp/api"))
    );
    Ok(())
}
