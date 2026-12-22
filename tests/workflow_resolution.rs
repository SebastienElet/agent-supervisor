mod workflow_support;

use std::error::Error;

use agent_supervisor::config::{Action, Forge, Permission};
use workflow_support::{BASE, Harness};

const CONTEXT: &str = r#"
[[rules]]
context = "work"
forge = "github"
repo = "*"
[rules.config.caps]
active_agents = 2
[rules.config.steps.ticket.start]
on = ["issue_assigned"]
when = ["ready", "available"]
priority = 70
skills = ["review", "implement"]
"#;

const OWNER: &str = r#"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/*"
[rules.config.steps.ticket.start]
priority = 90
skills = ["review"]
"#;

const EXACT: &str = r#"
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/api"
bot = "work-bot"
[rules.config]
permissions = ["publish", "approve"]
[rules.config.steps.ticket.start]
priority = 100
prompt = "prompts/api.md"
when = []
skills = []
next = { pr_opened = "human" }
"#;

#[test]
fn four_levels_resolve_fields_in_all_six_declaration_orders() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    for rules in [
        [CONTEXT, OWNER, EXACT],
        [CONTEXT, EXACT, OWNER],
        [OWNER, CONTEXT, EXACT],
        [OWNER, EXACT, CONTEXT],
        [EXACT, CONTEXT, OWNER],
        [EXACT, OWNER, CONTEXT],
    ] {
        harness.write(&format!("{BASE}{}", rules.concat()))?;
        let config = harness.load()?;
        let api = config.resolve("work", Forge::Github, "acme-corp/api", Some("work-bot"))?;
        let web = config.resolve("work", Forge::Github, "acme-corp/web", Some("work-bot"))?;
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
        let start = web
            .workflows
            .get("ticket")
            .and_then(|w| w.steps.get("start"))
            .ok_or("web start")?;
        assert_eq!(start.priority, Some(90));
        assert_eq!(
            start.skills.as_deref(),
            Some(["review".to_owned()].as_slice())
        );
        assert_eq!(start.prompt.as_deref(), Some("prompts/start.md"));
        assert!(web.permissions.is_empty());
        for (context, forge) in [("personal", Forge::Github), ("work", Forge::Bitbucket)] {
            let isolated = config.resolve(context, forge, "acme-corp/api", Some("work-bot"))?;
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
        }
        let anonymous = config.resolve("work", Forge::Github, "acme-corp/api", None)?;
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
fn wildcard_only_covers_declared_repos_and_exact_owner() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    harness.write(&format!("{BASE}{CONTEXT}{OWNER}"))?;
    let config = harness.load()?;
    for (context, forge, repo, bot, message) in [
        (
            "work",
            Forge::Github,
            "acme-corp/missing",
            None,
            "unknown repository",
        ),
        (
            "work",
            Forge::Github,
            "acme-corporation/api",
            None,
            "unknown repository",
        ),
        (
            "missing",
            Forge::Github,
            "acme-corp/api",
            None,
            "unknown context/forge",
        ),
        (
            "personal",
            Forge::Bitbucket,
            "acme-corp/api",
            None,
            "unknown context/forge",
        ),
        (
            "work",
            Forge::Github,
            "acme-corp/api",
            Some("wrong-bot"),
            "unknown bot identity",
        ),
        (
            "work",
            Forge::Github,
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
    harness.write(&format!("{BASE}{CONTEXT}\n[[rules]]\ncontext='work'\nforge='github'\nrepo='acme-corp/api'\n[rules.config]\nworkflows=[]\n[rules.config.caps]\nactive_agents=3"))?;
    let resolved = harness.resolve()?;
    assert_eq!(resolved.caps.active_agents, 3);
    assert!(resolved.workflows.is_empty());
    harness.write(&format!("{BASE}{CONTEXT}\n[[rules]]\ncontext='work'\nforge='github'\nrepo='acme-corp/api'\n[rules.config.caps]\nactive_agents=4"))?;
    harness.rejects("global hard cap")?;
    Ok(())
}

#[test]
fn valid_cli_and_default_home_directory() -> Result<(), Box<dyn Error>> {
    let harness = Harness::new()?;
    let output = harness.cli()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("valid"));
    let home = harness.0.join("home");
    let config = home.join(".config/agent-supervisor");
    std::fs::create_dir_all(config.join("prompts"))?;
    for path in ["sources.json", "workflows.toml", "prompts/start.md"] {
        std::fs::copy(harness.0.join(path), config.join(path))?;
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .arg("validate")
        .env("HOME", home)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn explain_reports_winning_fields_and_inherited_transitions() -> Result<(), Box<dyn Error>> {
    use serde_json::{Value, json};
    use std::process::Command;
    let harness = Harness::new()?;
    for rules in [[CONTEXT, OWNER, EXACT], [EXACT, CONTEXT, OWNER]] {
        harness.write(&format!("{BASE}{}", rules.concat()))?;
        let output = Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
            .args(["explain", "--json", "--config-dir"])
            .arg(&harness.0)
            .args([
                "--context",
                "work",
                "--repo",
                "acme-corp/api",
                "--bot",
                "work-bot",
                "--state-dir",
            ])
            .arg(harness.0.join("state"))
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: Value = serde_json::from_slice(&output.stdout)?;
        for (field, value, winner) in [
            ("caps.active_agents", json!(2), "work / Github / *"),
            ("caps.open_tasks", json!(6), "global.caps"),
            (
                "steps.ticket.start.priority",
                json!(100),
                "work / Github / acme-corp/api / work-bot",
            ),
            (
                "steps.ticket.start.on",
                json!(["issue_assigned"]),
                "work / Github / *",
            ),
            (
                "steps.ticket.start.skills",
                json!([]),
                "work / Github / acme-corp/api / work-bot",
            ),
            (
                "steps.ticket.start.action",
                json!("agent"),
                "global.workflow",
            ),
            (
                "steps.ticket.start.next.pr_opened",
                json!("human"),
                "work / Github / acme-corp/api / work-bot",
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
        let web = harness.load()?.resolve_with_origins(
            "work",
            Forge::Github,
            "acme-corp/web",
            Some("work-bot"),
        )?;
        assert_eq!(
            web.fields
                .get("steps.ticket.start.priority")
                .ok_or("web score")?
                .winner,
            "work / Github / acme-corp/*"
        );
        assert!(!harness.0.join("state").exists());
    }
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
[[rules]]
context = "work"
forge = "github"
repo = "acme-corp/api"
[rules.config.steps.ticket.start]
profile = "oss"
"#
    ))?;
    let config = harness.load()?;
    for (repo, name, model, origin) in [
        (
            "acme-corp/api",
            "oss",
            "gpt-oss-120b",
            "work / Github / acme-corp/api",
        ),
        ("acme-corp/web", "qwen", "qwen3-coder", "global.workflow"),
    ] {
        let resolved =
            config.resolve_with_origins("work", Forge::Github, repo, Some("work-bot"))?;
        let profile = resolved.profile("ticket", "start").ok_or("profile")?;
        assert_eq!(profile.name, name);
        assert_eq!(profile.origin, origin);
        assert_eq!(profile.definition.model, model);
        assert_eq!(profile.definition.provider_pool, "local");
        assert_eq!(
            profile.definition.harness,
            agent_supervisor::config::Harness::Claude
        );
        assert!(resolved.resolved.permissions.is_empty());
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-supervisor"))
        .args(["explain", "--json", "--config-dir"])
        .arg(&harness.0)
        .args([
            "--context",
            "work",
            "--repo",
            "acme-corp/api",
            "--state-dir",
        ])
        .arg(harness.0.join("state"))
        .output()?;
    assert!(output.status.success());
    let explained: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profile/value"),
        Some(&serde_json::json!("oss"))
    );
    assert_eq!(
        explained.pointer("/resolution/fields/steps.ticket.start.profile/winner"),
        Some(&serde_json::json!("work / Github / acme-corp/api"))
    );
    assert_eq!(
        explained.pointer("/resolution/resolved/profiles/oss/model"),
        Some(&serde_json::json!("gpt-oss-120b"))
    );
    Ok(())
}
