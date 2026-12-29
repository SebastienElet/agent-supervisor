use std::{error::Error, fs, path::Path};

use serde_json::{Value, json};

pub(crate) const BASE_WORKFLOW_TOML: &str = r#"
version = 1
skills = ["implement", "review"]
prohibited = ["merge"]

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 1
new_starts_per_pass = 1

[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
when = ["assigned"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo", "ticket.id"]
required_variables = ["repo"]
next = { pr_opened = "wait_ci", blocked = "human" }

[workflows.ticket.steps.wait_ci]
on = ["pr_opened"]
priority = 80
action = "wait"
next = { ci_failed = "start", blocked = "human" }
max_visits = 3

[workflows.ticket.steps.human]
on = ["blocked"]
priority = 0
action = "human"

[contexts.work]
bots = ["work-bot"]

[contexts.work.repositories."acme-corp/api"]
forge = "github"

[contexts.work.repositories."acme-corp/web"]
forge = "github"

[contexts.work.repositories."acme-corp/bb-api"]
forge = "bitbucket"

[contexts.personal]
bots = ["work-bot"]

[contexts.personal.repositories."personal-org/tool"]
forge = "github"
"#;

pub(crate) const CONTEXT_OVERRIDE_TOML: &str = r#"
[contexts.work.caps]
active_agents = 2
[contexts.work.steps.ticket.start]
on = ["issue_assigned"]
when = ["ready", "available"]
priority = 70
skills = ["review", "implement"]
"#;

pub(crate) const OWNER_OVERRIDE_TOML: &str = r#"
[contexts.work.owners."acme-corp".steps.ticket.start]
priority = 90
skills = ["review"]
"#;

pub(crate) const EXACT_BOT_OVERRIDE_TOML: &str = r#"
[contexts.work.repositories."acme-corp/api".bots."work-bot"]
permissions = ["publish", "approve"]
[contexts.work.repositories."acme-corp/api".bots."work-bot".steps.ticket.start]
priority = 100
prompt = "prompts/api.md"
when = []
skills = []
next = { pr_opened = "human" }
"#;

pub(crate) fn write_base_workflow_dir(root: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(root.join("prompts"))?;
    fs::write(root.join("config.toml"), BASE_WORKFLOW_TOML)?;
    fs::write(
        root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(root.join("prompts/api.md"), "Review {{repo}}.")?;
    Ok(())
}

pub(crate) fn expected_override_fields() -> Vec<(&'static str, Value, &'static str)> {
    vec![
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
    ]
}

pub(crate) fn single_profile_override_toml() -> String {
    let base = BASE_WORKFLOW_TOML.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofile = \"qwen\"",
    );
    format!(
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
    )
}

pub(crate) fn ordered_profile_list_toml(extra_repo_override: &str) -> String {
    let base = BASE_WORKFLOW_TOML.replace(
        "[workflows.ticket.steps.start]",
        "[workflows.ticket.steps.start]\nprofiles = [\"agy\", \"codex\"]",
    );
    format!(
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
{extra_repo_override}"#
    )
}

pub(crate) fn write_minimal_ticket_config(
    config_dir: &Path,
    extra_toml: &str,
    repo_policy: &str,
    user: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(config_dir.join("prompts"))?;
    fs::write(config_dir.join("prompts/start.md"), "Work on {{repo}}.")?;
    let user_line = user.map_or_else(String::new, |u| format!("user = \"{u}\"\n"));
    fs::write(
        config_dir.join("config.toml"),
        format!(
            r#"version = 1
skills = ["implement"]
prohibited = ["merge"]
{extra_toml}
[defaults]
workflows = ["ticket"]

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
prompt = "prompts/start.md"
skills = ["implement"]
variables = ["repo"]

[contexts.work]
bots = ["work-bot"]

[contexts.work.repositories."acme/service"]
forge = "github"
policy = "{repo_policy}"
{user_line}"#
        ),
    )?;
    Ok(())
}
