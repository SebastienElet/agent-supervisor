mod decisions;

use super::{
    aggregate::WorkItemLifecycle,
    command::{
        BatchBudget, BatchWorkItem, NoOpReason, SuspendReason, WorkItemCommand, WorkItemOutcome,
    },
    dimensions::{HumanEscalation, ObsolescenceProof, PullRequestLifecycle},
    identity::{Repository, WorkItemId},
    intention::IntentionState,
    observation::{Observation, ObservationCoverage, ObservationDimension, UnknownReason},
    snapshot::{
        ObservedCheckout, ObservedPullRequest, ObservedSession, ObservedTicket, ReconcileContext,
        WorkItemObservations,
    },
};

use decisions::{check_pull_request_and_cleanup, check_session_state, decide_launch};

#[must_use]
pub fn reconcile(
    lifecycle: &WorkItemLifecycle,
    observations: &WorkItemObservations,
    context: &ReconcileContext,
) -> WorkItemCommand {
    if let Some(suspend) = check_pull_request_identity(lifecycle.id(), &observations.pull_request) {
        return WorkItemCommand::Suspend { reason: suspend };
    }
    if let Some(cmd) = check_active_intention(lifecycle, observations) {
        return cmd;
    }
    let Some((ticket, observed_pr, session, checkout)) =
        require_complete_observations(observations)
    else {
        return WorkItemCommand::Suspend {
            reason: first_incomplete_reason(observations),
        };
    };
    let effective_pr = resolve_effective_pr(lifecycle, observed_pr);
    if let Some(cmd) = check_human_escalation(lifecycle, ticket, &effective_pr) {
        return cmd;
    }
    if let Some(cmd) = check_session_state(lifecycle, session, context) {
        return cmd;
    }
    if let Some(cmd) = check_pull_request_and_cleanup(lifecycle, &effective_pr, session, checkout) {
        return cmd;
    }
    decide_launch(lifecycle, ticket, checkout, context)
}

#[must_use]
pub fn reconcile_batch(items: &[BatchWorkItem<'_>], budget: &BatchBudget) -> Vec<WorkItemOutcome> {
    let used_active_slots = items
        .iter()
        .filter(|item| item.lifecycle.consumes_capacity())
        .count();
    let mut remaining_active = budget.active_limit.saturating_sub(used_active_slots);
    let mut remaining_starts = budget.new_starts_per_pass;
    let mut outcomes = Vec::with_capacity(items.len());

    for item in items {
        let work_item_id = item.lifecycle.id().clone();
        match &item.observations {
            Err(error) => {
                outcomes.push(WorkItemOutcome::Failed {
                    work_item_id,
                    error: error.clone(),
                });
            }
            Ok(observations) => {
                let context = ReconcileContext {
                    now: budget.now.clone(),
                    has_capacity: remaining_active > 0 && remaining_starts > 0,
                    completion_confirm_secs: budget.completion_confirm_secs,
                };
                let command = reconcile(item.lifecycle, observations, &context);
                if command.consumes_start_budget() {
                    remaining_active = remaining_active.saturating_sub(1);
                    remaining_starts = remaining_starts.saturating_sub(1);
                }
                outcomes.push(WorkItemOutcome::Reconciled {
                    work_item_id,
                    command,
                });
            }
        }
    }
    outcomes
}

fn check_pull_request_identity(
    work_item: &WorkItemId,
    observed: &Observation<ObservedPullRequest>,
) -> Option<SuspendReason> {
    let ObservedPullRequest::Present(pr) = observed.known_value()? else {
        return None;
    };
    if !work_item.repository().matches_pull_request_key(pr.key()) {
        return Some(SuspendReason::RepositoryIdentityMismatch {
            expected: work_item.repository().clone(),
            observed: Repository::new(pr.key().forge(), pr.key().repository().clone()),
        });
    }
    if pr.epoch() > work_item.epoch() {
        return Some(SuspendReason::FutureEpochObserved {
            current: work_item.epoch(),
            observed: pr.epoch(),
        });
    }
    None
}

fn check_active_intention(
    lifecycle: &WorkItemLifecycle,
    observations: &WorkItemObservations,
) -> Option<WorkItemCommand> {
    let intention = lifecycle.active_intention()?;
    match intention.state() {
        IntentionState::Uncertain { .. } => Some(WorkItemCommand::ProbeUncertainIntention {
            idempotency_key: intention.idempotency_key().clone(),
            kind: intention.kind(),
            fencing_token: intention.fencing_token(),
        }),
        IntentionState::Dispatched { .. } => Some(WorkItemCommand::NoOp {
            reason: NoOpReason::IntentionInFlight {
                idempotency_key: intention.idempotency_key().clone(),
            },
        }),
        IntentionState::Pending { .. } => {
            if require_complete_observations(observations).is_none() {
                Some(WorkItemCommand::Suspend {
                    reason: first_incomplete_reason(observations),
                })
            } else {
                Some(WorkItemCommand::DispatchPendingIntention {
                    idempotency_key: intention.idempotency_key().clone(),
                    kind: intention.kind(),
                    fencing_token: intention.fencing_token(),
                })
            }
        }
        IntentionState::Confirmed { .. } => None,
    }
}

fn require_complete_observations(
    observations: &WorkItemObservations,
) -> Option<(
    &ObservedTicket,
    &ObservedPullRequest,
    &ObservedSession,
    &ObservedCheckout,
)> {
    let ticket = complete_value(&observations.ticket)?;
    let pull_request = complete_value(&observations.pull_request)?;
    let session = complete_value(&observations.session)?;
    let checkout = complete_value(&observations.checkout)?;
    Some((ticket, pull_request, session, checkout))
}

const fn complete_value<T>(observation: &Observation<T>) -> Option<&T> {
    match observation {
        Observation::Fresh { value, .. }
        | Observation::Retained {
            value,
            coverage: ObservationCoverage::Complete,
            ..
        } => Some(value),
        Observation::Retained {
            coverage: ObservationCoverage::Partial { .. },
            ..
        }
        | Observation::Unknown { .. } => None,
    }
}

fn incomplete_reason<T>(
    dimension: ObservationDimension,
    observation: &Observation<T>,
) -> Option<SuspendReason> {
    match observation {
        Observation::Fresh { .. }
        | Observation::Retained {
            coverage: ObservationCoverage::Complete,
            ..
        } => None,
        Observation::Retained {
            observed_at,
            coverage: ObservationCoverage::Partial { scope },
            ..
        } => Some(SuspendReason::PartialRetainedObservation {
            dimension,
            observed_at: observed_at.clone(),
            scope: scope.clone(),
        }),
        Observation::Unknown { reason } => Some(SuspendReason::UnknownObservation {
            dimension,
            reason: reason.clone(),
        }),
    }
}

fn first_incomplete_reason(observations: &WorkItemObservations) -> SuspendReason {
    incomplete_reason(ObservationDimension::Ticket, &observations.ticket)
        .or_else(|| {
            incomplete_reason(
                ObservationDimension::PullRequest,
                &observations.pull_request,
            )
        })
        .or_else(|| incomplete_reason(ObservationDimension::Session, &observations.session))
        .or_else(|| incomplete_reason(ObservationDimension::Checkout, &observations.checkout))
        .unwrap_or(SuspendReason::UnknownObservation {
            dimension: ObservationDimension::Ticket,
            reason: UnknownReason::Unobserved,
        })
}

fn resolve_effective_pr(
    lifecycle: &WorkItemLifecycle,
    observed: &ObservedPullRequest,
) -> PullRequestLifecycle {
    match observed {
        ObservedPullRequest::Present(pr) if pr.epoch() == lifecycle.id().epoch() => {
            pr.to_lifecycle()
        }
        ObservedPullRequest::None | ObservedPullRequest::Present(_) => {
            lifecycle.pull_request().clone()
        }
    }
}

fn check_human_escalation(
    lifecycle: &WorkItemLifecycle,
    ticket: &ObservedTicket,
    effective_pr: &PullRequestLifecycle,
) -> Option<WorkItemCommand> {
    let HumanEscalation::AwaitingHuman {
        reason, question, ..
    } = lifecycle.human_escalation()
    else {
        return None;
    };
    if !ticket.state.is_open_for_work() {
        return Some(WorkItemCommand::ResolveObsoleteEscalation {
            proof: ObsolescenceProof::TicketClosedInTracker {
                state: ticket.state.clone(),
            },
        });
    }
    if let PullRequestLifecycle::MergedInEpoch { pr, .. } = effective_pr {
        return Some(WorkItemCommand::ResolveObsoleteEscalation {
            proof: ObsolescenceProof::PullRequestMergedInEpoch {
                pr: pr.key().clone(),
            },
        });
    }
    Some(WorkItemCommand::AwaitHuman {
        reason: reason.clone(),
        question: question.clone(),
    })
}
