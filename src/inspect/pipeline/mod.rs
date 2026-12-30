mod decisions;
mod passes;

use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, Timestamp};
use agent_supervisor_process::herdr::HerdrId;
use agent_supervisor_runtime::{
    observations::Observations,
    projection::{DecisionRow, Source},
    run::read_blocked_state,
};
use agent_supervisor_store::store::{MachineState, StateStore};

use super::pipeline_local;
use decisions::decision_row;
use passes::append_pass_rows;
pub(in crate::inspect) use passes::summarize_error_counts;

#[derive(Default)]
pub(super) struct PipelineRow {
    pub title: String,
    pub short_title: Option<String>,
    pub origin: String,
    pub status: String,
    pub delivery: String,
    pub detail: String,
    pub links: Vec<String>,
    pub decision_id: Option<String>,
    pub candidate_id: Option<String>,
    pub terminal_id: Option<String>,
    pub work_id: Option<String>,
    pub repository: Option<String>,
    pub age_secs: Option<u64>,
    pub priority_label: Option<String>,
    pub agent_label: Option<String>,
    pub badge_hint: Option<String>,
    pub timestamp: Option<String>,
    pub historical_pass: bool,
    pub observation: bool,
    pub webhook: bool,
}

fn event_title(event: &EventId) -> String {
    match event {
        EventId::PullRequestHead { pr, .. } => format!("PR #{} · Head changed", pr.number()),
        EventId::CiRun { pr, conclusion, .. } => format!("PR #{} · CI {conclusion}", pr.number()),
        EventId::Review { pr, decision, .. } => format!("PR #{} · Review {decision}", pr.number()),
        EventId::Comment { pr, .. } => format!("PR #{} · Comment", pr.number()),
        EventId::Task { pr, state, .. } => format!("PR #{} · Task {state}", pr.number()),
        EventId::Ticket { state, .. } => format!("Ticket · {state}"),
        EventId::TicketComment { .. } => "Ticket · Comment".to_owned(),
        EventId::Herdr { status, .. } => format!("Agent · {status}"),
    }
}

fn source_label(source: &Source) -> String {
    source.reference.clone()
}

fn links(sources: &[Source]) -> Vec<String> {
    sources
        .iter()
        .filter_map(|source| source.url.clone())
        .collect()
}

pub(super) fn agent_origin(id: &HerdrId, seq: u64, observations: &Observations) -> String {
    observations
        .agents
        .iter()
        .find(|agent| agent.terminal_id() == id && agent.state_change_seq() == seq)
        .map_or_else(
            || format!("Herdr · terminal {id}"),
            |agent| {
                let name = agent.agent().map_or("agent", NonEmptyText::as_str);
                let work = agent.issue_key().map_or_else(
                    || format!("workspace {} · terminal {id}", agent.workspace_id()),
                    ToString::to_string,
                );
                format!("Herdr · {name} · {work}")
            },
        )
}

pub(super) fn agent_issue_link(
    id: &HerdrId,
    seq: u64,
    observations: &Observations,
) -> Option<String> {
    let key = observations
        .agents
        .iter()
        .find(|agent| agent.terminal_id() == id && agent.state_change_seq() == seq)?
        .issue_key()?;
    let (repo, number) = key.as_str().rsplit_once('#')?;
    RepositoryId::parse(repo).ok()?;
    let number = number.parse::<u64>().ok()?;
    Some(format!("https://github.com/{repo}/issues/{number}"))
}

pub(super) fn rows(
    state: Option<&MachineState>,
    store: &StateStore,
    observations: &Observations,
    decisions: &[DecisionRow],
    now: &Timestamp,
) -> Vec<PipelineRow> {
    let blocked = read_blocked_state(store.paths());
    let mut result = pipeline_local::tracked_agents(&blocked, observations, decisions);
    result.extend(pipeline_local::cleanup_rows(state));
    if let Some(row) = observations
        .last_self_update
        .as_ref()
        .and_then(super::self_update::pipeline_row)
    {
        result.push(row);
    }
    for row in decisions {
        result.push(decision_row(
            row,
            store.mode(),
            observations,
            blocked.as_ref().ok().and_then(Option::as_ref),
        ));
    }
    let linked: BTreeSet<_> = decisions.iter().flat_map(|row| &row.event_ids).collect();
    append_pass_rows(&mut result, state, store.mode(), observations, &linked, now);
    result.sort_by_key(row_sort_rank);
    result
}

fn row_sort_rank(row: &PipelineRow) -> u8 {
    match row.status.as_str() {
        "PENDING" | "SENT" | "CLAIMED" | "EXPIRED"
            if row.title.starts_with("No progress · declared blocked") =>
        {
            0
        }
        "WATCHING" => 1,
        "ERROR" => 2,
        "PENDING" | "SENT" | "CLAIMED" | "EXPIRED" => 3,
        "DEFERRED" => 4,
        _ => 5,
    }
}
