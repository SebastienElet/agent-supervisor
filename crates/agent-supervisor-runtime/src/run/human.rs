mod agent_output;

mod questions;

pub(super) use questions::{
    auto_resolve_dependency_wait_questions, is_known_prerequisite_wait_question,
    is_prerequisite_wait_question, should_auto_resolve_wait_question, surface_questions,
};

pub(super) use agent_output::{
    backfill_questions, can_resume_stopped_agent, linked_agent, observe_questions,
};

use agent_supervisor_domain::{
    AdapterId, EventId, NonEmptyText, PullRequest, PullRequestState, find_ticket,
};
use agent_supervisor_store::{
    claims::ClaimStore,
    derive_decision_id,
    store::{
        DecisionId, DecisionKind, DecisionRecord, DecisionStatus, HumanDecisionContext,
        MachineState, StatePaths,
    },
};

use super::{
    KIND_DECLARED_BLOCKED, KIND_FINISHED_WITHOUT_PR, PassInputs, ReevaluationOutcome, RunError,
};
use crate::plan::PlanPolicy;

pub const REVIEW_REQUESTED: &str = "review_requested";

pub(super) fn is_inactive_pr_decision(decision: &DecisionRecord) -> bool {
    matches!(
        decision.kind().as_str(),
        KIND_DECLARED_BLOCKED | "workflow_human"
    ) && decision
        .event_ids()
        .iter()
        .any(|event| matches!(event, EventId::PullRequestHead { .. }))
        && decision.event_ids().iter().all(|event| {
            matches!(
                event,
                EventId::PullRequestHead { .. }
                    | EventId::Herdr {
                        status: agent_supervisor_domain::AgentStatus::Working
                            | agent_supervisor_domain::AgentStatus::Idle
                            | agent_supervisor_domain::AgentStatus::Done
                            | agent_supervisor_domain::AgentStatus::Unknown,
                        ..
                    }
            )
        })
}

pub(super) fn review_account<'a>(pr: &'a PullRequest, policy: &'a PlanPolicy) -> Option<&'a str> {
    let configured = policy.requested_reviewer(pr.repository())?;
    let explicit = policy
        .workflow_resolutions
        .get(pr.repository())
        .and_then(|resolution| resolution.resolved.review.as_ref())
        .is_some();
    if pr.forge() == agent_supervisor_domain::Forge::Bitbucket && !explicit {
        Some(pr.review_viewer()?.as_str())
    } else {
        Some(configured)
    }
}

pub(super) fn awaits_review(pr: &PullRequest, policy: &PlanPolicy) -> Option<bool> {
    if pr.state() != PullRequestState::Open
        || pr.is_draft()
        || policy.requested_reviewer(pr.repository()).is_none()
    {
        return Some(false);
    }
    let reviewer = review_account(pr, policy)?;
    let same_actor = |id: &str| {
        id.trim_matches(['{', '}'])
            .eq_ignore_ascii_case(reviewer.trim_matches(['{', '}']))
    };
    Some(
        !same_actor(pr.author().as_str())
            && pr
                .requested_reviewers()?
                .iter()
                .any(|id| same_actor(id.as_str())),
    )
}

pub(super) fn requested_reviews(
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionRecord>, RunError> {
    let kind = DecisionKind::parse(REVIEW_REQUESTED).map_err(RunError::Store)?;
    let mut reviews = Vec::new();
    for adapter in &inputs.adapter_results {
        for pr in adapter.pull_requests() {
            if awaits_review(pr, policy) != Some(true)
                || inputs
                    .degraded
                    .get(&adapter.adapter())
                    .is_none_or(|scope| scope.covers_pr(&pr.key()))
            {
                continue;
            }
            let key = pr.key();
            let summary = text(format!("Review requested on {key}"))?;
            let events = vec![EventId::PullRequestHead {
                pr: key,
                head_sha: pr.head_sha().clone(),
            }];
            let id = derive_decision_id(&kind, &events).map_err(RunError::Store)?;
            reviews.push(
                DecisionRecord::new_pending(id, kind.clone(), events, summary, inputs.now.clone())
                    .map_err(RunError::Store)?,
            );
        }
    }
    Ok(reviews)
}

pub(super) fn resume_parked_reviews(
    state: &mut MachineState,
    inputs: &PassInputs,
    paths: &StatePaths,
    policy: &PlanPolicy,
) -> Result<(), RunError> {
    let ids: Vec<_> = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.is_parked_review_request()
                && !super::dispatch::is_review_verdict_wait(decision)
                && !super::dispatch::is_incompatible_session_profile_wait(decision)
                && !has_handled_review(state, decision)
        })
        .filter(|decision| review_is_justified(state, &inputs.degraded, decision, policy))
        .filter(|decision| {
            let Some(candidate) =
                super::planning::decision_candidate(decision, state, &inputs.herdr_snapshot)
            else {
                return false;
            };
            candidate.repository.as_ref().is_some_and(|repository| {
                policy.repositories.get(repository).is_some_and(|rule| {
                    rule.policy != agent_supervisor_planning::RepositoryPolicy::Observe
                }) && policy
                    .workflow_resolutions
                    .get(repository)
                    .is_some_and(|resolution| {
                        super::dispatch::direct_review_step(
                            &resolution.resolved,
                            &candidate,
                            decision,
                            state,
                        )
                    })
            })
        })
        .filter(|decision| {
            !state.planning().executions.values().any(|execution| {
                execution.decision_id == decision.id().as_str() && execution.submitted
            })
        })
        .map(|decision| decision.id().clone())
        .collect();
    let claims = ClaimStore::new(paths.clone());
    for id in ids {
        if claims
            .read_lease(&id)
            .map_err(|error| RunError::WakeupDispatch {
                message: error.to_string(),
            })?
            .is_none()
        {
            state
                .resume_parked_review_request(&id, inputs.now.clone())
                .map_err(RunError::Store)?;
        }
    }
    Ok(())
}

pub(super) fn terminal_linear_stall(
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> bool {
    matches!(
        decision.kind().as_str(),
        KIND_DECLARED_BLOCKED | questions::AGENT_QUESTION
    ) && questions::linked_work(decision, inputs)
        .is_some_and(|work| questions::linear_work_has_ended(work, decision, inputs, policy))
}

pub(super) fn reconcile(
    state: &mut MachineState,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let mut obsolete = Vec::new();
    let mut contexts = Vec::new();
    for decision in state.decisions() {
        let reason = if is_inactive_pr_decision(decision) {
            Some("Pull request inactivity does not require a human decision".to_owned())
        } else if decision.status() != agent_supervisor_store::store::DecisionStatus::AwaitingHuman
            && terminal_linear_stall(decision, inputs, policy)
        {
            Some("The Linear ticket is no longer active".to_owned())
        } else if decision.kind().as_str() == REVIEW_REQUESTED {
            review_obsolete_reason(decision, inputs, policy)
        } else if matches!(
            decision.kind().as_str(),
            KIND_FINISHED_WITHOUT_PR | super::KIND_CI_INTERVENTION
        ) {
            if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
                && decision.human_context().is_some_and(|context| {
                    super::pr_links::work_is_published(state, context.work_id.as_str(), policy)
                })
            {
                Some("An open or merged pull request covers the work".to_owned())
            } else {
                inputs.degraded.iter().find_map(|(adapter, degraded)| {
                    match super::evaluate_pending_decision_with_herdr(
                        decision,
                        *adapter,
                        degraded,
                        state,
                        &inputs.herdr_snapshot,
                    ) {
                        ReevaluationOutcome::Obsolete { reason } => Some(reason),
                        ReevaluationOutcome::Justified | ReevaluationOutcome::DeferredDegraded => {
                            None
                        }
                    }
                })
            }
        } else {
            None
        };
        if let Some(reason) = reason {
            obsolete.push((decision.id().clone(), text(reason)?));
        } else if decision.is_operator_notification() {
            let context = context_for(state, inputs, decision)?;
            if decision.human_context() != Some(&context) {
                contexts.push((decision.id().clone(), context));
            }
        }
    }
    for (id, context) in contexts {
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    let mut ids = questions::auto_resolve_dependency_wait_questions(state, &inputs.now)?;
    for (id, reason) in obsolete {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(&id, inputs.now.clone(), reason)
                .map_err(RunError::Store)?;
            ids.push(id);
        }
    }
    Ok(ids)
}

pub(super) fn review_is_justified(
    state: &MachineState,
    refreshed: &std::collections::BTreeMap<AdapterId, super::DegradedScopes>,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    let [EventId::PullRequestHead { pr, head_sha }] = decision.event_ids() else {
        return false;
    };
    if !decision.id().as_str().starts_with("relaunch-")
        && !decision.id().as_str().starts_with("review_recheck-")
        && has_handled_review(state, decision)
    {
        return false;
    }
    state.adapters().values().any(|adapter| {
        refreshed
            .get(&adapter.adapter())
            .is_some_and(|scope| !scope.covers_pr(pr))
            && adapter.pull_requests().iter().any(|current| {
                &current.key() == pr
                    && current.head_sha() == head_sha
                    && awaits_review(current, policy) == Some(true)
            })
    })
}

fn has_handled_review(state: &MachineState, decision: &DecisionRecord) -> bool {
    state.history().iter().any(|previous| {
        previous.status() == DecisionStatus::Handled
            && previous.kind().as_str() == REVIEW_REQUESTED
            && previous.event_ids() == decision.event_ids()
    })
}

fn review_obsolete_reason(
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Option<String> {
    let [EventId::PullRequestHead { pr, head_sha }] = decision.event_ids() else {
        return Some("Review request lacks a pull request identity".to_owned());
    };
    for adapter in &inputs.adapter_results {
        if !adapter.adapter().supports_forge(pr.forge())
            || inputs
                .degraded
                .get(&adapter.adapter())
                .is_none_or(|scope| scope.covers_pr(pr))
        {
            continue;
        }
        let Some(current) = adapter
            .pull_requests()
            .iter()
            .find(|current| &current.key() == pr)
        else {
            continue;
        };
        let waiting_for_verdict = (super::dispatch::is_delivered_direct_review(decision)
            && (decision.status() == DecisionStatus::Sent
                || decision.has_unverified_direct_submission())
            || super::dispatch::is_review_verdict_wait(decision))
            && current.state() == PullRequestState::Open
            && !current.is_draft();
        if current.head_sha() != head_sha
            || (!waiting_for_verdict && awaits_review(current, policy) == Some(false))
        {
            return Some("The review request is no longer current".to_owned());
        }
    }
    None
}

pub(super) fn enrich_new_notifications(
    state: &mut MachineState,
    inputs: &PassInputs,
) -> Result<(), RunError> {
    let contexts = state
        .decisions()
        .iter()
        .filter(|decision| {
            decision.is_operator_notification() && decision.human_context().is_none()
        })
        .map(|decision| Ok((decision.id().clone(), context_for(state, inputs, decision)?)))
        .collect::<Result<Vec<_>, RunError>>()?;
    for (id, context) in contexts {
        state
            .set_decision_human_context(&id, context)
            .map_err(RunError::Store)?;
    }
    Ok(())
}

fn context_for(
    state: &MachineState,
    inputs: &PassInputs,
    decision: &DecisionRecord,
) -> Result<HumanDecisionContext, RunError> {
    let bound = state.planning().executions.iter().find(|(work, execution)| {
        if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR {
            super::dispatch::matches_finished_without_pr_alert(state, work, execution, decision)
        } else {
            decision.event_ids().iter().any(|event| matches!(
                event, EventId::Herdr { terminal_id, .. } if terminal_id.as_str() == execution.terminal_id
            ))
        }
    });
    let question = decision
        .human_context()
        .and_then(|context| context.question.clone())
        .or_else(|| {
            bound
                .and_then(|(_, execution)| DecisionId::parse(&execution.decision_id).ok())
                .and_then(|id| state.find_decision(&id))
                .and_then(DecisionRecord::human_context)
                .and_then(|context| context.question.clone())
        });
    let work_id = decision
        .event_ids()
        .iter()
        .find_map(|event| event_pr(event).map(ToString::to_string))
        .or_else(|| bound.map(|(work, _)| work.clone()))
        .or_else(|| {
            decision
                .human_context()
                .map(|context| context.work_id.to_string())
        })
        .or_else(|| {
            decision
                .event_ids()
                .iter()
                .find_map(|event| work_from_event(state, inputs, event))
        })
        .ok_or(RunError::InvalidConfig {
            reason: "human decision lacks a work identity",
        })?;
    Ok(HumanDecisionContext {
        work_id: text(work_id)?,
        question,
    })
}

const fn event_pr(event: &EventId) -> Option<&agent_supervisor_domain::PullRequestKey> {
    match event {
        EventId::PullRequestHead { pr, .. }
        | EventId::CiRun { pr, .. }
        | EventId::Review { pr, .. }
        | EventId::Comment { pr, .. }
        | EventId::Task { pr, .. } => Some(pr),
        EventId::Ticket { .. } | EventId::TicketComment { .. } | EventId::Herdr { .. } => None,
    }
}

fn work_from_event(state: &MachineState, inputs: &PassInputs, event: &EventId) -> Option<String> {
    match event {
        EventId::Ticket {
            tracker, ticket_id, ..
        }
        | EventId::TicketComment {
            tracker, ticket_id, ..
        } => find_ticket(state.adapters(), *tracker, ticket_id)
            .map(|ticket| ticket.key().to_string())
            .or_else(|| {
                [AdapterId::Github, AdapterId::Gitlab, AdapterId::Linear]
                    .into_iter()
                    .find_map(|adapter| {
                        state
                            .adapter_memory(adapter)?
                            .events
                            .get(event)?
                            .as_ref()
                            .map(ToString::to_string)
                    })
            })
            .or_else(|| Some(format!("{tracker}:{ticket_id}"))),
        EventId::Herdr { terminal_id, .. } => inputs
            .herdr_snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id() == terminal_id)
            .and_then(|agent| agent.issue_key())
            .map(ToString::to_string)
            .or_else(|| Some(format!("session:{terminal_id}"))),
        EventId::PullRequestHead { .. }
        | EventId::CiRun { .. }
        | EventId::Review { .. }
        | EventId::Comment { .. }
        | EventId::Task { .. } => None,
    }
}

pub use agent_output::redact_question;

pub(super) fn blocks_ticket_restart(
    state: &MachineState,
    decision: &DecisionRecord,
    work: &str,
    event: &EventId,
    terminal: Option<&str>,
) -> bool {
    use agent_supervisor_store::store::DecisionStatus;
    let question = decision
        .human_context()
        .is_some_and(|context| context.question.is_some());
    let routine_alert = matches!(
        decision.kind().as_str(),
        "finished_without_pr" | "review_requested" | "ci_intervention"
    );
    let blocking = decision.status() == DecisionStatus::AwaitingHuman
        && (!routine_alert || question)
        || decision.status().is_active()
            && (question
                || matches!(
                    decision.kind().as_str(),
                    "agent_question" | "declared_blocked"
                ));
    blocking && (
        decision.human_context().is_some_and(|context| context.work_id.as_str() == work)
        || decision.event_ids().iter().any(|other|
            crate::control::work_key(other) == crate::control::work_key(event)
                || matches!(other, EventId::Herdr { terminal_id, .. } if terminal == Some(terminal_id.as_str()))
                || event_pr(other).is_some_and(|pr| super::planning::pr_work_id(&pr.to_string(), state) == work))
    )
}

fn text(message: impl Into<String>) -> Result<NonEmptyText, RunError> {
    NonEmptyText::parse(message).map_err(RunError::Validation)
}
