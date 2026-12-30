use agent_supervisor_domain::{AgentStatus, EventId, PullRequestState};
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState,
};

use crate::{
    plan::PlanPolicy,
    run::{
        KIND_CI_INTERVENTION, KIND_CLEANUP_REVISION_AMBIGUOUS, KIND_DECLARED_BLOCKED,
        KIND_FINISHED_WITHOUT_PR, PassInputs, ReevaluationOutcome, RunError,
    },
};

use super::{
    REVIEW_REQUESTED, awaits_review, context_for, is_stopped_direct_review, questions,
    review_withdrawal_verified, text,
};

const STOPPED_REVIEW_OBSOLETE_REASON: &str =
    "Direct review explicitly stopped and reviewer assignment withdrawn";

pub(in crate::run) fn is_inactive_pr_decision(decision: &DecisionRecord) -> bool {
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

pub(in crate::run) fn terminal_linear_stall(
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

pub(in crate::run) fn reconcile(
    state: &mut MachineState,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let mut ids = reconcile_stopped_direct_reviews(state, inputs, policy)?;
    let mut obsolete = Vec::new();
    let mut contexts = Vec::new();
    for decision in state.decisions() {
        let reason = decision_obsolete_reason(state, decision, inputs, policy);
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
    ids.extend(questions::auto_resolve_dependency_wait_questions(
        state,
        &inputs.now,
    )?);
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

fn reconcile_stopped_direct_reviews(
    state: &mut MachineState,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Result<Vec<DecisionId>, RunError> {
    let eligible: Vec<(DecisionId, EventId)> = state
        .decisions()
        .iter()
        .filter_map(|decision| {
            if !stopped_review_ready_to_reconcile(state, decision, inputs, policy) {
                return None;
            }
            let [event @ EventId::PullRequestHead { .. }] = decision.event_ids() else {
                return None;
            };
            Some((decision.id().clone(), event.clone()))
        })
        .collect();
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    let reason = text(STOPPED_REVIEW_OBSOLETE_REASON)?;
    let mut retired = Vec::new();
    for (id, event) in eligible {
        if state.active_decision(&id).is_some() {
            state
                .mark_decision_obsolete(&id, inputs.now.clone(), reason.clone())
                .map_err(RunError::Store)?;
            crate::run::reconcile::retire_obsoleted_execution(state, id.as_str());
            retired.push(id);
        }
        let question_ids: Vec<DecisionId> = state
            .decisions()
            .iter()
            .filter(|other| {
                other.kind().as_str() == questions::AGENT_QUESTION
                    && other.event_ids() == std::slice::from_ref(&event)
            })
            .map(|other| other.id().clone())
            .collect();
        for question_id in question_ids {
            if state.active_decision(&question_id).is_some() {
                state
                    .mark_decision_obsolete(&question_id, inputs.now.clone(), reason.clone())
                    .map_err(RunError::Store)?;
                retired.push(question_id);
            }
        }
    }
    Ok(retired)
}

fn stopped_review_ready_to_reconcile(
    state: &MachineState,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> bool {
    if decision.kind().as_str() != REVIEW_REQUESTED
        || decision.delivery_channel() != Some(DeliveryChannel::Direct)
    {
        return false;
    }
    let [event @ EventId::PullRequestHead { pr, .. }] = decision.event_ids() else {
        return false;
    };
    let Some(review) = state
        .planning()
        .direct_reviews
        .get(event)
        .filter(|review| !review.verdict_observed)
    else {
        return false;
    };
    let Some(stop) = review
        .stopped
        .as_ref()
        .filter(|stop| stop.decision_id == *decision.id())
    else {
        return false;
    };
    let terminal = stop.terminal_id.as_str();
    let cleanup = state.planning().session_cleanups.get(terminal);
    if !stopped_review_binding_intact(state, decision, pr, terminal, cleanup) {
        return false;
    }
    let launch = cleanup.and_then(|record| record.launch.as_ref());
    if !stopped_review_session_quiescent(&inputs.herdr_snapshot, &stop.terminal_id, launch) {
        return false;
    }
    let mut aliases = vec![review.reviewer.as_str()];
    if let Some(configured) = policy.requested_reviewer(pr.repository()) {
        aliases.push(configured);
    }
    let expected_branch = launch.map(|launch| launch.branch.as_str());
    inputs.adapter_results.iter().any(|adapter| {
        inputs
            .degraded
            .get(&adapter.adapter())
            .is_some_and(|scope| !scope.covers_pr(pr))
            && review_withdrawal_verified(adapter, pr, expected_branch, &aliases)
    })
}

fn stopped_review_binding_intact(
    state: &MachineState,
    decision: &DecisionRecord,
    pr: &agent_supervisor_domain::PullRequestKey,
    terminal: &str,
    cleanup: Option<&agent_supervisor_store::cleanup::SessionCleanup>,
) -> bool {
    let mut matching_execs = state
        .planning()
        .executions
        .iter()
        .filter(|(_, execution)| execution.decision_id == decision.id().as_str());
    if let Some((work_id, execution)) = matching_execs.next()
        && (matching_execs.next().is_some()
            || !execution.submitted
            || !execution.verified
            || execution.terminal_id != terminal
            || cleanup.is_some_and(|record| record.work_id != *work_id))
    {
        return false;
    }
    if state.planning().executions.values().any(|execution| {
        execution.terminal_id == terminal && execution.decision_id != decision.id().as_str()
    }) {
        return false;
    }
    if cleanup.is_some_and(|record| {
        record
            .retained
            .as_ref()
            .is_some_and(|retained| retained.decision_id != decision.id().as_str())
    }) {
        return false;
    }
    cleanup
        .and_then(|record| record.launch.as_ref())
        .is_none_or(|launch| {
            launch.forge == pr.forge()
                && launch
                    .repository
                    .as_str()
                    .eq_ignore_ascii_case(pr.repository().as_str())
        })
}

fn stopped_review_session_quiescent(
    herdr: &agent_supervisor_process::herdr::HerdrSnapshot,
    terminal_id: &agent_supervisor_domain::HerdrId,
    launch: Option<&agent_supervisor_store::cleanup::WorkspaceLaunch>,
) -> bool {
    let matching_agents: Vec<_> = herdr
        .agents()
        .iter()
        .filter(|agent| agent.terminal_id() == terminal_id)
        .collect();
    if matching_agents.len() > 1 {
        return false;
    }
    let [agent] = matching_agents.as_slice() else {
        return true;
    };
    let same_workspace_others = herdr.agents().iter().any(|other| {
        other.workspace_id() == agent.workspace_id() && other.terminal_id() != agent.terminal_id()
    });
    !herdr.is_workspace_unresolved(agent.workspace_id())
        && matches!(agent.status(), AgentStatus::Idle | AgentStatus::Done)
        && !same_workspace_others
        && launch.is_none_or(|launch| {
            agent.workspace_id() == &launch.workspace && agent.pane_id() == &launch.root_pane
        })
}

fn decision_obsolete_reason(
    state: &MachineState,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Option<String> {
    if is_inactive_pr_decision(decision) {
        return Some("Pull request inactivity does not require a human decision".to_owned());
    }
    if terminal_linear_stall(decision, inputs, policy) {
        return Some("The Linear ticket is no longer active".to_owned());
    }
    if matches!(
        decision.kind().as_str(),
        KIND_DECLARED_BLOCKED | questions::AGENT_QUESTION
    ) && questions::linked_work(decision, inputs)
        .is_some_and(|work| questions::work_has_ended(state, work, decision, inputs, policy))
    {
        return Some("The work item is no longer active".to_owned());
    }
    if decision.kind().as_str() == REVIEW_REQUESTED {
        return review_obsolete_reason(state, decision, inputs, policy);
    }
    if !matches!(
        decision.kind().as_str(),
        KIND_FINISHED_WITHOUT_PR | KIND_CI_INTERVENTION | KIND_CLEANUP_REVISION_AMBIGUOUS
    ) {
        return None;
    }
    if decision.kind().as_str() == KIND_CLEANUP_REVISION_AMBIGUOUS
        && let Some(work) = decision
            .human_context()
            .map(|context| context.work_id.as_str())
    {
        if crate::run::pr_links::has_open_linked_pr(state, work, policy) {
            return Some("An open pull request covers the work".to_owned());
        }
        if let Some(ticket) = state
            .adapters()
            .values()
            .flat_map(agent_supervisor_domain::AdapterResult::tickets)
            .find(|ticket| ticket.key().as_str() == work)
            && !matches!(
                crate::run::personal::classify_ticket_cleanup_block(state, &[], ticket),
                crate::run::personal::TicketCleanupBlock::LegacyAmbiguous { .. }
            )
        {
            return Some("Legacy cleanup ambiguity is no longer active".to_owned());
        }
    }
    if decision.kind().as_str() == KIND_FINISHED_WITHOUT_PR
        && decision.human_context().is_some_and(|context| {
            crate::run::pr_links::work_is_published(state, context.work_id.as_str(), policy)
        })
    {
        return Some("An open or merged pull request covers the work".to_owned());
    }
    inputs.degraded.iter().find_map(|(adapter, degraded)| {
        match crate::run::evaluate_pending_decision_with_herdr(
            decision,
            *adapter,
            degraded,
            state,
            &inputs.herdr_snapshot,
        ) {
            ReevaluationOutcome::Obsolete { reason } => Some(reason),
            ReevaluationOutcome::Justified | ReevaluationOutcome::DeferredDegraded => None,
        }
    })
}

fn review_obsolete_reason(
    state: &MachineState,
    decision: &DecisionRecord,
    inputs: &PassInputs,
    policy: &PlanPolicy,
) -> Option<String> {
    let [EventId::PullRequestHead { pr, head_sha }] = decision.event_ids() else {
        return Some("Review request lacks a pull request identity".to_owned());
    };
    if is_stopped_direct_review(state, decision) {
        return None;
    }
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
        let waiting_for_verdict = current.state() == PullRequestState::Open
            && !current.is_draft()
            && (crate::run::dispatch::is_delivered_direct_review(decision)
                && (decision.status() == DecisionStatus::Sent
                    || decision.has_unverified_direct_submission())
                || crate::run::dispatch::is_review_verdict_wait(decision)
                || crate::run::dispatch::is_review_overlap_wait(decision)
                || crate::run::dispatch::is_direct_review_continuation(state, decision));
        if current.head_sha() != head_sha
            || (!waiting_for_verdict && awaits_review(current, policy) == Some(false))
        {
            return Some("The review request is no longer current".to_owned());
        }
    }
    None
}
