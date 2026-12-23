use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    AdapterResult, CiConclusion, CiStatus, EventId, Forge, PullRequest, PullRequestKey,
    PullRequestState, RepositoryId, ReviewDecision, Ticket, Timestamp, Tracker,
};
use agent_supervisor_store::{
    claims::ClaimStore,
    store::{
        DecisionRecord, DecisionStatus, DecisionTransition, MachineState, StateStore, StoreError,
    },
};

use crate::{observations::Observations, webhook::DecisionRetryPolicy};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Source {
    pub reference: String,
    pub repository: Option<String>,
    pub url: Option<String>,
}

#[must_use]
pub fn pr_source(key: &PullRequestKey) -> Source {
    let repository = key.repository().to_string();
    let number = key.number();
    let url = match key.forge() {
        Forge::Github => format!("https://github.com/{repository}/pull/{number}"),
        Forge::Bitbucket => format!("https://bitbucket.org/{repository}/pull-requests/{number}"),
        Forge::Gitlab => format!("https://gitlab.com/{repository}/-/merge_requests/{number}"),
    };
    Source {
        reference: key.to_string(),
        repository: Some(repository),
        url: Some(url),
    }
}

fn url_segment(raw: &str) -> String {
    raw.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn ticket_source(ticket: &Ticket) -> Source {
    let key = ticket.key().as_str();
    let (repository, url) = match ticket.tracker() {
        Tracker::GithubIssues | Tracker::GitlabIssues => {
            key.rsplit_once('#').map_or((None, None), |(repo, number)| {
                if RepositoryId::parse(repo).is_err() || number.parse::<u64>().is_err() {
                    return (None, None);
                }
                let url = if ticket.tracker() == Tracker::GithubIssues {
                    format!("https://github.com/{repo}/issues/{number}")
                } else {
                    format!("https://gitlab.com/{repo}/-/issues/{number}")
                };
                (Some(repo.to_owned()), Some(url))
            })
        }
        Tracker::Linear => (
            None,
            Some(format!("https://linear.app/issue/{}", url_segment(key))),
        ),
    };
    Source {
        reference: format!("{}:{key}", ticket.tracker()),
        repository,
        url,
    }
}

#[must_use]
pub fn event_source(event: &EventId, state: &MachineState) -> Source {
    match event {
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => pr_source(pr),
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => state
            .adapters()
            .values()
            .flat_map(AdapterResult::tickets)
            .find(|ticket| ticket.tracker() == *tracker && ticket.id() == ticket_id)
            .map_or_else(
                || Source {
                    reference: format!("{tracker}:{ticket_id}"),
                    repository: None,
                    url: None,
                },
                ticket_source,
            ),
        EventId::Herdr { .. } => Source {
            reference: event.to_string(),
            repository: None,
            url: None,
        },
    }
}

#[must_use]
pub fn sources(decision: &DecisionRecord, state: &MachineState) -> Vec<Source> {
    decision
        .event_ids()
        .iter()
        .map(|event| event_source(event, state))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionRow {
    pub id: String,
    pub status: String,
    pub kind: String,
    pub reason: String,
    pub sources: Vec<Source>,
    pub updated_at: Timestamp,
    pub event_ids: Vec<EventId>,
    pub sent_count: usize,
    pub next_retry_at: Option<Timestamp>,
    pub retry_limit: u32,
    pub last_sent: Option<Timestamp>,
    pub summary: String,
    pub pending_blocker: Option<&'static str>,
    pub observation_only: bool,
}

/// Builds decision projection rows for inspection and observation recording.
///
/// # Errors
/// Returns an error if handled records, claim leases, or retry timestamps cannot be read.
pub fn decision_rows(
    state: &MachineState,
    store: &StateStore,
    now: &Timestamp,
    observations: &Observations,
) -> Result<Vec<DecisionRow>, String> {
    let claims = ClaimStore::new(store.paths().clone());
    let retry = observations
        .plan
        .as_ref()
        .and_then(|plan| plan.input.as_ref())
        .map_or_else(DecisionRetryPolicy::default, |input| {
            input.policy.webhook_retry
        });
    let mut rows = Vec::new();
    for decision in state.decisions().iter().chain(state.history()) {
        let mut status = decision.status().as_str().to_owned();
        if decision.status().is_active() {
            let handled = match store.read_handled_record(decision.id()) {
                Ok(record) => record.is_some(),
                Err(StoreError::InvalidJson { .. }) => true,
                Err(StoreError::InvalidCombination { .. }) => false,
                Err(error) => return Err(format!("cannot read handled record: {error}")),
            };
            if handled {
                "handled".clone_into(&mut status);
            } else if let Some(lease) = claims
                .read_lease(decision.id())
                .map_err(|_| "cannot read claim lease")?
            {
                if lease.is_expired_at(now) {
                    "expired"
                } else {
                    "claimed"
                }
                .clone_into(&mut status);
            }
        }
        let mut source = sources(decision, state);
        if source.iter().any(|source| source.url.is_none())
            && let Some(saved) = observations.sources.get(decision.id().as_str())
        {
            source.clone_from(saved);
        }
        let observation_only = !crate::run::is_personal(decision, state);
        let pending_blocker = if status == "pending" {
            if observation_only {
                Some("Work source · no wake-up")
            } else if crate::run::has_active_session(
                decision,
                state,
                &observations.active_issue_sessions,
            ) {
                Some("Active issue session")
            } else if !crate::run::may_dispatch(decision, state) {
                Some("Another decision is active")
            } else {
                None
            }
        } else {
            None
        };
        let next_retry_at = webhook_retry_at(decision, state, retry, &status)?;
        rows.push(DecisionRow {
            id: decision.id().to_string(),
            status,
            kind: decision.kind().to_string(),
            reason: decision
                .transitions()
                .last()
                .and_then(DecisionTransition::reason)
                .unwrap_or_else(|| decision.summary())
                .to_string(),
            sources: source,
            updated_at: decision.updated_at().clone(),
            event_ids: decision.event_ids().to_vec(),
            next_retry_at,
            retry_limit: retry.max_attempts.get(),
            sent_count: decision
                .transitions()
                .iter()
                .filter(|transition| transition.to() == DecisionStatus::Sent)
                .count(),
            last_sent: decision
                .transitions()
                .iter()
                .rev()
                .find(|transition| transition.to() == DecisionStatus::Sent)
                .map(|transition| transition.at().clone()),
            summary: decision.summary().to_string(),
            pending_blocker,
            observation_only,
        });
    }
    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(rows)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueRow {
    pub order: usize,
    pub source: Source,
    pub title: String,
    pub priority: u8,
    pub priority_reason: String,
    pub waiting_for: String,
}

#[must_use]
pub fn queue_rows(state: &MachineState, decisions: &[DecisionRow]) -> Vec<QueueRow> {
    let mut rows = Vec::new();
    for adapter in state.adapters().values() {
        for pr in adapter
            .pull_requests()
            .iter()
            .filter(|pr| pr.state() == PullRequestState::Open)
        {
            rows.push(pr_queue_row(pr));
        }
        for ticket in adapter.tickets().iter().filter(|ticket| {
            !matches!(
                ticket.state().as_str().to_ascii_lowercase().as_str(),
                "closed" | "done" | "canceled" | "cancelled" | "completed"
            )
        }) {
            let blocked = ticket.state().as_str().eq_ignore_ascii_case("blocked");
            rows.push(QueueRow {
                order: 0,
                source: ticket_source(ticket),
                title: ticket.title().to_string(),
                priority: if blocked { 4 } else { 5 },
                priority_reason: if blocked {
                    "Blocked ticket"
                } else {
                    "Open ticket; no actionable decision"
                }
                .to_owned(),
                waiting_for: if blocked {
                    "human: unblock ticket"
                } else {
                    "human: select next ticket"
                }
                .to_owned(),
            });
        }
    }
    for row in &mut rows {
        if let Some(decision) = decisions
            .iter()
            .filter(|decision| {
                !matches!(decision.status.as_str(), "handled" | "obsolete")
                    && decision.sources.contains(&row.source)
            })
            .min_by_key(|decision| decision_priority(&decision.kind).0)
        {
            let (priority, reason) = decision_priority(&decision.kind);
            row.priority = priority;
            row.priority_reason = format!("{reason}: {}", decision.reason);
            match decision.status.as_str() {
                "sent" => "agent: acknowledgement",
                "claimed" => "agent: completion",
                "expired" => "human: inspect expired claim; recovery requires trace checking",
                _ => "supervisor: next eligible grouped wake-up",
            }
            .clone_into(&mut row.waiting_for);
        }
    }
    rows.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.source.cmp(&b.source))
    });
    for (index, row) in rows.iter_mut().enumerate() {
        row.order = index + 1;
        if !row.source.reference.starts_with("github:")
            && !row.source.reference.starts_with("github_issues:")
        {
            "work observation only; no wake-up".clone_into(&mut row.waiting_for);
        }
        row.priority_reason
            .push_str(" (inspection order; wake-ups are grouped)");
    }
    rows
}

fn pr_queue_row(pr: &PullRequest) -> QueueRow {
    let mut latest_checks = BTreeMap::new();
    for check in pr.ci_runs() {
        let entry = latest_checks.entry(check.name().as_str()).or_insert(check);
        if (check.attempt(), check.updated_at()) > (entry.attempt(), entry.updated_at()) {
            *entry = check;
        }
    }
    let mut reviews = BTreeMap::new();
    for review in pr.reviews() {
        let entry = reviews.entry(review.author()).or_insert(review);
        if review.submitted_at() > entry.submitted_at() {
            *entry = review;
        }
    }
    let failing = latest_checks.values().any(|check| {
        matches!(
            check.conclusion(),
            Some(
                CiConclusion::Failure
                    | CiConclusion::TimedOut
                    | CiConclusion::ActionRequired
                    | CiConclusion::Cancelled
            )
        )
    });
    let running = latest_checks
        .values()
        .any(|check| check.status() != CiStatus::Completed);
    let changes = reviews
        .values()
        .any(|review| review.decision() == ReviewDecision::ChangesRequested);
    let approved = reviews
        .values()
        .any(|review| review.decision() == ReviewDecision::Approved);
    let (priority, reason, waiting) = if pr.is_draft() {
        (4, "Draft pull request", "human: finish draft")
    } else if failing || changes {
        (
            1,
            "Failing CI or requested changes need attention",
            "agent: resolve CI/review feedback",
        )
    } else if running {
        (4, "CI is still running", "system: CI completion")
    } else if approved {
        (2, "Approved pull request", "human: merge decision")
    } else {
        (4, "Open pull request awaiting review", "human: review")
    };
    QueueRow {
        order: 0,
        source: pr_source(&pr.key()),
        title: pr.title().to_string(),
        priority,
        priority_reason: reason.to_owned(),
        waiting_for: waiting.to_owned(),
    }
}

fn decision_priority(kind: &str) -> (u8, &'static str) {
    match kind {
        "ci_failure" | "review_changes_requested" | "pr_task" | "declared_blocked" => {
            (1, "Resolve an impediment")
        }
        "ci_passed" | "pr_approved" => (2, "Advance a ready pull request"),
        "pr_comment" | "ticket_comment" | "ticket_update" => (3, "Respond to new activity"),
        _ => (3, "Pending supervisor decision"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryRow {
    pub at: Timestamp,
    pub decision_id: String,
    pub event: &'static str,
}

/// Builds chronological decision history rows for inspection.
///
/// # Errors
/// Returns an error if handled records cannot be inspected.
pub fn history_rows(state: &MachineState, store: &StateStore) -> Result<Vec<HistoryRow>, String> {
    let mut rows = Vec::new();
    for decision in state.decisions().iter().chain(state.history()) {
        for transition in decision.transitions() {
            let event = match transition.to() {
                DecisionStatus::Sent => "sent",
                DecisionStatus::Claimed => "claimed",
                DecisionStatus::AwaitingHuman => "awaiting_human",
                DecisionStatus::Handled => "acknowledged",
                DecisionStatus::Pending | DecisionStatus::Obsolete => continue,
            };
            rows.push(HistoryRow {
                at: transition.at().clone(),
                decision_id: decision.id().to_string(),
                event,
            });
        }
        if decision.status().is_active() {
            match store.read_handled_record(decision.id()) {
                Ok(Some(handled)) => rows.push(HistoryRow {
                    at: handled.handled_at().clone(),
                    decision_id: decision.id().to_string(),
                    event: "acknowledged",
                }),
                Ok(None)
                | Err(StoreError::InvalidJson { .. } | StoreError::InvalidCombination { .. }) => {}
                Err(error) => return Err(format!("cannot read handled record: {error}")),
            }
        }
    }
    rows.sort_by(|a, b| {
        b.at.cmp(&a.at)
            .then_with(|| a.decision_id.cmp(&b.decision_id))
            .then_with(|| a.event.cmp(b.event))
    });
    Ok(rows)
}

fn webhook_retry_at(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: DecisionRetryPolicy,
    status: &str,
) -> Result<Option<Timestamp>, String> {
    if status != "sent"
        || state
            .planning()
            .executions
            .values()
            .any(|execution| execution.submitted && execution.decision_id == decision.id().as_str())
    {
        return Ok(None);
    }
    policy.retry_at(decision).map_err(|error| error.to_string())
}
