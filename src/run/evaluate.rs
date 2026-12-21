use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use crate::{
    digest::{GRAPHQL_ISSUES_PARTIAL_CODE, GRAPHQL_ISSUES_TRUNCATED_CODE, RATE_LIMIT_LOW_CODE},
    state::{
        AdapterId, AdapterResult, CiConclusion, CiRun, CiStatus, ErrorCode, EventId, ExternalId,
        Forge, NonEmptyText, PartialErrorScope, PullRequest, PullRequestKey, PullRequestState,
        RepositoryId, ReviewDecision, TaskState, ThreadStatus, Ticket, TicketState, Timestamp,
        Tracker,
    },
    store::{DecisionKind, DecisionRecord, StoreError},
};

use super::decision_id::derive_decision_id;

pub const KIND_CI_FAILURE: &str = "ci_failure";
pub const KIND_CI_PASSED: &str = "ci_passed";
pub const KIND_REVIEW_CHANGES_REQUESTED: &str = "review_changes_requested";
pub const KIND_PR_APPROVED: &str = "pr_approved";
pub const KIND_PR_COMMENT: &str = "pr_comment";
pub const KIND_PR_TASK: &str = "pr_task";
pub const KIND_TICKET_COMMENT: &str = "ticket_comment";
pub const KIND_TICKET_UPDATE: &str = "ticket_update";
pub const KIND_ISSUE_START: &str = "issue_start";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReevaluationOutcome {
    Justified,
    DeferredDegraded,
    Obsolete { reason: String },
}

#[derive(Debug, Default)]
pub struct DegradedScopes {
    all_prs: bool,
    all_tickets: bool,
    prs: BTreeSet<PullRequestKey>,
    repos: BTreeSet<(Forge, RepositoryId)>,
    tickets: BTreeSet<(Tracker, ExternalId)>,
}

impl DegradedScopes {
    #[must_use]
    pub fn from_adapter_result(result: &AdapterResult) -> Self {
        let mut degraded = Self::default();
        for err in result.partial_errors() {
            match err.scope() {
                PartialErrorScope::PullRequest {
                    forge,
                    repository,
                    number,
                } => {
                    degraded
                        .prs
                        .insert(PullRequestKey::new(*forge, repository.clone(), *number));
                }
                PartialErrorScope::Repository { forge, repository } => {
                    degraded.repos.insert((*forge, repository.clone()));
                }
                PartialErrorScope::Ticket { tracker, id } => {
                    degraded.tickets.insert((*tracker, id.clone()));
                }
                PartialErrorScope::Adapter => {
                    let code = err.code().map(ErrorCode::as_str);
                    degraded.all_tickets = true;
                    if !matches!(
                        code,
                        Some(GRAPHQL_ISSUES_PARTIAL_CODE | GRAPHQL_ISSUES_TRUNCATED_CODE)
                    ) || code == Some(RATE_LIMIT_LOW_CODE)
                    {
                        degraded.all_prs = true;
                    }
                }
            }
        }
        degraded
    }

    #[must_use]
    pub fn covers_pr(&self, key: &PullRequestKey) -> bool {
        self.all_prs
            || self.prs.contains(key)
            || self
                .repos
                .contains(&(key.forge(), key.repository().clone()))
    }

    #[must_use]
    pub fn covers_ticket(
        &self,
        tracker: Tracker,
        id: &ExternalId,
        ticket: Option<&Ticket>,
    ) -> bool {
        if self.all_tickets || self.tickets.contains(&(tracker, id.clone())) {
            return true;
        }
        if tracker == Tracker::GithubIssues
            && let Some(ticket) = ticket
        {
            let key = ticket.key().as_str();
            return self.repos.iter().any(|(forge, repo)| {
                *forge == Forge::Github
                    && key
                        .strip_prefix(repo.as_str())
                        .is_some_and(|rest| rest.starts_with('#'))
            });
        }
        false
    }

    #[must_use]
    pub fn covers_event(
        &self,
        event: &EventId,
        refreshed_adapter: AdapterId,
        adapters: &BTreeMap<AdapterId, AdapterResult>,
    ) -> bool {
        match event {
            EventId::PullRequestHead { pr, .. }
            | EventId::CiRun { pr, .. }
            | EventId::Review { pr, .. }
            | EventId::Comment { pr, .. }
            | EventId::Task { pr, .. } => {
                !refreshed_adapter.supports_forge(pr.forge()) || self.covers_pr(pr)
            }
            EventId::Ticket {
                tracker, ticket_id, ..
            }
            | EventId::TicketComment {
                tracker, ticket_id, ..
            } => {
                if !refreshed_adapter.supports_tracker(*tracker) {
                    return true;
                }
                let ticket = find_ticket(adapters, *tracker, ticket_id);
                self.covers_ticket(*tracker, ticket_id, ticket)
            }
            EventId::Herdr { .. } => false,
        }
    }
}

#[must_use]
pub fn evaluate_pending_decision(
    decision: &DecisionRecord,
    refreshed_adapter: AdapterId,
    degraded: &DegradedScopes,
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    if decision
        .event_ids()
        .iter()
        .any(|event| degraded.covers_event(event, refreshed_adapter, adapters))
    {
        return ReevaluationOutcome::DeferredDegraded;
    }

    match decision.kind().as_str() {
        KIND_CI_FAILURE => evaluate_ci_failure(decision.event_ids(), adapters),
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
    state: &crate::state::TicketState,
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

fn evaluate_ci_failure(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        if let EventId::PullRequestHead { pr, head_sha } = event
            && find_pr(adapters, pr).is_none_or(|current| current.head_sha() != head_sha)
        {
            return ReevaluationOutcome::Obsolete {
                reason: "CI failure belongs to an earlier PR head".to_owned(),
            };
        }
    }
    let mut matched_any = false;
    for event in event_ids {
        let EventId::CiRun {
            pr, ci_id, attempt, ..
        } = event
        else {
            continue;
        };
        matched_any = true;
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
        let Some(current_run) = pull_request
            .ci_runs()
            .iter()
            .find(|run| run.id() == ci_id && run.attempt() == *attempt)
        else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} is no longer present on {pr}"),
            };
        };
        if !is_failing_ci_run(current_run) {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} is no longer failing on {pr}"),
            };
        }
        let superseded_by_id = pull_request
            .ci_runs()
            .iter()
            .any(|run| run.id() == ci_id && run.attempt() > *attempt);
        let superseded_by_name = pull_request.ci_runs().iter().any(|run| {
            run.name() == current_run.name()
                && (run.attempt() > *attempt
                    || (run.conclusion() == Some(CiConclusion::Success)
                        && run.updated_at() > current_run.updated_at()))
        });
        if superseded_by_id || superseded_by_name {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "CI failure `{}` attempt {attempt} was superseded on {pr}",
                    current_run.name()
                ),
            };
        }
    }

    if matched_any {
        ReevaluationOutcome::Justified
    } else {
        ReevaluationOutcome::Obsolete {
            reason: "ci_failure decision lacks a CI run event".to_owned(),
        }
    }
}

fn evaluate_ci_passed(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    let mut pr_key: Option<&PullRequestKey> = None;
    let mut expected_runs: Vec<(&ExternalId, NonZeroU32)> = Vec::new();
    for event in event_ids {
        if let EventId::CiRun {
            pr,
            ci_id,
            attempt,
            conclusion: CiConclusion::Success,
        } = event
        {
            pr_key = Some(pr);
            expected_runs.push((ci_id, *attempt));
        }
    }

    let Some(pr_key) = pr_key else {
        return ReevaluationOutcome::Obsolete {
            reason: "ci_passed decision lacks a passing CI run event".to_owned(),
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
    if pull_request.is_draft() {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} is marked as draft"),
        };
    }
    if pull_request.ci_runs().is_empty() {
        return ReevaluationOutcome::Obsolete {
            reason: format!("pull request {pr_key} has no CI runs"),
        };
    }

    let latest_by_name = latest_ci_runs_by_name(pull_request.ci_runs());
    for latest in latest_by_name.values() {
        match latest.status() {
            CiStatus::Queued | CiStatus::InProgress => {
                return ReevaluationOutcome::Obsolete {
                    reason: format!(
                        "pull request {pr_key} has CI check `{}` still running",
                        latest.name()
                    ),
                };
            }
            CiStatus::Completed => {
                if is_failing_ci_run(latest) || latest.conclusion() == Some(CiConclusion::Cancelled)
                {
                    return ReevaluationOutcome::Obsolete {
                        reason: format!(
                            "pull request {pr_key} has failing CI check `{}`",
                            latest.name()
                        ),
                    };
                }
            }
        }
    }

    for (ci_id, attempt) in expected_runs {
        let Some(run) = pull_request
            .ci_runs()
            .iter()
            .find(|r| r.id() == ci_id && r.attempt() == attempt)
        else {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "CI run `{ci_id}` attempt {attempt} is no longer present on {pr_key}"
                ),
            };
        };
        if run.conclusion() != Some(CiConclusion::Success) {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} is not passing on {pr_key}"),
            };
        }
        let superseded = pull_request
            .ci_runs()
            .iter()
            .any(|other| other.id() == ci_id && other.attempt() > attempt);
        if superseded {
            return ReevaluationOutcome::Obsolete {
                reason: format!("CI run `{ci_id}` attempt {attempt} was superseded on {pr_key}"),
            };
        }
    }

    ReevaluationOutcome::Justified
}

fn evaluate_review_changes_requested(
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

fn evaluate_pr_approved(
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

fn evaluate_pr_comment(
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

fn evaluate_pr_task(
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

fn evaluate_ticket_update(
    event_ids: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    for event in event_ids {
        let EventId::Ticket {
            tracker,
            ticket_id,
            state,
            updated_at,
        } = event
        else {
            continue;
        };
        let Some(ticket) = find_ticket(adapters, *tracker, ticket_id) else {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` is no longer present"),
            };
        };
        if is_terminal_ticket_state(ticket.state()) {
            return ReevaluationOutcome::Obsolete {
                reason: format!(
                    "ticket `{tracker}:{ticket_id}` is now in terminal state `{}`",
                    ticket.state()
                ),
            };
        }
        if ticket.has_open_pull_request() {
            return ReevaluationOutcome::Obsolete {
                reason: "Issue already has an open pull request".to_owned(),
            };
        }
        if ticket.state() != state || ticket.updated_at() != updated_at {
            return ReevaluationOutcome::Obsolete {
                reason: format!("ticket `{tracker}:{ticket_id}` was superseded by a newer update"),
            };
        }
        return ReevaluationOutcome::Justified;
    }

    ReevaluationOutcome::Obsolete {
        reason: "ticket_update decision lacks a ticket event".to_owned(),
    }
}

fn latest_ci_runs_by_name<'a>(runs: &'a [CiRun]) -> BTreeMap<&'a str, &'a CiRun> {
    let mut latest: BTreeMap<&'a str, &'a CiRun> = BTreeMap::new();
    for run in runs {
        let name = run.name().as_str();
        let should_replace = latest.get(name).is_none_or(|existing| {
            run.attempt() > existing.attempt()
                || (run.attempt() == existing.attempt() && run.updated_at() > existing.updated_at())
        });
        if should_replace {
            latest.insert(name, run);
        }
    }
    latest
}

const fn is_failing_ci_run(run: &CiRun) -> bool {
    matches!(
        run.conclusion(),
        Some(CiConclusion::Failure | CiConclusion::TimedOut | CiConclusion::ActionRequired)
    )
}

fn is_terminal_ticket_state(state: &TicketState) -> bool {
    matches!(
        state.as_str(),
        "closed" | "done" | "canceled" | "cancelled" | "completed"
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

fn find_ticket<'a>(
    adapters: &'a BTreeMap<AdapterId, AdapterResult>,
    tracker: Tracker,
    ticket_id: &ExternalId,
) -> Option<&'a Ticket> {
    adapters.values().find_map(|adapter| {
        if !adapter.adapter().supports_tracker(tracker) {
            return None;
        }
        adapter
            .tickets()
            .iter()
            .find(|ticket| ticket.tracker() == tracker && ticket.id() == ticket_id)
    })
}

fn evaluate_ticket_comment(
    events: &[EventId],
    adapters: &BTreeMap<AdapterId, AdapterResult>,
) -> ReevaluationOutcome {
    if events.iter().any(|event| {
        let EventId::TicketComment {
            tracker,
            ticket_id,
            comment_id,
        } = event
        else {
            return false;
        };
        find_ticket(adapters, *tracker, ticket_id).is_some_and(|ticket| {
            !is_terminal_ticket_state(ticket.state())
                && ticket
                    .comments()
                    .iter()
                    .any(|comment| comment.id() == comment_id)
        })
    }) {
        ReevaluationOutcome::Justified
    } else {
        ReevaluationOutcome::Obsolete {
            reason: "ticket comment is absent or ticket is terminal".to_owned(),
        }
    }
}
