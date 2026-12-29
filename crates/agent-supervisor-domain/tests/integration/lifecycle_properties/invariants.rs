use agent_supervisor_domain::{
    AgentStatus,
    lifecycle::{
        IntentionKind, IntentionState, NoOpReason, ObservedCheckout, ObservedPullRequest,
        ObservedSession, ObservedTicket, PullRequestLifecycle, SessionLifecycle, SuspendReason,
        WorkItemCommand, WorkItemId, WorkItemLifecycle, WorkItemObservations,
    },
};

pub(super) const fn has_incomplete(obs: &WorkItemObservations) -> bool {
    !obs.ticket.has_complete_coverage()
        || !obs.pull_request.has_complete_coverage()
        || !obs.session.has_complete_coverage()
        || !obs.checkout.has_complete_coverage()
}

pub(super) fn has_identity_mismatch(id: &WorkItemId, obs: &WorkItemObservations) -> bool {
    match obs.pull_request.known_value() {
        Some(ObservedPullRequest::Present(pr)) => {
            !id.repository().matches_pull_request_key(pr.key()) || pr.epoch() > id.epoch()
        }
        Some(ObservedPullRequest::None) | None => false,
    }
}

pub(super) fn effective_pr(
    lifecycle: &WorkItemLifecycle,
    obs: &WorkItemObservations,
) -> Option<PullRequestLifecycle> {
    if has_incomplete(obs) {
        return None;
    }
    match obs.pull_request.known_value()? {
        ObservedPullRequest::Present(pr) if pr.epoch() == lifecycle.id().epoch() => {
            Some(pr.to_lifecycle())
        }
        ObservedPullRequest::None | ObservedPullRequest::Present(_) => {
            Some(lifecycle.pull_request().clone())
        }
    }
}

pub(super) const fn is_bad_checkout(obs: &WorkItemObservations) -> bool {
    matches!(
        obs.checkout.known_value(),
        Some(
            ObservedCheckout::DirtyUnpublishedWork { .. }
                | ObservedCheckout::StaleHead { .. }
                | ObservedCheckout::BranchConflict { .. }
        )
    )
}

pub(super) const fn is_agent_unknown(obs: &WorkItemObservations) -> bool {
    matches!(
        obs.session.known_value(),
        Some(ObservedSession::Live {
            status: AgentStatus::Unknown,
            ..
        })
    )
}

pub(super) fn is_eligible_for_batch_start(
    lifecycle: &WorkItemLifecycle,
    obs: &WorkItemObservations,
) -> bool {
    lifecycle.can_start_or_resume()
        && !has_incomplete(obs)
        && !has_identity_mismatch(lifecycle.id(), obs)
        && !is_agent_unknown(obs)
        && !matches!(
            obs.session.known_value(),
            Some(ObservedSession::Live {
                status: AgentStatus::Blocked,
                ..
            })
        )
        && matches!(
            obs.ticket.known_value(),
            Some(ObservedTicket {
                state,
                assigned_to_supervisor: true,
            }) if state.is_open_for_work()
        )
        && !effective_pr(lifecycle, obs).is_some_and(|pr| pr.blocks_relaunch())
        && !is_bad_checkout(obs)
}

pub(super) fn assert_step_invariants(
    seed: u64,
    step: usize,
    lifecycle: &WorkItemLifecycle,
    obs: &WorkItemObservations,
    cmd: &WorkItemCommand,
) {
    let ctx = format!("seed={seed} step={step} id={} cmd={cmd:?}", lifecycle.id());
    if assert_identity_invariants(lifecycle, obs, cmd, &ctx) {
        return;
    }
    if assert_intention_invariants(lifecycle, cmd, &ctx) {
        return;
    }
    if has_incomplete(obs) {
        assert!(
            cmd.is_suspended() && !cmd.has_external_effect(),
            "incomplete observation must Suspend: {ctx}"
        );
        return;
    }
    assert_pr_escalation_and_cleanup_invariants(lifecycle, obs, cmd, &ctx);
}

fn assert_identity_invariants(
    lifecycle: &WorkItemLifecycle,
    obs: &WorkItemObservations,
    cmd: &WorkItemCommand,
    ctx: &str,
) -> bool {
    let Some(ObservedPullRequest::Present(pr)) = obs.pull_request.known_value() else {
        return false;
    };
    if !lifecycle
        .id()
        .repository()
        .matches_pull_request_key(pr.key())
    {
        assert!(
            matches!(
                cmd,
                WorkItemCommand::Suspend {
                    reason: SuspendReason::RepositoryIdentityMismatch { .. }
                }
            ),
            "expected RepositoryIdentityMismatch: {ctx}"
        );
        assert!(!cmd.has_external_effect(), "{ctx}");
        return true;
    }
    if pr.epoch() > lifecycle.id().epoch() {
        assert!(
            matches!(
                cmd,
                WorkItemCommand::Suspend {
                    reason: SuspendReason::FutureEpochObserved { .. }
                }
            ),
            "expected FutureEpochObserved: {ctx}"
        );
        assert!(!cmd.has_external_effect(), "{ctx}");
        return true;
    }
    false
}

fn assert_intention_invariants(
    lifecycle: &WorkItemLifecycle,
    cmd: &WorkItemCommand,
    ctx: &str,
) -> bool {
    let Some(intention) = lifecycle.active_intention() else {
        return false;
    };
    match intention.state() {
        IntentionState::Uncertain { .. } => {
            assert!(
                matches!(cmd, WorkItemCommand::ProbeUncertainIntention { .. }),
                "uncertain intention must require probe: {ctx}"
            );
            assert!(!cmd.has_external_effect(), "{ctx}");
            true
        }
        IntentionState::Dispatched { .. } => {
            assert!(
                matches!(
                    cmd,
                    WorkItemCommand::NoOp {
                        reason: NoOpReason::IntentionInFlight { .. }
                    }
                ),
                "dispatched intention must NoOp: {ctx}"
            );
            assert!(!cmd.has_external_effect(), "{ctx}");
            true
        }
        IntentionState::Pending { .. } | IntentionState::Confirmed { .. } => false,
    }
}

fn assert_pr_escalation_and_cleanup_invariants(
    lifecycle: &WorkItemLifecycle,
    obs: &WorkItemObservations,
    cmd: &WorkItemCommand,
    ctx: &str,
) {
    if is_agent_unknown(obs) {
        assert!(
            !cmd.has_external_effect(),
            "AgentStatus::Unknown external effect: {ctx}"
        );
        if !lifecycle.human_escalation().is_awaiting_human() {
            assert!(
                cmd.is_suspended(),
                "AgentStatus::Unknown must Suspend: {ctx}"
            );
        }
    }
    if lifecycle.pull_request().blocks_relaunch() {
        assert!(!lifecycle.can_start_or_resume(), "{ctx}");
    }
    if effective_pr(lifecycle, obs).is_some_and(|pr| pr.blocks_relaunch()) {
        assert!(
            !matches!(
                cmd,
                WorkItemCommand::StartSession
                    | WorkItemCommand::ResumeSession
                    | WorkItemCommand::DispatchPendingIntention {
                        kind: IntentionKind::StartSession | IntentionKind::ResumeSession,
                        ..
                    }
            ),
            "published PR must never relaunch: {ctx}"
        );
    }
    if lifecycle.human_escalation().is_awaiting_human() {
        assert!(
            !lifecycle.can_start_or_resume() && !lifecycle.consumes_start_budget(),
            "{ctx}"
        );
        assert!(!cmd.has_external_effect(), "escalation bypassed: {ctx}");
    }
    if is_bad_checkout(obs) {
        assert!(
            !cmd.has_external_effect(),
            "unsafe external effect on bad checkout: {ctx}"
        );
    }
    if matches!(
        lifecycle.session(),
        SessionLifecycle::CompletionPendingConfirmation { .. }
    ) {
        assert!(
            lifecycle.consumes_capacity() && !lifecycle.is_finished(),
            "{ctx}"
        );
        assert!(
            !matches!(cmd, WorkItemCommand::CleanupWorkspace { .. }),
            "{ctx}"
        );
    }
    if matches!(cmd, WorkItemCommand::CleanupWorkspace { .. }) {
        assert!(
            effective_pr(lifecycle, obs).is_some_and(|pr| pr.is_ready_for_cleanup()),
            "{ctx}"
        );
        assert!(lifecycle.is_finished(), "{ctx}");
        if let Some(ObservedSession::Live {
            status,
            completion_seq,
            ..
        }) = obs.session.known_value()
        {
            assert_ne!(*status, AgentStatus::Working, "{ctx}");
            if let Some(confirmed) = lifecycle.session().confirmed_completion_seq() {
                assert!(*completion_seq <= Some(confirmed), "{ctx}");
            }
        }
    }
}
