use std::error::Error;

use agent_supervisor_config::{Action, Permission, WorkflowForge};
use serde_json::json;

use crate::workflow_support::{BASE, Harness};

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
