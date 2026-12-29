use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, CiConclusion, DegradedScopes, EventId, EventSubject, ExternalId,
    NonEmptyText, PullRequest, PullRequestKey, ReviewDecision, TaskState, ThreadStatus,
    TicketState, Timestamp, Tracker,
};
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionKind, DecisionRecord, StoreError},
};

use super::{
    KIND_CI_FAILURE, KIND_CI_PASSED, KIND_PR_APPROVED, KIND_PR_COMMENT, KIND_PR_TASK,
    KIND_REVIEW_CHANGES_REQUESTED, KIND_TICKET_COMMENT, KIND_TICKET_UPDATE, ReevaluationOutcome,
    evaluate_pending_decision, find_pr, ticket::is_terminal_ticket_state,
};

struct DerivationContext<'a> {
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    refreshed_adapter: AdapterId,
    degraded: &'a DegradedScopes,
    created_at: &'a Timestamp,
    reasons: BTreeMap<EventId, String>,
}

impl DerivationContext<'_> {
    fn note(&mut self, event: &EventId, reason: &str) {
        let supported = match event.subject() {
            EventSubject::PullRequest(pr) => self.refreshed_adapter.supports_forge(pr.forge()),
            EventSubject::Ticket { tracker, .. } => {
                self.refreshed_adapter.supports_tracker(tracker)
            }
            EventSubject::Herdr { .. } => false,
        };
        if supported {
            self.reasons.insert(event.clone(), reason.to_owned());
        }
    }

    fn build_if_justified(
        &mut self,
        kind_raw: &str,
        mut event_ids: Vec<EventId>,
        summary_raw: String,
    ) -> Result<Option<DecisionRecord>, StoreError> {
        if kind_raw == KIND_CI_FAILURE {
            let heads: Vec<_> = event_ids
                .iter()
                .filter_map(|event| {
                    let EventId::CiRun { pr, .. } = event else {
                        return None;
                    };
                    find_pr(self.adapters, pr).map(PullRequest::head_event_id)
                })
                .collect();
            event_ids.extend(heads);
        }
        event_ids.sort();
        event_ids.dedup();
        let kind = DecisionKind::parse(kind_raw)?;
        let id = derive_decision_id(&kind, &event_ids)?;
        let summary = NonEmptyText::parse(summary_raw).map_err(|_| StoreError::InvalidField {
            field: "summary",
            reason: "derived summary failed text validation",
        })?;
        let record =
            DecisionRecord::new_pending(id, kind, event_ids, summary, self.created_at.clone())?;
        let outcome = evaluate_pending_decision(
            &record,
            self.refreshed_adapter,
            self.degraded,
            self.adapters,
        );
        let reason = match &outcome {
            ReevaluationOutcome::Justified => return Ok(Some(record)),
            ReevaluationOutcome::DeferredDegraded => "Source data degraded or incomplete",
            ReevaluationOutcome::Obsolete { reason } => reason,
        };
        for event in record.event_ids() {
            self.note(event, reason);
        }
        Ok(None)
    }
}

pub(in crate::run) struct DecisionDerivation {
    pub(in crate::run) decisions: Vec<DecisionRecord>,
    pub(in crate::run) reasons: BTreeMap<EventId, String>,
}

/// Derives new justified `pending` decisions from newly detected events against the current
/// reconciled adapter state.
///
/// # Errors
/// Returns [`StoreError`] if a generated decision fails strict store validation.
pub(in crate::run) fn derive_new_decisions(
    new_events: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    created_at: &Timestamp,
) -> Result<DecisionDerivation, StoreError> {
    let mut ctx = DerivationContext {
        adapters,
        refreshed_adapter,
        degraded,
        created_at,
        reasons: BTreeMap::new(),
    };
    let mut decisions = Vec::new();
    let mut ci_passed_by_pr: BTreeMap<PullRequestKey, Vec<EventId>> = BTreeMap::new();
    let mut thread_comments: BTreeMap<(PullRequestKey, ExternalId), Vec<EventId>> = BTreeMap::new();

    for event in new_events {
        collect_event_decision(
            event,
            &mut ctx,
            &mut decisions,
            &mut ci_passed_by_pr,
            &mut thread_comments,
        )?;
    }

    for (pr_key, event_ids) in ci_passed_by_pr {
        decisions.extend(ctx.build_if_justified(
            KIND_CI_PASSED,
            event_ids,
            format!("All CI checks passed on {pr_key}"),
        )?);
    }

    for ((pr_key, thread_id), event_ids) in thread_comments {
        decisions.extend(ctx.build_if_justified(
            KIND_PR_COMMENT,
            event_ids,
            format!("Unresolved review thread `{thread_id}` on {pr_key}"),
        )?);
    }

    Ok(DecisionDerivation {
        decisions,
        reasons: ctx.reasons,
    })
}

fn collect_event_decision(
    event: &EventId,
    ctx: &mut DerivationContext<'_>,
    decisions: &mut Vec<DecisionRecord>,
    ci_passed_by_pr: &mut BTreeMap<PullRequestKey, Vec<EventId>>,
    thread_comments: &mut BTreeMap<(PullRequestKey, ExternalId), Vec<EventId>>,
) -> Result<(), StoreError> {
    let maybe_record = match event {
        EventId::PullRequestHead { .. } | EventId::Herdr { .. } => {
            ctx.note(event, "Progress observation; no direct decision");
            None
        }
        EventId::CiRun {
            pr,
            ci_id,
            attempt,
            conclusion,
        } => match conclusion {
            CiConclusion::Failure | CiConclusion::TimedOut | CiConclusion::ActionRequired => ctx
                .build_if_justified(
                    KIND_CI_FAILURE,
                    vec![event.clone()],
                    format!("CI run `{ci_id}` (attempt {attempt}) failed ({conclusion}) on {pr}"),
                )?,
            CiConclusion::Success => {
                ci_passed_by_pr
                    .entry(pr.clone())
                    .or_default()
                    .push(event.clone());
                None
            }
            CiConclusion::Cancelled
            | CiConclusion::Neutral
            | CiConclusion::Skipped
            | CiConclusion::Stale => {
                ctx.note(event, "CI conclusion does not require a decision");
                None
            }
        },
        EventId::Review {
            pr,
            review_id,
            decision,
        } => match decision {
            ReviewDecision::ChangesRequested => ctx.build_if_justified(
                KIND_REVIEW_CHANGES_REQUESTED,
                vec![event.clone()],
                format!("Review `{review_id}` requested changes on {pr}"),
            )?,
            ReviewDecision::Approved => ctx.build_if_justified(
                KIND_PR_APPROVED,
                vec![event.clone()],
                format!("Review `{review_id}` approved {pr}"),
            )?,
            ReviewDecision::Commented => ctx.build_if_justified(
                KIND_PR_COMMENT,
                vec![event.clone()],
                format!("Review comment `{review_id}` on {pr}"),
            )?,
            ReviewDecision::Dismissed | ReviewDecision::Pending => {
                ctx.note(event, "Review does not require a decision");
                None
            }
        },
        EventId::Comment { pr, comment_id } => {
            collect_comment_decision(event, pr, comment_id, ctx, thread_comments)?
        }
        EventId::TicketComment {
            tracker,
            ticket_id,
            comment_id,
        } => ctx.build_if_justified(
            KIND_TICKET_COMMENT,
            vec![event.clone()],
            format!("Comment `{comment_id}` on ticket `{tracker}:{ticket_id}`"),
        )?,
        EventId::Task { pr, task_id, state } => match state {
            TaskState::Open => ctx.build_if_justified(
                KIND_PR_TASK,
                vec![event.clone()],
                format!("Open task `{task_id}` on {pr}"),
            )?,
            TaskState::Resolved => {
                ctx.note(event, "Task already resolved");
                None
            }
        },
        EventId::Ticket {
            tracker,
            ticket_id,
            state,
            ..
        } => collect_ticket_decision(event, *tracker, ticket_id, state, ctx)?,
    };

    decisions.extend(maybe_record);
    Ok(())
}

fn collect_ticket_decision(
    event: &EventId,
    tracker: Tracker,
    ticket_id: &ExternalId,
    state: &TicketState,
    ctx: &mut DerivationContext<'_>,
) -> Result<Option<DecisionRecord>, StoreError> {
    if is_terminal_ticket_state(state) {
        ctx.note(event, "Ticket already in a terminal state");
        Ok(None)
    } else {
        ctx.build_if_justified(
            KIND_TICKET_UPDATE,
            vec![event.clone()],
            format!("Ticket `{tracker}:{ticket_id}` updated (state `{state}`)"),
        )
    }
}

fn collect_comment_decision(
    event: &EventId,
    pr: &PullRequestKey,
    comment_id: &ExternalId,
    ctx: &mut DerivationContext<'_>,
    thread_comments: &mut BTreeMap<(PullRequestKey, ExternalId), Vec<EventId>>,
) -> Result<Option<DecisionRecord>, StoreError> {
    let Some(pull_request) = find_pr(ctx.adapters, pr) else {
        ctx.note(event, "Pull request unavailable in reconciled state");
        return Ok(None);
    };
    if let Some(thread) = pull_request
        .threads()
        .iter()
        .find(|t| t.comments().iter().any(|c| c.id() == comment_id))
    {
        if thread.status() == ThreadStatus::Unresolved && !thread.is_outdated() {
            thread_comments
                .entry((pr.clone(), thread.id().clone()))
                .or_default()
                .push(event.clone());
        } else {
            ctx.note(event, "Review thread resolved or outdated");
        }
        return Ok(None);
    }
    ctx.build_if_justified(
        KIND_PR_COMMENT,
        vec![event.clone()],
        format!("Comment `{comment_id}` on {pr}"),
    )
}
