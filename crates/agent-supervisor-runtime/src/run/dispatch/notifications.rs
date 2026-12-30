use std::collections::BTreeMap;

use agent_supervisor_domain::{NonEmptyText, PartialError};
use agent_supervisor_planning::wakeup::{WakeupGate, WakeupPolicy};
use agent_supervisor_process::route::Agent;
use agent_supervisor_store::store::{
    DecisionId, DecisionRecord, DecisionStatus, DeliveryChannel, MachineState, RunLock, RunMode,
};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{
        BlockedWebhookDelivery, FinishedWithoutPrAction, HerdrSource, RunError, WakeupBatch,
        WakeupDispatcher, WakeupOutcome,
        delivery::{group_webhook_targets, record_webhook_routes},
        evaluate_state_wakeup_gate,
    },
};

#[derive(Default)]
pub(in crate::run) struct NotificationDispatch {
    pub sent_decisions: Vec<DecisionId>,
    pub obsoleted_decisions: Vec<DecisionId>,
    pub webhook_deliveries: Vec<WebhookDelivery>,
    pub blocked_webhooks: Vec<BlockedWebhookDelivery>,
    pub partial_errors: Vec<PartialError>,
    pub wakeups: usize,
}

pub(in crate::run) fn is_notification(decision: &DecisionRecord) -> bool {
    decision.is_operator_notification()
}

#[expect(
    clippy::too_many_arguments,
    reason = "notification dispatch joins state, live Herdr recheck source, wakeup policy and dispatcher"
)]
pub(in crate::run) fn notify(
    lock: &RunLock,
    state: &mut MachineState,
    inputs: &crate::run::PassInputs,
    herdr_source: &dyn HerdrSource,
    dispatcher: &dyn WakeupDispatcher,
    policy: &WakeupPolicy,
    plan_policy: &PlanPolicy,
    eligible: &[DecisionRecord],
) -> Result<NotificationDispatch, RunError> {
    let herdr = &inputs.herdr_snapshot;
    let route = &inputs.route_decision;
    let now = &inputs.now;
    let mut summary = NotificationDispatch::default();
    super::ci::recheck_ci_interventions(
        lock,
        state,
        herdr,
        now,
        dispatcher,
        plan_policy,
        eligible,
        &mut summary,
    )?;
    if !matches!(
        evaluate_state_wakeup_gate(state, now, policy)?,
        WakeupGate::Allow { .. }
    ) {
        return Ok(summary);
    }
    if state.mode() == RunMode::DryRun && route.agent == Agent::None {
        return Ok(summary);
    }
    let mut decisions: Vec<_> = eligible
        .iter()
        .filter(|decision| {
            decision.status() == DecisionStatus::Pending
                && ((matches!(
                    decision.kind().as_str(),
                    "agent_question" | "declared_blocked"
                ) && !crate::run::human::is_inactive_pr_decision(decision)
                    && question_is_current(state, inputs, decision, plan_policy))
                    || (decision.kind().as_str() == "finished_without_pr"
                        && finished_without_pr_is_current(state, inputs, decision, plan_policy))
                    || (decision.kind().as_str() == crate::run::KIND_CLEANUP_REVISION_AMBIGUOUS
                        && cleanup_revision_ambiguous_is_current(state, decision, plan_policy)))
        })
        .cloned()
        .collect();
    if decisions.is_empty() {
        return Ok(summary);
    }
    decisions.sort_by_key(|decision| decision.kind().as_str() != "agent_question");
    let mut announced = std::collections::BTreeSet::new();
    decisions.retain(|decision| {
        let Some(context) = decision.human_context() else {
            return false;
        };
        announced.insert((
            decision.origin_context().cloned(),
            context.work_id.clone(),
            context.question.clone(),
        ))
    });
    if state.mode() == RunMode::Live {
        decisions = verify_live_notifications(
            lock,
            state,
            herdr,
            herdr_source,
            now,
            dispatcher,
            decisions,
            &mut summary,
        )?;
    }
    if decisions.is_empty() {
        return Ok(summary);
    }

    let grouped = group_webhook_targets(
        lock,
        state,
        herdr,
        now,
        dispatcher,
        &decisions,
        &mut summary.blocked_webhooks,
    )?;
    deliver_notification_groups(lock, state, now, route, dispatcher, grouped, &mut summary)?;
    Ok(summary)
}

#[expect(
    clippy::too_many_arguments,
    reason = "live notification verification rechecks finished alerts and Herdr-bound questions"
)]
fn verify_live_notifications(
    lock: &RunLock,
    state: &mut MachineState,
    herdr: &agent_supervisor_process::herdr::HerdrSnapshot,
    herdr_source: &dyn HerdrSource,
    now: &agent_supervisor_domain::Timestamp,
    dispatcher: &dyn WakeupDispatcher,
    decisions: Vec<DecisionRecord>,
    summary: &mut NotificationDispatch,
) -> Result<Vec<DecisionRecord>, RunError> {
    let needs_herdr_recheck = decisions.iter().any(|decision| {
        !matches!(
            decision.kind().as_str(),
            "finished_without_pr" | crate::run::KIND_CLEANUP_REVISION_AMBIGUOUS
        )
    });
    let fresh = if needs_herdr_recheck {
        Some(herdr_source.read_snapshot().map_err(RunError::Herdr)?)
    } else {
        None
    };
    let mut verified = Vec::new();
    let mut state_dirty = false;
    for decision in decisions {
        if decision.kind().as_str() == crate::run::KIND_CLEANUP_REVISION_AMBIGUOUS {
            verified.push(decision);
            continue;
        }
        if decision.kind().as_str() == "finished_without_pr" {
            match dispatcher.recheck_finished_without_pr(&decision, state, herdr_source)? {
                FinishedWithoutPrAction::Deliver => {
                    verified.push(decision);
                }
                FinishedWithoutPrAction::Obsolete { reason, .. } => {
                    state
                        .mark_decision_obsolete(
                            decision.id(),
                            now.clone(),
                            NonEmptyText::parse(reason).map_err(RunError::Validation)?,
                        )
                        .map_err(RunError::Store)?;
                    summary.obsoleted_decisions.push(decision.id().clone());
                    state_dirty = true;
                }
                FinishedWithoutPrAction::Suppress {
                    work_id,
                    reset_confirmation,
                } => {
                    if reset_confirmation
                        && let Some(work) = work_id
                        && let Some(execution) = state.planning_mut().executions.get_mut(&work)
                    {
                        execution.clear_completion_observation();
                        state_dirty = true;
                    }
                }
            }
            continue;
        }
        let Some(fresh) = fresh.as_ref() else {
            continue;
        };
        let Some(agent) = crate::run::human::linked_agent(state, fresh, &decision) else {
            continue;
        };
        let same_stop =
            crate::run::human::linked_agent(state, herdr, &decision).is_some_and(|previous| {
                previous.terminal_id() == agent.terminal_id()
                    && previous.state_change_seq() == agent.state_change_seq()
                    && previous.completion_seq() == agent.completion_seq()
            });
        if same_stop {
            verified.push(decision);
        }
    }
    if state_dirty {
        lock.save_state(state).map_err(RunError::Store)?;
    }
    Ok(verified)
}

fn deliver_notification_groups(
    lock: &RunLock,
    state: &mut MachineState,
    now: &agent_supervisor_domain::Timestamp,
    route: &agent_supervisor_process::route::RouteDecision,
    dispatcher: &dyn WakeupDispatcher,
    grouped: BTreeMap<crate::webhook::WebhookRouteTarget, Vec<DecisionRecord>>,
    summary: &mut NotificationDispatch,
) -> Result<(), RunError> {
    for (target, group_decisions) in grouped {
        let before_delivery = state.clone();
        let routed = if state.mode() == RunMode::Live {
            record_webhook_routes(state, &group_decisions, &target, dispatcher)?
        } else {
            group_decisions
        };
        for decision in &routed {
            state
                .mark_decision_sent_via(decision.id(), now.clone(), DeliveryChannel::Webhook)
                .map_err(RunError::Store)?;
        }
        lock.save_state(state).map_err(RunError::Store)?;
        let receipt = if state.mode() == RunMode::Live {
            let batch = WakeupBatch {
                evaluated_at: now.clone(),
                route: route.clone(),
                decisions: routed.clone(),
            };
            match dispatcher.dispatch_to_target(&target, &batch) {
                Ok((WakeupOutcome::Sent, receipt)) => receipt,
                Ok((WakeupOutcome::Skipped, _)) => {
                    *state = before_delivery;
                    lock.save_state(state).map_err(RunError::Store)?;
                    continue;
                }
                Err(error @ RunError::WebhookRejected { .. }) => {
                    *state = before_delivery;
                    lock.save_state(state).map_err(RunError::Store)?;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        summary
            .sent_decisions
            .extend(routed.iter().map(|decision| decision.id().clone()));
        summary.wakeups += 1;
        if let Some(receipt) = receipt {
            summary.webhook_deliveries.push(receipt);
        }
    }
    Ok(())
}

fn finished_without_pr_is_current(
    state: &MachineState,
    inputs: &crate::run::PassInputs,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    let Some(context) = decision.human_context() else {
        return false;
    };
    let work = context.work_id.as_str();
    if context.question.as_ref().is_some_and(|question| {
        crate::run::human::should_auto_resolve_wait_question(state, work, question.as_str())
    }) {
        return false;
    }
    let already_sent = decision
        .transitions()
        .iter()
        .any(|transition| transition.to() == DecisionStatus::Sent)
        || state
            .decisions()
            .iter()
            .chain(state.history())
            .any(|previous| {
                previous.id() != decision.id()
                    && previous.origin_context() == decision.origin_context()
                    && previous
                        .transitions()
                        .iter()
                        .any(|transition| transition.to() == DecisionStatus::Sent)
                    && if context.question.is_some() {
                        matches!(
                            previous.kind().as_str(),
                            "agent_question" | "declared_blocked" | "finished_without_pr"
                        ) && previous.human_context() == Some(context)
                    } else {
                        previous.kind().as_str() == "finished_without_pr"
                            && previous.event_ids() == decision.event_ids()
                            && previous
                                .human_context()
                                .is_some_and(|prev| prev.work_id == context.work_id)
                    }
            });
    !already_sent
        && !state.planning().ignored_work.contains(work)
        && !crate::run::human::work_has_ended(state, work, decision, inputs, policy)
}

fn cleanup_revision_ambiguous_is_current(
    state: &MachineState,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    let Some(context) = decision.human_context() else {
        return false;
    };
    let work = context.work_id.as_str();
    let already_sent = decision
        .transitions()
        .iter()
        .any(|transition| transition.to() == DecisionStatus::Sent)
        || state
            .decisions()
            .iter()
            .chain(state.history())
            .any(|previous| {
                previous.id() != decision.id()
                    && previous.kind().as_str() == crate::run::KIND_CLEANUP_REVISION_AMBIGUOUS
                    && previous.origin_context() == decision.origin_context()
                    && previous
                        .transitions()
                        .iter()
                        .any(|transition| transition.to() == DecisionStatus::Sent)
                    && previous
                        .human_context()
                        .is_some_and(|prev| prev.work_id == context.work_id)
            });
    let ticket_open = state
        .adapters()
        .values()
        .flat_map(agent_supervisor_domain::AdapterResult::tickets)
        .find(|ticket| ticket.key().as_str() == work)
        .is_some_and(|ticket| ticket.state().is_open_for_work() && !ticket.has_open_pull_request());
    !already_sent
        && ticket_open
        && !state.planning().ignored_work.contains(work)
        && !crate::run::pr_links::has_open_linked_pr(state, work, policy)
}

fn question_is_current(
    state: &MachineState,
    inputs: &crate::run::PassInputs,
    decision: &DecisionRecord,
    policy: &PlanPolicy,
) -> bool {
    let Some(context) = decision.human_context() else {
        return false;
    };
    let work = context.work_id.as_str();
    let Some(question) = context.question.as_ref() else {
        return false;
    };
    if crate::run::human::should_auto_resolve_wait_question(state, work, question.as_str()) {
        return false;
    }
    !decision
        .transitions()
        .iter()
        .any(|transition| transition.to() == DecisionStatus::Sent)
        && crate::run::human::linked_agent(state, &inputs.herdr_snapshot, decision).is_some()
        && !state.planning().ignored_work.contains(work)
        && !question_superseded_by_later_completion(state, decision, work)
        && !crate::run::human::work_has_ended(state, work, decision, inputs, policy)
        && !state
            .decisions()
            .iter()
            .chain(state.history())
            .any(|previous| {
                previous.id() != decision.id()
                    && matches!(
                        previous.kind().as_str(),
                        "agent_question" | "declared_blocked" | "finished_without_pr"
                    )
                    && previous.human_context() == Some(context)
                    && previous.origin_context() == decision.origin_context()
                    && previous
                        .transitions()
                        .iter()
                        .any(|transition| transition.to() == DecisionStatus::Sent)
            })
}

fn question_superseded_by_later_completion(
    state: &MachineState,
    decision: &DecisionRecord,
    work: &str,
) -> bool {
    let Some(execution) = state
        .planning()
        .executions
        .get(work)
        .filter(|execution| execution.submitted && execution.verified)
    else {
        return false;
    };
    let Some(completion) = execution.completion.as_ref() else {
        return false;
    };
    let from_this_launch = DecisionId::parse(&execution.decision_id)
        .ok()
        .and_then(|id| state.find_decision(&id))
        .is_none_or(|launch| {
            launch.created_at() <= decision.created_at()
                && launch.event_ids() == decision.event_ids()
        });
    from_this_launch && decision.created_at() < &completion.observed_at
}
