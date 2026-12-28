use crate::{AgentStatus, elapsed_seconds};

use super::{
    aggregate::WorkItemLifecycle,
    command::{
        BatchBudget, BatchWorkItem, NoOpReason, SuspendReason, WorkItemCommand, WorkItemOutcome,
    },
    dimensions::{
        EscalationQuestion, EscalationReason, HumanEscalation, ObsolescenceProof,
        PullRequestLifecycle,
    },
    identity::{Repository, WorkItemId},
    intention::IntentionState,
    observation::{Observation, ObservationCoverage, ObservationDimension, UnknownReason},
    session::SessionLifecycle,
    snapshot::{
        ObservedCheckout, ObservedPullRequest, ObservedSession, ObservedTicket, ReconcileContext,
        WorkItemObservations,
    },
};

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

fn check_session_state(
    lifecycle: &WorkItemLifecycle,
    observed: &ObservedSession,
    context: &ReconcileContext,
) -> Option<WorkItemCommand> {
    if let ObservedSession::Live {
        terminal_id,
        status,
        ..
    } = observed
    {
        match status {
            AgentStatus::Unknown => {
                return Some(WorkItemCommand::Suspend {
                    reason: SuspendReason::UnknownObservation {
                        dimension: ObservationDimension::Session,
                        reason: UnknownReason::AgentStatusUnknown {
                            terminal_id: terminal_id.clone(),
                        },
                    },
                });
            }
            AgentStatus::Blocked => {
                return Some(WorkItemCommand::EscalateToHuman {
                    reason: EscalationReason::AgentBlocked {
                        terminal_id: terminal_id.clone(),
                    },
                    question: EscalationQuestion::UnblockAgent {
                        terminal_id: terminal_id.clone(),
                    },
                });
            }
            AgentStatus::Idle | AgentStatus::Working | AgentStatus::Done => {}
        }
    }

    match lifecycle.session() {
        SessionLifecycle::Starting { .. } | SessionLifecycle::Active { .. } => {
            Some(WorkItemCommand::NoOp {
                reason: NoOpReason::SessionActive,
            })
        }
        SessionLifecycle::CompletionPendingConfirmation {
            terminal_id,
            completion_seq,
            observed_at,
        } => {
            let still_matching_quiet = matches!(
                observed,
                ObservedSession::Live {
                    terminal_id: live_terminal,
                    status: AgentStatus::Idle | AgentStatus::Done,
                    completion_seq: Some(live_seq),
                    ..
                } if live_terminal == terminal_id && *live_seq == *completion_seq
            );
            let confirm_window_elapsed = elapsed_seconds(observed_at, &context.now)
                .is_some_and(|secs| secs >= context.completion_confirm_secs);
            if still_matching_quiet && confirm_window_elapsed {
                Some(WorkItemCommand::ConfirmSessionCompletion {
                    terminal_id: terminal_id.clone(),
                    completion_seq: *completion_seq,
                })
            } else {
                Some(WorkItemCommand::NoOp {
                    reason: NoOpReason::AwaitingCompletionConfirmation,
                })
            }
        }
        SessionLifecycle::CompletionConfirmed {
            terminal_id,
            completion_seq,
            ..
        } => {
            let invalidated = matches!(
                observed,
                ObservedSession::Live {
                    terminal_id: live_terminal,
                    status,
                    completion_seq: live_seq,
                    ..
                } if live_terminal == terminal_id
                    && (*status == AgentStatus::Working || *live_seq > Some(*completion_seq))
            );
            invalidated.then_some(WorkItemCommand::NoOp {
                reason: NoOpReason::AwaitingCompletionConfirmation,
            })
        }
        SessionLifecycle::None | SessionLifecycle::Lost { .. } => None,
    }
}

fn check_pull_request_and_cleanup(
    lifecycle: &WorkItemLifecycle,
    effective_pr: &PullRequestLifecycle,
    observed_session: &ObservedSession,
    checkout: &ObservedCheckout,
) -> Option<WorkItemCommand> {
    if !effective_pr.blocks_relaunch() {
        return None;
    }
    if effective_pr.is_ready_for_cleanup()
        && let SessionLifecycle::CompletionConfirmed { terminal_id, .. } = lifecycle.session()
        && matches!(observed_session, ObservedSession::Live { .. })
    {
        return Some(match checkout {
            ObservedCheckout::Absent | ObservedCheckout::CleanOnExpectedBranch { .. } => {
                WorkItemCommand::CleanupWorkspace {
                    terminal_id: terminal_id.clone(),
                }
            }
            ObservedCheckout::DirtyUnpublishedWork { .. } => WorkItemCommand::NoOp {
                reason: NoOpReason::UnpublishedWorkPresent,
            },
            ObservedCheckout::StaleHead { .. } | ObservedCheckout::BranchConflict { .. } => {
                escalate_checkout_conflict(checkout)
            }
        });
    }
    let reason = match effective_pr {
        PullRequestLifecycle::Open { .. } => NoOpReason::PullRequestAlreadyPublished,
        PullRequestLifecycle::MergedInEpoch { .. } | PullRequestLifecycle::ClosedInEpoch { .. } => {
            NoOpReason::PullRequestTerminalInEpoch
        }
        PullRequestLifecycle::None => return None,
    };
    Some(WorkItemCommand::NoOp { reason })
}

fn decide_launch(
    lifecycle: &WorkItemLifecycle,
    ticket: &ObservedTicket,
    checkout: &ObservedCheckout,
    context: &ReconcileContext,
) -> WorkItemCommand {
    if !ticket.state.is_open_for_work() || !ticket.assigned_to_supervisor {
        return WorkItemCommand::NoOp {
            reason: NoOpReason::TicketNotEligible,
        };
    }
    if !lifecycle.session().can_start_or_resume() {
        return WorkItemCommand::NoOp {
            reason: NoOpReason::SessionAlreadyFinished,
        };
    }
    match checkout {
        ObservedCheckout::StaleHead { .. }
        | ObservedCheckout::BranchConflict { .. }
        | ObservedCheckout::DirtyUnpublishedWork { .. } => escalate_checkout_conflict(checkout),
        ObservedCheckout::Absent | ObservedCheckout::CleanOnExpectedBranch { .. } => {
            if !context.has_capacity {
                return WorkItemCommand::NoOp {
                    reason: NoOpReason::CapacityExhausted,
                };
            }
            match lifecycle.session() {
                SessionLifecycle::None => WorkItemCommand::StartSession,
                SessionLifecycle::Lost { .. } => WorkItemCommand::ResumeSession,
                SessionLifecycle::Starting { .. }
                | SessionLifecycle::Active { .. }
                | SessionLifecycle::CompletionPendingConfirmation { .. }
                | SessionLifecycle::CompletionConfirmed { .. } => WorkItemCommand::NoOp {
                    reason: NoOpReason::SessionAlreadyFinished,
                },
            }
        }
    }
}

fn escalate_checkout_conflict(checkout: &ObservedCheckout) -> WorkItemCommand {
    match checkout {
        ObservedCheckout::StaleHead {
            expected_head,
            local_head,
            ..
        } => WorkItemCommand::EscalateToHuman {
            reason: EscalationReason::StaleWorktreeCheckout {
                expected_head: expected_head.clone(),
                local_head: local_head.clone(),
            },
            question: EscalationQuestion::ConfirmWorktreeReset {
                expected_head: expected_head.clone(),
                local_head: local_head.clone(),
            },
        },
        ObservedCheckout::BranchConflict {
            expected_branch,
            actual_branch,
        } => WorkItemCommand::EscalateToHuman {
            reason: EscalationReason::WorktreeBranchConflict {
                expected_branch: expected_branch.clone(),
                actual_branch: actual_branch.clone(),
            },
            question: EscalationQuestion::ResolveBranchConflict {
                expected_branch: expected_branch.clone(),
                actual_branch: actual_branch.clone(),
            },
        },
        ObservedCheckout::DirtyUnpublishedWork { branch } => WorkItemCommand::EscalateToHuman {
            reason: EscalationReason::UnpublishedWorkConflict {
                branch: branch.clone(),
            },
            question: EscalationQuestion::PreserveOrDiscardUnpublishedWork {
                branch: branch.clone(),
            },
        },
        ObservedCheckout::Absent | ObservedCheckout::CleanOnExpectedBranch { .. } => {
            WorkItemCommand::NoOp {
                reason: NoOpReason::TicketNotEligible,
            }
        }
    }
}
