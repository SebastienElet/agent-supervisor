use std::collections::BTreeSet;

use agent_supervisor_domain::{EventId, NonEmptyText, RepositoryId, Timestamp};
use agent_supervisor_process::{herdr::HerdrId, route::Agent};
use agent_supervisor_runtime::{
    observations::Observations,
    projection::{DecisionRow, Source, event_source},
    run::{BlockedTrackerState, read_blocked_state},
};
use agent_supervisor_store::{
    claims::elapsed_seconds,
    store::{MachineState, RunMode, StateStore},
};

use super::{format::human_duration, pipeline_local, pipeline_webhooks};

#[derive(Default)]
pub(super) struct PipelineRow {
    pub title: String,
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

fn decision_title_and_age(
    row: &DecisionRow,
    blocked: Option<&BlockedTrackerState>,
) -> (String, Option<u64>) {
    if row.kind == "declared_blocked" {
        let duration = blocked.and_then(|state| {
            state
                .works()
                .values()
                .find(|work| {
                    work.declared_decision_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == row.id)
                })
                .and_then(|work| elapsed_seconds(&work.last_progress_at, state.updated_at()))
        });
        let title = duration.map_or_else(
            || "No progress · declared blocked".to_owned(),
            |seconds| {
                format!(
                    "No progress · declared blocked ({})",
                    human_duration(seconds)
                )
            },
        );
        (title, duration)
    } else {
        let title = row
            .event_ids
            .first()
            .map_or_else(|| row.kind.clone(), event_title);
        (title, None)
    }
}

fn pending_delivery(row: &DecisionRow, observations: &Observations) -> String {
    if let Some(reason) = row.pending_blocker {
        return reason.to_owned();
    }
    let pass = observations.passes.last().filter(|pass| {
        pass.eligible_decisions
            .iter()
            .any(|id| id.as_str() == row.id)
    });
    if let Some(pass) = pass {
        if let Some(reason) = &pass.deferred_by {
            return format!("Deferred · {reason}");
        }
        if pass.delivery_skipped {
            return "Dispatcher skipped wake-up".to_owned();
        }
        if pass.recommended_agent == Some(Agent::None) {
            return "No eligible agent".to_owned();
        }
    }
    "Awaiting eligibility".to_owned()
}

struct DecisionOrigin {
    origin: String,
    links: Vec<String>,
    terminal_id: Option<String>,
    work_id: Option<String>,
    repository: Option<String>,
    agent_label: Option<String>,
}

fn resolve_decision_origin(row: &DecisionRow, observations: &Observations) -> DecisionOrigin {
    let mut source_links = links(&row.sources);
    let mut terminal_id = None;
    let mut work_id = row.sources.first().map(|s| s.reference.clone());
    let mut repository = row.sources.iter().find_map(|s| s.repository.clone());
    let mut agent_label = None;
    let origin = if let Some(EventId::Herdr {
        terminal_id: id,
        state_change_seq,
        ..
    }) = row.event_ids.first()
    {
        terminal_id = Some(id.to_string());
        if let Some(agent) = observations.agents.iter().find(|a| a.terminal_id() == id) {
            agent_label = agent.agent().map(|name| name.as_str().to_owned());
            if let Some(issue_key) = agent.issue_key() {
                work_id = Some(issue_key.to_string());
                if repository.is_none() {
                    repository = super::timeline::repo_from_work_id(issue_key.as_str());
                }
            }
        }
        source_links.extend(agent_issue_link(id, *state_change_seq, observations));
        agent_origin(id, *state_change_seq, observations)
    } else {
        row.sources
            .iter()
            .map(source_label)
            .collect::<Vec<_>>()
            .join(" · ")
    };
    DecisionOrigin {
        origin,
        links: source_links,
        terminal_id,
        work_id,
        repository,
        agent_label,
    }
}

fn decision_row(
    row: &DecisionRow,
    mode: RunMode,
    observations: &Observations,
    blocked: Option<&BlockedTrackerState>,
) -> PipelineRow {
    let (title, age_secs) = decision_title_and_age(row, blocked);
    let resolved = resolve_decision_origin(row, observations);
    let receipt = pipeline_webhooks::decision_receipt(row, observations);
    let delivery = match (mode, row.status.as_str(), row.sent_count) {
        (RunMode::DryRun, _, 1..) => "Dry-run · simulated",
        (_, "pending", _) => row.pending_blocker.unwrap_or("Awaiting eligibility"),
        (_, "sent", _) => "Grok Bot · sent",
        (_, "awaiting_human", _) => "Retry limit reached · awaiting human input",
        (_, "claimed", _) => "Bot · claim acquired",
        (_, "handled", _) => "Bot · handled",
        (_, "expired", _) => "Claim expired · inspect",
        (_, "obsolete", _) => "Decision obsolete",
        _ => "Delivery unknown",
    };
    let delivery = if row.status == "pending" {
        pending_delivery(row, observations)
    } else if mode == RunMode::Live && row.status == "sent" {
        receipt.map_or_else(|| delivery.to_owned(), pipeline_webhooks::delivery_label)
    } else {
        delivery.to_owned()
    };
    let transition_reason = if row.reason == row.summary {
        String::new()
    } else {
        format!("\nReason        {}", row.reason)
    };
    let receipt_detail = receipt.map_or_else(String::new, pipeline_webhooks::receipt_detail);
    let detail = format!(
        "Decision      {} ({})\nEvaluation    {}{}\nRecorded sent {} / {}\nNext retry    {}\nLast sent     {}{receipt_detail}\nUpdated       {}\nEvents        {}",
        row.id,
        row.kind,
        row.summary,
        transition_reason,
        row.sent_count,
        row.retry_limit,
        row.next_retry_at.as_ref().map_or("None", Timestamp::as_str),
        row.last_sent.as_ref().map_or("—", Timestamp::as_str),
        row.updated_at,
        row.event_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" · ")
    );
    let badge_hint = age_secs
        .map(human_duration)
        .or_else(|| delivery.starts_with("Deferred").then(|| "DEFER".to_owned()));
    PipelineRow {
        title,
        origin: resolved.origin,
        status: if row.observation_only && row.status == "pending" {
            "OBSERVED".to_owned()
        } else {
            row.status.to_uppercase()
        },
        delivery,
        detail,
        links: resolved.links,
        decision_id: Some(row.id.clone()),
        terminal_id: resolved.terminal_id,
        work_id: resolved.work_id,
        repository: resolved.repository,
        age_secs,
        agent_label: resolved.agent_label,
        badge_hint,
        observation: row.observation_only && row.status == "pending",
        ..PipelineRow::default()
    }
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
) -> Vec<PipelineRow> {
    let blocked = read_blocked_state(store.paths());
    let mut result = pipeline_local::tracked_agents(&blocked, observations, decisions);
    result.extend(pipeline_local::cleanup_rows(state));
    result.extend(super::incidents::rows(state));
    if let Some(row) = observations
        .last_self_update
        .as_ref()
        .and_then(super::self_update::pipeline_row)
    {
        result.push(row);
    }
    result.extend(super::overlaps::rows(observations));
    result.extend(super::loops::rows(observations));
    for row in decisions {
        result.push(decision_row(
            row,
            store.mode(),
            observations,
            blocked.as_ref().ok().and_then(Option::as_ref),
        ));
    }
    let linked: BTreeSet<_> = decisions.iter().flat_map(|row| &row.event_ids).collect();
    append_pass_rows(&mut result, state, store.mode(), observations, &linked);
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
        "PENDING" | "SENT" | "CLAIMED" | "EXPIRED" | "OVERLAP" | "WARNING" => 3,
        "DEFERRED" | "ADVISORY" => 4,
        _ => 5,
    }
}

fn append_pass_rows(
    result: &mut Vec<PipelineRow>,
    state: Option<&MachineState>,
    mode: RunMode,
    observations: &Observations,
    linked: &BTreeSet<&EventId>,
) {
    for pass in observations.passes.iter().rev() {
        if pass.counters.is_some_and(|counters| counters.wakeups > 0)
            || !pass.deliveries().is_empty()
        {
            result.extend(pipeline_webhooks::webhook_rows(pass, mode));
        }
        if !pass.errors.is_empty() || pass.deferred_by.is_some() {
            let description = pass
                .deferred_by
                .as_deref()
                .unwrap_or("Pass reported errors");
            result.push(PipelineRow {
                title: if pass.failed_wakeup {
                    "Wake-up / recovery failure"
                } else {
                    "Supervisor pass"
                }
                .to_owned(),
                origin: pass.at.to_string(),
                status: if pass.errors.is_empty() {
                    "DEFERRED"
                } else {
                    "ERROR"
                }
                .to_owned(),
                delivery: pass.webhook_rejected_status.map_or_else(
                    || {
                        if pass.failed_wakeup {
                            "Delivery uncertain".to_owned()
                        } else {
                            "Pass-level information".to_owned()
                        }
                    },
                    |status| format!("Grok Bot · HTTP {status}"),
                ),
                detail: format!(
                    "Outcome       {}\nReason        {description}\nErrors        {}",
                    pass.outcome,
                    pass.errors.join(", ")
                ),
                badge_hint: Some(
                    if pass.errors.is_empty() {
                        "DEFER"
                    } else {
                        "ERR"
                    }
                    .to_owned(),
                ),
                webhook: pass.failed_wakeup,
                ..PipelineRow::default()
            });
        }
        for event in pass.events.iter().filter(|event| !linked.contains(event)) {
            let source = state.map(|state| event_source(event, state));
            let reason = pass.event_reasons.get(event).map_or(
                "No retained decision references this event; reason not recorded",
                String::as_str,
            );
            result.push(PipelineRow {
                title: event_title(event),
                origin: source
                    .as_ref()
                    .map_or_else(|| event.to_string(), source_label),
                status: "OBSERVED".to_owned(),
                delivery: "No linked decision".to_owned(),
                detail: format!(
                    "Detected      {}\nEvent         {event}\nEvaluation    {reason}",
                    pass.at
                ),
                links: source
                    .as_ref()
                    .and_then(|source| source.url.clone())
                    .into_iter()
                    .collect(),
                work_id: source.as_ref().map(|s| s.reference.clone()),
                repository: source.and_then(|s| s.repository),
                observation: true,
                ..PipelineRow::default()
            });
        }
    }
}
