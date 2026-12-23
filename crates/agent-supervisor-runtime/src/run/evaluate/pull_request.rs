use super::{ReevaluationOutcome, find_pr};
use agent_supervisor_domain::{
    AdapterId, AdapterResult, EventId, PullRequestKey, PullRequestState, ReviewDecision, TaskState,
    ThreadStatus,
};
use std::collections::BTreeMap;

pub(super) fn evaluate_review_changes_requested(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Review { pr, review_id, .. } = event else {
            continue;
        };
        let Some(pull_request) = find_pr(adapters, pr) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        };
        if pull_request.state() != PullRequestState::Open {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        }
        let Some(review) = pull_request.reviews().iter().find(|r| r.id() == review_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("review `{review_id}` is no longer present on {pr}"),
            };
        };
        if review.decision() != ReviewDecision::ChangesRequested {
            return ReevaluationOutcome::Obsolete {
                reason: format!("review `{review_id}` no longer requests changes on {pr}"),
            };
        }
        let approved_later = pull_request.reviews().iter().any(|other| {
            other.id() != review.id()
                && other.author() == review.author()
                && other.decision() == ReviewDecision::Approved
                && other.submitted_at() > review.submitted_at()
        });
        if approved_later {
            return ReevaluationOutcome::Obsolete {
                reason: format!("reviewer `{}` subsequently approved {pr}", review.author()),
            };
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "review_changes_requested decision lacks a review event".to_owned(),
    }
}

pub(super) fn evaluate_pr_approved(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Review { pr, review_id, .. } = event else {
            continue;
        };
        let Some(pull_request) = find_pr(adapters, pr) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        };
        if pull_request.state() != PullRequestState::Open {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        }
        if pull_request.is_draft() {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is marked as draft"),
            };
        }
        let Some(review) = pull_request.reviews().iter().find(|r| r.id() == review_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("approval review `{review_id}` is no longer present on {pr}"),
            };
        };
        if review.decision() != ReviewDecision::Approved {
            return ReevaluationOutcome::Obsolete {
                reason: format!("review `{review_id}` is no longer an approval on {pr}"),
            };
        }
        let changes_later = pull_request.reviews().iter().any(|other| {
            other.id() != review.id()
                && other.author() == review.author()
                && other.decision() == ReviewDecision::ChangesRequested
                && other.submitted_at() > review.submitted_at()
        });
        if changes_later {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "reviewer `{}` subsequently requested changes on {pr}",
                    review.author()
                ),
            };
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "pr_approved decision lacks an approval review event".to_owned(),
    }
}

pub(super) fn evaluate_pr_comment(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    let mut pr_key: Option<&PullRequestKey> = None;
    for event in event_ids {
        match event {
            EventId::Comment { pr, .. } | EventId::Review { pr, .. } => {
                pr_key = Some(pr);
            }
            EventId::PullRequestHead { .. }
            | EventId::CiRun { .. }
            | EventId::Task { .. }
            | EventId::Ticket { .. }
            | EventId::TicketComment { .. }
            | EventId::Herdr { .. } => {}
        }
    }
    let Some(pr_key) = pr_key else {
        return ReevaluationOutcome::Obsolete {
            reason: "pr_comment decision lacks a comment or review event".to_owned(),
        };
    };
    let Some(pull_request) = find_pr(adapters, pr_key) else {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} is no longer open"),
        };
    };
    if pull_request.state() != PullRequestState::Open {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} is no longer open"),
        };
    }

    let still_active = event_ids.iter().any(|event| match event {
        EventId::Comment { comment_id, .. } => {
            pull_request.comments().iter().any(|c| c.id() == comment_id)
                || pull_request.threads().iter().any(|thread| {
                    thread.status() == ThreadStatus::Unresolved
                        && !thread.is_outdated()
                        && thread.comments().iter().any(|c| c.id() == comment_id)
                })
        }
        EventId::Review { review_id, .. } => pull_request
            .reviews()
            .iter()
            .any(|r| r.id() == review_id && r.decision() == ReviewDecision::Commented),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Task { .. }
        | EventId::Ticket { .. }
        | EventId::TicketComment { .. }
        | EventId::Herdr { .. } => false,
    });

    if still_active {
        ReevaluationOutcome::Justified
    } else {
        ReevaluationOutcome::Obsolete {
            reason: format!(
                "comment or review thread on {pr_key} is resolved, outdated, or removed"
            ),
        }
    }
}

pub(super) fn evaluate_pr_task(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Task { pr, task_id, .. } = event else {
            continue;
        };
        let Some(pull_request) = find_pr(adapters, pr) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        };
        if pull_request.state() != PullRequestState::Open {
            return ReevaluationOutcome::Obsolete {
                reason: format!("pull request {pr} is no longer open"),
            };
        }
        let is_open = pull_request
            .tasks()
            .iter()
            .any(|task| task.id() == task_id && task.state() == TaskState::Open);
        return if is_open {
            ReevaluationOutcome::Justified
        } else {
            ReevaluationOutcome::Obsolete {
                reason: format!("task `{task_id}` on {pr} is resolved or removed"),
            }
        };
    }

    ReevaluationOutcome::Obsolete {
        reason: "pr_task decision lacks a task event".to_owned(),
    }
}
