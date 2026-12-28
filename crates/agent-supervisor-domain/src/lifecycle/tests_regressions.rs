use std::{error::Error, num::NonZeroU64};

use crate::{
    AgentStatus, CoordinatorId, Forge, HerdrId, NonEmptyText, PullRequestKey, PullRequestNumber,
    RepositoryId, TicketState, Timestamp,
};

use super::{
    ActiveIntention, BatchBudget, BatchWorkItem, EpochPullRequest, FencingToken, IdempotencyKey,
    IntentionKind, NoOpReason, Observation, ObservedCheckout, ObservedPullRequest,
    ObservedPullRequestState, ObservedSession, ObservedTicket, OwnershipLease,
    PublishedPullRequest, PullRequestLifecycle, ReconcileContext, SessionLifecycle,
    WorkItemCommand, WorkItemEpoch, WorkItemId, WorkItemLifecycle, WorkItemObservations,
    WorkItemOutcome, reconcile, reconcile_batch,
    test_support::{ready_observations, sha, ts, work_item},
};

fn build_published_pr_observations(
    id: &WorkItemId,
    terminal_id: &HerdrId,
    now: &Timestamp,
    completion_seq: u64,
    checkout: ObservedCheckout,
) -> Result<(PublishedPullRequest, WorkItemObservations), Box<dyn Error>> {
    let pr = PublishedPullRequest::for_work_item(
        id,
        PullRequestNumber::new(11)?,
        sha('a')?,
        Some(NonEmptyText::parse("issue-1-workflow")?),
    );
    let obs = WorkItemObservations {
        ticket: Observation::fresh(
            ObservedTicket {
                state: TicketState::parse("open")?,
                assigned_to_supervisor: true,
            },
            now.clone(),
        ),
        pull_request: Observation::fresh(
            ObservedPullRequest::Present(EpochPullRequest::new(
                pr.key().clone(),
                id.epoch(),
                ObservedPullRequestState::Open {
                    is_draft: false,
                    head_sha: sha('a')?,
                },
                Some(NonEmptyText::parse("issue-1-workflow")?),
            )),
            now.clone(),
        ),
        session: Observation::fresh(
            ObservedSession::Live {
                terminal_id: terminal_id.clone(),
                session_id: None,
                status: AgentStatus::Idle,
                completion_seq: Some(completion_seq),
            },
            now.clone(),
        ),
        checkout: Observation::fresh(checkout, now.clone()),
    };
    Ok((pr, obs))
}

#[test]
fn issue_327_completion_pending_holds_capacity_slot_until_confirmed() -> Result<(), Box<dyn Error>>
{
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let t2 = ts("2026-12-28T10:05:00Z")?;
    let term1 = HerdrId::parse("term-1")?;

    let id1 = work_item("acme-corp/service", "1", 1)?;
    let id2 = work_item("acme-corp/service", "2", 1)?;
    let mut item1 = WorkItemLifecycle::new(id1.clone());
    let item2 = WorkItemLifecycle::new(id2.clone());

    let clean_checkout = ObservedCheckout::CleanOnExpectedBranch {
        branch: NonEmptyText::parse("issue-1-workflow")?,
        head_sha: sha('a')?,
    };
    let (pr1, obs1) = build_published_pr_observations(&id1, &term1, &t1, 4, clean_checkout)?;
    item1.set_pull_request(PullRequestLifecycle::Open {
        pr: pr1,
        is_draft: false,
    })?;
    item1.set_session(SessionLifecycle::CompletionPendingConfirmation {
        terminal_id: term1.clone(),
        completion_seq: 4,
        observed_at: t0,
    });
    assert!(item1.consumes_capacity());
    assert!(!item1.is_finished());

    let obs2 = ready_observations(&t1)?;
    let run_single_slot_pass = |first: &WorkItemLifecycle, now: Timestamp| {
        reconcile_batch(
            &[
                BatchWorkItem {
                    lifecycle: first,
                    observations: Ok(&obs1),
                },
                BatchWorkItem {
                    lifecycle: &item2,
                    observations: Ok(&obs2),
                },
            ],
            &BatchBudget {
                active_limit: 1,
                new_starts_per_pass: 1,
                now,
                completion_confirm_secs: 300,
            },
        )
    };
    assert_eq!(
        run_single_slot_pass(&item1, t1),
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: id1.clone(),
                command: WorkItemCommand::NoOp {
                    reason: NoOpReason::AwaitingCompletionConfirmation,
                },
            },
            WorkItemOutcome::Reconciled {
                work_item_id: id2.clone(),
                command: WorkItemCommand::NoOp {
                    reason: NoOpReason::CapacityExhausted,
                },
            },
        ]
    );

    item1.confirm_session_completion(&term1, 4, t2.clone())?;
    assert!(!item1.consumes_capacity());
    assert!(item1.is_finished());

    assert_eq!(
        run_single_slot_pass(&item1, t2.clone()),
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: id1,
                command: WorkItemCommand::CleanupWorkspace {
                    terminal_id: term1.clone(),
                },
            },
            WorkItemOutcome::Reconciled {
                work_item_id: id2,
                command: WorkItemCommand::StartSession,
            },
        ]
    );

    let re_held = item1
        .session()
        .observe_live_turn(term1, None, AgentStatus::Idle, Some(5), t2);
    assert!(re_held.consumes_capacity());
    assert!(!re_held.is_finished());
    Ok(())
}

#[test]
fn issue_308_cleanup_waits_for_confirmation_clean_checkout_and_matching_seq()
-> Result<(), Box<dyn Error>> {
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t2 = ts("2026-12-28T10:05:00Z")?;
    let term1 = HerdrId::parse("term-1")?;
    let id1 = work_item("acme-corp/service", "1", 1)?;
    let mut item1 = WorkItemLifecycle::new(id1.clone());

    let clean_checkout = ObservedCheckout::CleanOnExpectedBranch {
        branch: NonEmptyText::parse("issue-1-workflow")?,
        head_sha: sha('a')?,
    };
    let (pr1, obs_clean) = build_published_pr_observations(&id1, &term1, &t2, 4, clean_checkout)?;
    item1.set_pull_request(PullRequestLifecycle::Open {
        pr: pr1,
        is_draft: false,
    })?;
    item1.set_session(SessionLifecycle::CompletionPendingConfirmation {
        terminal_id: term1.clone(),
        completion_seq: 4,
        observed_at: t0,
    });

    let ctx = ReconcileContext {
        now: t2.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    assert_eq!(
        reconcile(&item1, &obs_clean, &ctx),
        WorkItemCommand::ConfirmSessionCompletion {
            terminal_id: term1.clone(),
            completion_seq: 4,
        }
    );

    item1.confirm_session_completion(&term1, 4, t2.clone())?;
    let (_, obs_dirty) = build_published_pr_observations(
        &id1,
        &term1,
        &t2,
        4,
        ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-1-workflow")?,
        },
    )?;
    assert_eq!(
        reconcile(&item1, &obs_dirty, &ctx),
        WorkItemCommand::NoOp {
            reason: NoOpReason::UnpublishedWorkPresent,
        }
    );

    let (_, obs_newer_seq) = build_published_pr_observations(
        &id1,
        &term1,
        &t2,
        5,
        ObservedCheckout::CleanOnExpectedBranch {
            branch: NonEmptyText::parse("issue-1-workflow")?,
            head_sha: sha('a')?,
        },
    )?;
    assert_eq!(
        reconcile(&item1, &obs_newer_seq, &ctx),
        WorkItemCommand::NoOp {
            reason: NoOpReason::AwaitingCompletionConfirmation,
        }
    );
    Ok(())
}

#[test]
fn reference_path_and_validation_boundaries() -> Result<(), Box<dyn Error>> {
    assert!(WorkItemEpoch::new(0).is_err());
    assert!(FencingToken::new(0).is_err());
    assert!(IdempotencyKey::parse("").is_err());
    assert!(IdempotencyKey::parse("bad key with space").is_err());
    assert!(
        OwnershipLease::new(
            CoordinatorId::parse("sup-a")?,
            FencingToken::new(1)?,
            ts("2026-12-28T10:05:00Z")?,
            ts("2026-12-28T10:05:00Z")?,
        )
        .is_err()
    );

    let t0 = ts("2026-12-28T10:00:00Z")?;
    let id = work_item("acme/app", "303", 1)?;
    let mut lifecycle = WorkItemLifecycle::new(id.clone());
    let obs = ready_observations(&t0)?;
    let ctx = ReconcileContext {
        now: t0.clone(),
        has_capacity: true,
        completion_confirm_secs: 300,
    };
    assert_eq!(
        reconcile(&lifecycle, &obs, &ctx),
        WorkItemCommand::StartSession
    );

    let token = FencingToken::new(1)?;
    let key = IdempotencyKey::derive(&id, IntentionKind::StartSession, NonZeroU64::MIN);
    lifecycle.register_intention(ActiveIntention::new_pending(
        key,
        IntentionKind::StartSession,
        OwnershipLease::new(
            CoordinatorId::parse("sup-a")?,
            token,
            t0.clone(),
            ts("2026-12-28T10:10:00Z")?,
        )?,
        t0.clone(),
    ))?;
    lifecycle.mark_intention_dispatched(token, ts("2026-12-28T10:00:02Z")?)?;
    lifecycle.confirm_intention(token, ts("2026-12-28T10:00:05Z")?)?;
    lifecycle.clear_confirmed_intention(token)?;
    lifecycle.set_session(SessionLifecycle::Active {
        terminal_id: HerdrId::parse("term-303")?,
        session_id: None,
        last_completion_seq: None,
    });
    assert!(lifecycle.consumes_capacity());

    let encoded = serde_json::to_string(&lifecycle)?;
    let decoded: WorkItemLifecycle = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, lifecycle);

    let pr_key = PullRequestKey::new(
        Forge::Github,
        RepositoryId::parse("acme/app")?,
        PullRequestNumber::new(330)?,
    );
    let mut future_obs = ready_observations(&t0)?;
    future_obs.pull_request = Observation::fresh(
        ObservedPullRequest::Present(EpochPullRequest::new(
            pr_key,
            WorkItemEpoch::new(2)?,
            ObservedPullRequestState::Open {
                is_draft: false,
                head_sha: sha('f')?,
            },
            None,
        )),
        t0,
    );
    assert!(reconcile(&lifecycle, &future_obs, &ctx).is_suspended());
    Ok(())
}
