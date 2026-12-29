use std::error::Error;

use agent_supervisor_domain::{
    AdapterResult, Comment, ExternalId, NonEmptyText, Ticket, TicketInput, TicketKey, TicketState,
    Tracker,
};

use crate::runtime_support::{
    adapter::linear_adapter,
    codexbar::{StubCodexbar, ok_output},
    ts,
};

mod closed_ticket;
mod config_policy;
mod config_policy_fixtures;
mod herdr_policy;
mod merged_pr_dependency;
mod multi_source;
mod operator_controls;
mod queueing;
mod ready_cleanup;
mod surviving_shell;

fn codex_with_cursor_extra_window() -> StubCodexbar {
    StubCodexbar::codex_eligible_with_cursor_usage(Ok(ok_output(
        r#"[{"provider":"cursor","usage":{"extraRateWindows":[{"id":"cursor-grok-bot","window":{"usedPercent":10}}]}}]"#,
    )))
}

fn linear_run_result(at: &str, tickets: Vec<Ticket>) -> Result<AdapterResult, Box<dyn Error>> {
    linear_adapter(&ts(at)?, tickets)
}

fn linear_ticket(
    id: &str,
    key: &str,
    title: &str,
    state: &str,
    updated_at: &str,
    assignees: Vec<String>,
    comments: Vec<Comment>,
) -> Result<Ticket, Box<dyn Error>> {
    Ok(Ticket::new(TicketInput {
        scheduling: agent_supervisor_planning::SchedulingMetadata {
            author: Some("acme-user".into()),
            assignees,
            complete: true,
            ..Default::default()
        },
        has_open_pull_request: false,
        tracker: Tracker::Linear,
        id: ExternalId::parse(id)?,
        key: TicketKey::parse(key)?,
        title: NonEmptyText::parse(title)?,
        state: TicketState::parse(state)?,
        updated_at: ts(updated_at)?,
        coordinator: None,
        comments,
    })?)
}
