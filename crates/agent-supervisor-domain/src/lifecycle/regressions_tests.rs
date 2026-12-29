use std::error::Error;

use crate::{AgentStatus, HerdrId, NonEmptyText, Timestamp};

use super::{
    BatchBudget, BatchWorkItem, NoOpReason, ObservedCheckout, WorkItemCommand, WorkItemLifecycle,
    WorkItemOutcome, reconcile, reconcile_batch,
    test_support::{
        build_published_pr_observations, clean_branch_checkout, ready_observations, reconcile_ctx,
        setup_pending_completion, ts, work_item,
    },
};

#[test]
fn issue_327_completion_pending_holds_capacity_slot_until_confirmed() -> Result<(), Box<dyn Error>>
{
    let t0 = ts("2026-12-28T10:00:00Z")?;
    let t1 = ts("2026-12-28T10:01:00Z")?;
    let t2 = ts("2026-12-28T10:05:00Z")?;
    let term1 = HerdrId::parse("term-1")?;

    let id1 = work_item("acme-corp/service", "1", 1)?;
    let id2 = work_item("acme-corp/service", "2", 1)?;
    let item2 = WorkItemLifecycle::new(id2.clone());
    let (mut item1, obs1) = setup_pending_completion(&id1, &term1, t0, &t1, 4)?;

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
    let (mut item1, obs_clean) = setup_pending_completion(&id1, &term1, t0, &t2, 4)?;

    let ctx = reconcile_ctx(t2.clone());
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
        clean_branch_checkout("issue-1-workflow", 'a')?,
    )?;
    assert_eq!(
        reconcile(&item1, &obs_newer_seq, &ctx),
        WorkItemCommand::NoOp {
            reason: NoOpReason::AwaitingCompletionConfirmation,
        }
    );
    Ok(())
}
