#[path = "new_starts/comments_and_caps.rs"]
mod comments_and_caps;
#[path = "new_starts/scheduling.rs"]
mod scheduling;

use serde_json::{Value, json};

use super::{
    dispatch_support::{
        REPO,
        harness::{dispatcher_with, run_pass_at},
        minute_ts,
        multi_agent::{MultiAgentCommands, MultiSession},
    },
    *,
};

fn four_issue_adapter(h: &Harness) -> Result<AdapterResult, Box<dyn std::error::Error>> {
    let mut adapter_value =
        serde_json::to_value(h.state.adapter(AdapterId::Github).ok_or("adapter")?)?;
    let template = adapter_value.pointer("/tickets/0").ok_or("ticket")?.clone();
    let tickets = adapter_value
        .pointer_mut("/tickets")
        .and_then(Value::as_array_mut)
        .ok_or("tickets")?;
    for number in 2..=4 {
        let mut ticket = template.clone();
        *ticket.get_mut("id").ok_or("id")? = json!(format!("work-item-{number}"));
        *ticket.get_mut("key").ok_or("key")? = json!(format!("{REPO}#{number}"));
        *ticket.get_mut("title").ok_or("title")? = json!(format!("Implement issue {number}"));
        tickets.push(ticket);
    }
    Ok(serde_json::from_value(adapter_value)?)
}

fn configure_multi_start_caps(h: &mut Harness, new_starts_per_pass: usize) -> TestResult {
    let config = fs::read_to_string(h.root.join("config.toml"))?;
    fs::write(
        h.root.join("config.toml"),
        format!(
            "{config}\n[caps]\nactive_agents = 4\nopen_tasks = 6\nactive_per_repo = 4\nnew_starts_per_pass = {new_starts_per_pass}\n"
        ),
    )?;
    h.policy.caps.active_agents = 4;
    h.policy.caps.open_tasks = 6;
    h.policy.caps.active_per_repo = 4;
    h.config()?.configure_policy(&mut h.policy)?;
    Ok(())
}
