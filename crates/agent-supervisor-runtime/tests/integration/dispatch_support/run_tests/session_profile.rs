#[path = "session_profile/incompatibility.rs"]
mod incompatibility;
#[path = "session_profile/pre_submit.rs"]
mod pre_submit;

use serde_json::{Value, json};

use super::{
    dispatch_support::{
        REPO, SHA, WORK,
        harness::{dispatcher_with, run_pass_at},
        minute_ts,
        multi_agent::MultiAgentCommands,
    },
    *,
};

fn write_profiled_ci_and_ticket_config(
    h: &mut Harness,
    model: &str,
    exclude_ci_check_keys: bool,
) -> TestResult {
    fs::write(
        h.root.join("prompts/start.md"),
        "Implement {{ticket.id}} in {{repo}}.",
    )?;
    fs::write(h.root.join("prompts/fix_ci.md"), "Fix CI for {{repo}}.")?;
    let exclude_line = if exclude_ci_check_keys {
        "exclude_ci_check_keys = [\"advisory\"]\n"
    } else {
        ""
    };
    let config = format!(
        r#"version = 1
skills = ["implement", "tdd"]

[caps]
active_agents = 3
open_tasks = 6
active_per_repo = 3
new_starts_per_pass = 1

[profiles.worker]
harness = "codex"
model = {model:?}
provider_pool = "codex"

[workflows.ticket.steps.start]
on = ["ticket_ready"]
priority = 60
action = "agent"
profile = "worker"
prompt = "prompts/start.md"
variables = ["repo", "ticket.id", "ticket.title", "ticket.description"]

[workflows.ticket.steps.fix_ci]
on = ["ci_failed"]
priority = 90
action = "agent"
profile = "worker"
prompt = "prompts/fix_ci.md"
variables = ["repo", "pr.title", "pr.description", "pr.head"]

[contexts.work.repositories."acme-corp/service"]
forge = "github"
bot = "work-bot"
user = "work-bot"
checkout = "/tmp/acme-corp/service"
policy = "assigned"
{exclude_line}workflows = ["ticket"]
"#
    );
    fs::write(h.root.join("config.toml"), config)?;
    h.config()?.configure_policy(&mut h.policy)?;
    h.policy.caps.active_agents = 3;
    h.policy.caps.active_per_repo = 3;
    h.policy.caps.new_starts_per_pass = 1;
    for rule in h.policy.repositories.values_mut() {
        rule.active_cap = Some(3);
    }
    Ok(())
}

fn adapter_with_pr_and_second_ticket(
    base: &AdapterResult,
    ci_status: &str,
    ci_conclusion: Option<&str>,
    include_second_ticket: bool,
) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut value = serde_json::to_value(base)?;
    if include_second_ticket {
        let mut second = value.pointer("/tickets/0").ok_or("ticket 0")?.clone();
        *second.get_mut("id").ok_or("id")? = json!("work-item-2");
        *second.get_mut("key").ok_or("key")? = json!(format!("{REPO}#2"));
        *second.get_mut("title").ok_or("title")? = json!("Lower priority ticket");
        *second.get_mut("has_open_pull_request").ok_or("pr flag")? = json!(false);
        if let Some(scheduling) = second.get_mut("scheduling").and_then(Value::as_object_mut) {
            scheduling.insert("linked_pull_requests".to_owned(), json!([]));
        }
        value
            .pointer_mut("/tickets")
            .and_then(Value::as_array_mut)
            .ok_or("tickets")?
            .push(second);
    }
    let first = value.pointer_mut("/tickets/0").ok_or("ticket 0")?;
    *first.get_mut("has_open_pull_request").ok_or("pr flag")? = json!(true);
    if let Some(scheduling) = first.get_mut("scheduling").and_then(Value::as_object_mut) {
        scheduling.insert(
            "linked_pull_requests".to_owned(),
            json!([format!("github:{REPO}#7")]),
        );
    }
    let run = value
        .pointer_mut("/pull_requests/0/ci_runs/0")
        .ok_or("ci run")?;
    *run.get_mut("status").ok_or("status")? = json!(ci_status);
    *run.get_mut("conclusion").ok_or("conclusion")? =
        ci_conclusion.map_or(Value::Null, |c| json!(c));
    Ok(serde_json::from_value(value)?)
}
