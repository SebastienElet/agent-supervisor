mod sources;
use sources::ticket_source;
pub use sources::{Source, event_source, pr_source, sources};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    CiConclusion, CiStatus, EventId, Forge, PullRequest, PullRequestState, RepositoryId,
    ReviewDecision, Timestamp,
};
use agent_supervisor_planning::RepositoryPolicy;
use agent_supervisor_store::{
    claims::ClaimStore,
    planning::ReservationDelivery,
    store::{
        DecisionRecord, DecisionStatus, DecisionTransition, MachineState, StateStore, StoreError,
    },
};

use crate::{observations::Observations, plan::PlanPolicy, webhook::DecisionRetryPolicy};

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
    let default_policy = PlanPolicy::default();
    let policy = observations
        .plan
        .as_ref()
        .and_then(|plan| plan.input.as_ref())
        .map_or(&default_policy, |input| &input.policy);
    let retry = policy.webhook_retry;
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
        let state_dispatchable = crate::run::is_personal(decision, state, policy);
        let observation_only = !decision_dispatchable(
            decision,
            state,
            &source,
            observations,
            policy,
            state_dispatchable,
        );
        let pending_blocker = (status == "pending")
            .then(|| {
                pending_blocker(
                    decision,
                    state,
                    observations,
                    now,
                    observation_only,
                    policy,
                    state_dispatchable,
                )
            })
            .flatten();
        let next_retry_at = webhook_retry_at(decision, state, retry, &status, now)?;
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
                "awaiting_human" => "human: inspect reason and relaunch or acknowledge",
                "pending" if decision.observation_only => "observation only; no wake-up",
                "pending" if decision.next_retry_at.is_some() => {
                    "human: inspect uncertain delivery before relaunch or wait for retry"
                }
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

fn decision_dispatchable(
    decision: &DecisionRecord,
    state: &MachineState,
    resolved_sources: &[Source],
    observations: &Observations,
    policy: &PlanPolicy,
    state_dispatchable: bool,
) -> bool {
    if decision.event_ids().is_empty() {
        return false;
    }
    for event in decision.event_ids() {
        if let EventId::Herdr { terminal_id, .. } = event
            && let Some(agent) = observations
                .agents
                .iter()
                .find(|agent| agent.terminal_id() == terminal_id)
            && let Some(repo) =
                crate::run::resolve_agent_repository(agent, None, &state.planning().executions)
                    .or_else(|| {
                        agent
                            .issue_key()
                            .and_then(|key| policy.linear_target(key.as_str()).cloned())
                    })
            && !repo_allows_dispatch(&repo, None, policy)
        {
            return false;
        }
    }
    if state_dispatchable {
        return true;
    }
    let only_tickets = decision.event_ids().iter().all(|event| {
        matches!(
            event,
            EventId::Ticket { .. } | EventId::TicketComment { .. }
        )
    });
    only_tickets
        && !resolved_sources.is_empty()
        && resolved_sources
            .iter()
            .all(|src| source_allows_dispatch(src, policy))
}

fn source_allows_dispatch(source: &Source, policy: &PlanPolicy) -> bool {
    let forge = if source.reference.starts_with("github_issues:") {
        Some(Forge::Github)
    } else if source.reference.starts_with("gitlab_issues:") {
        Some(Forge::Gitlab)
    } else {
        None
    };
    let repo = source
        .repository
        .as_deref()
        .and_then(|raw| RepositoryId::parse(raw).ok())
        .or_else(|| {
            source
                .reference
                .strip_prefix("linear:")
                .and_then(|key| policy.linear_target(key).cloned())
        });
    repo.is_some_and(|repo| repo_allows_dispatch(&repo, forge, policy))
}

fn repo_allows_dispatch(repo: &RepositoryId, forge: Option<Forge>, policy: &PlanPolicy) -> bool {
    forge.is_none_or(|f| policy.repository_forges.get(repo).is_none_or(|c| *c == f))
        && policy
            .repositories
            .get(repo)
            .is_some_and(|rule| rule.policy != RepositoryPolicy::Observe)
}

fn pending_blocker(
    decision: &DecisionRecord,
    state: &MachineState,
    observations: &Observations,
    now: &Timestamp,
    observation_only: bool,
    policy: &PlanPolicy,
    state_dispatchable: bool,
) -> Option<&'static str> {
    if observation_only {
        return Some("Observation only · no wake-up");
    }
    if decision.has_unverified_direct_submission() {
        return Some("Direct start unverified");
    }
    if crate::run::has_active_session(decision, state, &observations.active_issue_sessions) {
        return Some("Active issue session");
    }
    if state
        .planning()
        .retry_after
        .get(decision.id().as_str())
        .is_some_and(|until| until > now)
    {
        return Some("Uncertain delivery · inspect before relaunch or wait");
    }
    if state.planning().reservations.values().any(|reservation| {
        reservation.delivery == ReservationDelivery::Starting
            && reservation.candidate_id == decision.id().as_str()
    }) {
        return Some("Unresolved starting reservation · inspect before relaunch");
    }
    (state_dispatchable && !crate::run::may_dispatch(decision, state, policy))
        .then_some("Another decision is active")
}

fn webhook_retry_at(
    decision: &DecisionRecord,
    state: &MachineState,
    policy: DecisionRetryPolicy,
    status: &str,
    now: &Timestamp,
) -> Result<Option<Timestamp>, String> {
    if status == "pending" {
        return Ok(state
            .planning()
            .retry_after
            .get(decision.id().as_str())
            .filter(|until| *until > now)
            .cloned());
    }
    if status != "sent" || crate::webhook::is_direct_delivery(decision, state) {
        return Ok(None);
    }
    policy.retry_at(decision).map_err(|error| error.to_string())
}
