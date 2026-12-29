use crate::{AgentStatus, elapsed_seconds};

use super::super::{
    aggregate::WorkItemLifecycle,
    command::{NoOpReason, SuspendReason, WorkItemCommand},
    dimensions::{EscalationQuestion, EscalationReason, PullRequestLifecycle},
    observation::{ObservationDimension, UnknownReason},
    session::SessionLifecycle,
    snapshot::{ObservedCheckout, ObservedSession, ObservedTicket, ReconcileContext},
};

pub(super) fn check_session_state(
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

pub(super) fn check_pull_request_and_cleanup(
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

pub(super) fn decide_launch(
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
