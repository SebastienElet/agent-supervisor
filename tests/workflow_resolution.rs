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
