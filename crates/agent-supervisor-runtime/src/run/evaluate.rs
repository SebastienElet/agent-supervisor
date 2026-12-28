pub use agent_supervisor_domain::DegradedScopes;
use agent_supervisor_domain::find_ticket;
mod lifecycle;
pub(in crate::run) use lifecycle::{closed_pr_reason, closed_ticket_reason, closed_work_reason};
mod ci;
use ci::{evaluate_ci_failure, evaluate_ci_passed};
mod pull_request;
use pull_request::{
    evaluate_pr_approved, evaluate_pr_comment, evaluate_pr_task, evaluate_review_changes_requested,
};
mod ticket;
use ticket::{
    evaluate_finished_without_pr, evaluate_ticket_comment, evaluate_ticket_update,
    is_terminal_ticket_state,
};

use std::collections::BTreeMap;

use agent_supervisor_domain::{
    AdapterId, AdapterResult, AgentStatus, CiConclusion, EventId, ExternalId, NonEmptyText,
    PullRequest, PullRequestKey, PullRequestState, ReviewDecision, TaskState, ThreadStatus,
    TicketState, Timestamp, Tracker,
};
use agent_supervisor_process::herdr::HerdrSnapshot;
use agent_supervisor_store::{
    derive_decision_id,
    store::{DecisionKind, DecisionRecord, MachineState, StoreError},
};

pub const KIND_CI_FAILURE: &str = "ci_failure";
pub const KIND_CI_INTERVENTION: &str = "ci_intervention";
pub const KIND_CI_PASSED: &str = "ci_passed";
pub const KIND_REVIEW_CHANGES_REQUESTED: &str = "review_changes_requested";
pub const KIND_PR_APPROVED: &str = "pr_approved";
pub const KIND_PR_COMMENT: &str = "pr_comment";
pub const KIND_PR_TASK: &str = "pr_task";
pub const KIND_TICKET_COMMENT: &str = "ticket_comment";
pub const KIND_TICKET_UPDATE: &str = "ticket_update";
pub const KIND_ISSUE_START: &str = "issue_start";
pub const KIND_FINISHED_WITHOUT_PR: &str = "finished_without_pr";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReevaluationOutcome {
    Justified,
    DeferredDegraded,
    Obsolete { reason: String },
}

#[must_use]
pub fn evaluate_pending_decision(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    evaluate_decision_with_session(decision, refreshed_adapter, degraded, adapters, None)
}

#[must_use]
pub fn evaluate_pending_decision_with_herdr(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    state: &MachineState,
    herdr: &HerdrSnapshot,
) -> ReevaluationOutcome {
    let session_status = super::dispatch::bound_finished_without_pr_status(state, herdr, decision);
    evaluate_decision_with_session(
        decision,
        refreshed_adapter,
        degraded,
        state.adapters(),
        session_status,
    )
}

fn evaluate_decision_with_session(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
    session_status: Option<AgentStatus>,
) -> ReevaluationOutcome {
    if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
        && session_status == Some(AgentStatus::Working)
    {
        return ReevaluationOutcome::Obsolete {
            reason: "Bound Herdr session resumed working".to_owned(),
        };
    }

    if decision
        .event_ids()
        .iter()
        .any(|event| degraded.covers_event(event, refreshed_adapter, adapters))
    {
        return ReevaluationOutcome::DeferredDegraded;
    }

    if let Some(reason) = closed_pr_reason(decision, refreshed_adapter, degraded, adapters) {
        return ReevaluationOutcome::Obsolete { reason };
    }

    if let Some(reason) = closed_ticket_reason(decision, refreshed_adapter, degraded, adapters) {
        return ReevaluationOutcome::Obsolete { reason };
    }

    match decision.kind().as_str() {
        KIND_CI_FAILURE | KIND_CI_INTERVENTION => {
            evaluate_ci_failure(decision.event_ids(), adapters)
        }
        KIND_CI_PASSED => evaluate_ci_passed(decision.event_ids(), adapters),
        KIND_REVIEW_CHANGES_REQUESTED => {
            evaluate_review_changes_requested(decision.event_ids(), adapters)
        }
        KIND_PR_APPROVED => evaluate_pr_approved(decision.event_ids(), adapters),
        KIND_PR_COMMENT => evaluate_pr_comment(decision.event_ids(), adapters),
        KIND_PR_TASK => evaluate_pr_task(decision.event_ids(), adapters),
        KIND_TICKET_COMMENT => evaluate_ticket_comment(decision.event_ids(), adapters),
        KIND_TICKET_UPDATE | KIND_ISSUE_START => {
            evaluate_ticket_update(decision.event_ids(), adapters)
        }
        KIND_FINISHED_WITHOUT_PR => {
            evaluate_finished_without_pr(decision.event_ids(), degraded, adapters, session_status)
        }
        _ => ReevaluationOutcome::Justified,
    }
}

struct DerivationContext<'a> {
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    refreshed_adapter: AdapterId,
    degraded: &'a DegradedScopes,
    created_at: &'a Timestamp,
    reasons: BTreeMap<EventId, String>,
}

impl DerivationContext<'_> {
    fn note(&mut self, event: &EventId, reason: &str) {
        let supported = match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => self.refreshed_adapter.supports_forge(pr.forge()),
            EventId::Ticket { tracker, .. } | EventId::TicketComment { tracker, .. } => {
                self.refreshed_adapter.supports_tracker(*tracker)
            }
            EventId::Herdr { .. } => false,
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
                    if let EventId::CiRun { pr, .. } = event {
                        find_pr(self.adapters, pr).map(PullRequest::head_event_id)
                    } else {
                        None
                    }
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

pub struct DecisionDerivation {
    pub decisions: Vec<DecisionRecord>,
    pub reasons: BTreeMap<EventId, String>,
}

/// Derives new justified `pending` decisions from newly detected events against the current
/// reconciled adapter state.
///
/// # Errors
/// Returns [`StoreError`] if a generated decision fails strict store validation.
pub fn derive_new_decisions(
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
        if let Some(record) = ctx.build_if_justified(
            KIND_CI_PASSED,
            event_ids,
            format!("All CI checks passed on {pr_key}"),
        )? {
            decisions.push(record);
        }
    }

    for ((pr_key, thread_id), event_ids) in thread_comments {
        if let Some(record) = ctx.build_if_justified(
            KIND_PR_COMMENT,
            event_ids,
            format!("Unresolved review thread `{thread_id}` on {pr_key}"),
        )? {
            decisions.push(record);
        }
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

    if let Some(record) = maybe_record {
        decisions.push(record);
    }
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

fn find_pr<'a>(
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    key: &PullRequestKey,
) -> Option<&'a PullRequest> {
    adapters.values().find_map(|adapter| {
        if !adapter.adapter().supports_forge(key.forge()) {
            return None;
        }
        adapter.pull_requests().iter().find(|pr| {
            pr.forge() == key.forge()
                && pr.repository() == key.repository()
                && pr.number() == key.number()
        })
    })
}

fn require_open_pr<'a>(
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    key: &PullRequestKey,
) -> Result<&'a PullRequest, ReevaluationOutcome> {
    find_pr(adapters, key)
        .filter(|pr| pr.state() == PullRequestState::Open)
        .ok_or_else(|| ReevaluationOutcome::Obsolete {
            reason: format!("pull request {key} is no longer open"),
        })
}
