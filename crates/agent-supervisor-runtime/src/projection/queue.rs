use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use agent_supervisor_domain::{
    CiConclusion, CiStatus, PullRequest, PullRequestState, ReviewDecision,
};
use agent_supervisor_store::store::MachineState;

use super::{DecisionRow, Source, pr_source, sources::ticket_source};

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
        "post_merge_validation" => (2, "Validate merged ticket acceptance criteria"),
        "pr_comment" | "ticket_comment" | "ticket_update" => (3, "Respond to new activity"),
        _ => (3, "Pending supervisor decision"),
    }
}
