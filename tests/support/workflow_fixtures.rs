use std::{error::Error, fs, path::Path};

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
