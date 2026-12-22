use std::collections::BTreeSet;

use crate::{
    herdr::AgentStatus,
    run::{BlockedTrackerState, RunError, WorkKey, read_blocked_state},
    state::EventId,
    store::{MachineState, RunMode, StateStore},
};

use super::{
    observations::Observations,
    projection::{DecisionRow, Source, event_source},
};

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
    pub observation: bool,
    pub webhook: bool,
}

fn human_duration(seconds: u64) -> String {
    let hours = seconds.div_euclid(3600);
    let minutes = seconds.rem_euclid(3600).div_euclid(60);
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else {
        format!("{minutes}m")
    }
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

fn decision_title(row: &DecisionRow, blocked: Option<&BlockedTrackerState>) -> String {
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
                .and_then(|work| {
                    crate::claims::elapsed_seconds(&work.last_progress_at, state.updated_at())
                })
        });
        duration.map_or_else(
            || "No progress · declared blocked".to_owned(),
            |seconds| {
                format!(
                    "No progress · declared blocked ({})",
                    human_duration(seconds)
                )
            },
        )
    } else {
        row.event_ids
            .first()
            .map_or_else(|| row.kind.clone(), event_title)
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
        if pass.recommended_agent == Some(crate::route::Agent::None) {
            return "No eligible agent".to_owned();
        }
    }
    "Awaiting eligibility".to_owned()
}

fn decision_row(
    row: &DecisionRow,
    mode: RunMode,
    observations: &Observations,
    blocked: Option<&BlockedTrackerState>,
) -> PipelineRow {
    let title = decision_title(row, blocked);
    let mut source_links = links(&row.sources);
    let origin = if let Some(EventId::Herdr {
        terminal_id,
        state_change_seq,
        ..
    }) = row.event_ids.first()
    {
        source_links.extend(agent_issue_link(
            terminal_id,
            *state_change_seq,
            observations,
        ));
        agent_origin(terminal_id, *state_change_seq, observations)
    } else {
        row.sources
            .iter()
            .map(source_label)
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let receipt = observations
        .passes
        .iter()
        .rev()
        .find(|pass| {
            row.last_sent.as_ref() == Some(&pass.at)
                && pass.sent_decisions.iter().any(|id| id.as_str() == row.id)
        })
        .and_then(|pass| pass.webhook_delivery.as_ref());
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
        receipt.map_or_else(
            || delivery.to_owned(),
            |receipt| format!("Grok Bot · HTTP {}", receipt.status_code),
        )
    } else {
        delivery.to_owned()
    };
    let transition_reason = if row.reason == row.summary {
        String::new()
    } else {
        format!("\nReason        {}", row.reason)
    };
    let receipt_detail = receipt.map_or_else(String::new, |receipt| {
        format!(
            "\nHTTP status   {}\nDelivery ID   {}",
            receipt.status_code, receipt.delivery_id
        )
    });
    let detail = format!(
        "Decision      {} ({})\nEvaluation    {}{}\nRecorded sent {} / {}\nNext retry    {}\nLast sent     {}{receipt_detail}\nUpdated       {}\nEvents        {}",
        row.id,
        row.kind,
        row.summary,
        transition_reason,
        row.sent_count,
        row.retry_limit,
        row.next_retry_at
            .as_ref()
            .map_or("None", crate::state::Timestamp::as_str),
        row.last_sent
            .as_ref()
            .map_or("—", crate::state::Timestamp::as_str),
        row.updated_at,
        row.event_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" · ")
    );
    PipelineRow {
        title,
        origin,
        status: if row.observation_only && row.status == "pending" {
            "OBSERVED".to_owned()
        } else {
            row.status.to_uppercase()
        },
        delivery,
        detail,
        links: source_links,
        decision_id: Some(row.id.clone()),
        candidate_id: None,
        terminal_id: None,
        observation: row.observation_only && row.status == "pending",
        webhook: false,
    }
}

fn agent_origin(id: &crate::herdr::HerdrId, seq: u64, observations: &Observations) -> String {
    observations
        .agents
        .iter()
        .find(|agent| agent.terminal_id() == id && agent.state_change_seq() == seq)
        .map_or_else(
            || format!("Herdr · terminal {id}"),
            |agent| {
                let name = agent
                    .agent()
                    .map_or("agent", crate::state::NonEmptyText::as_str);
                let work = agent.issue_key().map_or_else(
                    || format!("workspace {} · terminal {id}", agent.workspace_id()),
                    ToString::to_string,
                );
                format!("Herdr · {name} · {work}")
            },
        )
}

fn agent_issue_link(
    id: &crate::herdr::HerdrId,
    seq: u64,
    observations: &Observations,
) -> Option<String> {
    let key = observations
        .agents
        .iter()
        .find(|agent| agent.terminal_id() == id && agent.state_change_seq() == seq)?
        .issue_key()?;
    let (repo, number) = key.as_str().rsplit_once('#')?;
    crate::state::RepositoryId::parse(repo).ok()?;
    let number = number.parse::<u64>().ok()?;
    Some(format!("https://github.com/{repo}/issues/{number}"))
}

fn tracked_agents(
    state: &Result<Option<BlockedTrackerState>, RunError>,
    observations: &Observations,
    decisions: &[DecisionRow],
) -> Vec<PipelineRow> {
    let mut result = Vec::new();
    match state {
        Ok(Some(blocked)) => {
            for (key, tracked) in blocked.works() {
                let WorkKey::HerdrAgent(id) = key else {
                    continue;
                };
                let Some(progress) = &tracked.progress.herdr else {
                    continue;
                };
                if tracked
                    .declared_decision_id
                    .as_ref()
                    .is_some_and(|id| decisions.iter().any(|row| row.id == id.as_str()))
                {
                    continue;
                }
                let is_blocked = progress.status == AgentStatus::Blocked;
                let threshold = observations
                    .blocked_threshold_secs
                    .map_or_else(|| "Unknown (not recorded)".to_owned(), human_duration);
                result.push(PipelineRow {
                    title: if is_blocked { crate::claims::elapsed_seconds(&tracked.last_progress_at, blocked.updated_at()).map_or_else(|| "Agent · blocked".to_owned(), |seconds| format!("Agent · blocked ({})", human_duration(seconds))) } else { format!("Agent · {}", progress.status) }, origin: agent_origin(id, progress.state_change_seq, observations), status: if is_blocked { "WATCHING" } else { "OBSERVED" }.to_owned(), delivery: "No recorded decision".to_owned(),
                    detail: format!("Herdr terminal {id}\nHerdr status  {}\nLast progress {}\nObserved at   {}\nThreshold     {threshold}\nEvaluation    No retained decision for this tracked agent", progress.status, tracked.last_progress_at, blocked.updated_at()),
                    links: agent_issue_link(id, progress.state_change_seq, observations).into_iter().collect(), decision_id: None, candidate_id: None, terminal_id: Some(id.to_string()), observation: !is_blocked, webhook: false,
                });
            }
        }
        Ok(None) => {}
        Err(_) => result.push(PipelineRow {
            title: "Blocked tracking unavailable".to_owned(),
            origin: "Supervisor · blocked.json".to_owned(),
            status: "ERROR".to_owned(),
            delivery: "Unknown".to_owned(),
            detail: "Cannot read blocked tracking state (I/O, schema or mode mismatch)".to_owned(),
            links: Vec::new(),
            decision_id: None,
            candidate_id: None,
            terminal_id: None,
            observation: false,
            webhook: false,
        }),
    }
    result
}

fn cleanup_rows(state: Option<&MachineState>) -> impl Iterator<Item = PipelineRow> {
    state
        .into_iter()
        .flat_map(MachineState::cleanups)
        .filter_map(|record| {
            let event = record.events.last()?;
            let source = super::projection::pr_source(&crate::state::PullRequestKey::new(
                crate::state::Forge::Github,
                record.repository.clone(),
                record.number,
            ));
            Some(PipelineRow {
                title: format!("Worktree cleanup · {}", event.outcome),
                origin: source.reference,
                status: "CLEANUP".to_owned(),
                delivery: "Local action".to_owned(),
                detail: format!(
                    "Latest outcome {}\nOccurred at   {}\nHistory       {}",
                    event.outcome,
                    event.at,
                    record
                        .events
                        .iter()
                        .map(|event| format!("{} {}", event.at, event.outcome))
                        .collect::<Vec<_>>()
                        .join("\n              ")
                ),
                links: source.url.into_iter().collect(),
                decision_id: None,
                candidate_id: None,
                terminal_id: None,
                observation: false,
                webhook: false,
            })
        })
}

pub(super) fn rows(
    state: Option<&MachineState>,
    store: &StateStore,
    observations: &Observations,
    decisions: &[DecisionRow],
) -> Vec<PipelineRow> {
    let blocked = read_blocked_state(store.paths());
    let mut result = tracked_agents(&blocked, observations, decisions);
    result.extend(cleanup_rows(state));
    result.extend(super::incidents::rows(state));
    for row in decisions {
        result.push(decision_row(
            row,
            store.mode(),
            observations,
            blocked.as_ref().ok().and_then(Option::as_ref),
        ));
    }
    let linked: BTreeSet<_> = decisions.iter().flat_map(|row| &row.event_ids).collect();
    for pass in observations.passes.iter().rev() {
        if pass.counters.is_some_and(|counters| counters.wakeups > 0) {
            result.push(webhook_row(pass, store.mode()));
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
                links: Vec::new(),
                decision_id: None,
                candidate_id: None,
                terminal_id: None,
                observation: false,
                webhook: pass.failed_wakeup,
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
                links: source.and_then(|source| source.url).into_iter().collect(),
                decision_id: None,
                candidate_id: None,
                terminal_id: None,
                observation: true,
                webhook: false,
            });
        }
    }
    result.sort_by_key(|row| match row.status.as_str() {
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
    });
    result
}

fn webhook_row(pass: &super::observations::PassObservation, mode: RunMode) -> PipelineRow {
    let decisions = if pass.sent_decisions.is_empty() {
        "Unavailable in older observations".to_owned()
    } else {
        pass.sent_decisions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let receipt = pass.webhook_delivery.as_ref().map_or_else(
        || "HTTP status   Not recorded".to_owned(),
        |receipt| {
            format!(
                "HTTP status   {}\nDelivery ID   {}",
                receipt.status_code, receipt.delivery_id
            )
        },
    );
    PipelineRow {
        title: "Grouped wake-up".to_owned(),
        origin: format!("Supervisor · {}", pass.at),
        status: "SENT".to_owned(),
        delivery: if mode == RunMode::DryRun {
            "Dry-run · simulated".to_owned()
        } else if let Some(receipt) = &pass.webhook_delivery {
            format!("Grok Bot · HTTP {}", receipt.status_code)
        } else {
            "Grok Bot · sent".to_owned()
        },
        detail: format!(
            "Pass          {}\nAgent         {}\nDecisions     {decisions}\n{receipt}\nOutcome       {}",
            pass.at,
            pass.recommended_agent
                .map_or("Unknown", crate::route::Agent::as_str),
            pass.outcome
        ),
        links: Vec::new(),
        decision_id: None,
        candidate_id: None,
        terminal_id: None,
        observation: false,
        webhook: true,
    }
}
