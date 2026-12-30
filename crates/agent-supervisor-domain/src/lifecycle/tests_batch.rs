use std::error::Error;

use crate::{Forge, NonEmptyText, RepositoryId};

use super::{
    BatchBudget, BatchWorkItem, EscalationQuestion, EscalationReason, LifecycleError, NoOpReason,
    Observation, ObservedCheckout, Repository, WorkItemCommand, WorkItemLifecycle, WorkItemOutcome,
    reconcile_batch,
    test_support::{ready_observations, sha, ts, work_item},
};

#[test]
fn issue_321_stale_checkout_escalates_and_does_not_starve_lower_priority_work()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T11:00:00Z")?;
    let id_high = work_item("acme-corp/service", "ENG-42", 1)?;
    let id_low = work_item("acme-corp/other", "12", 1)?;
    let mut high = WorkItemLifecycle::new(id_high.clone());
    let low = WorkItemLifecycle::new(id_low.clone());

    let mut obs_stale = ready_observations(&now)?;
    obs_stale.checkout = Observation::fresh(
        ObservedCheckout::StaleHead {
            branch: NonEmptyText::parse("ENG-42-workflow")?,
            expected_head: sha('b')?,
            local_head: sha('a')?,
        },
        now.clone(),
    );
    let obs_low = ready_observations(&now)?;

    let budget = BatchBudget {
        active_limit: 2,
        now: now.clone(),
        completion_confirm_secs: 300,
    };
    let pass1 = reconcile_batch(
        &[
            BatchWorkItem {
                lifecycle: &high,
                observations: Ok(&obs_stale),
            },
            BatchWorkItem {
                lifecycle: &low,
                observations: Ok(&obs_low),
            },
        ],
        &budget,
    );
    let expected_reason = EscalationReason::StaleWorktreeCheckout {
        expected_head: sha('b')?,
        local_head: sha('a')?,
    };
    let expected_question = EscalationQuestion::ConfirmWorktreeReset {
        expected_head: sha('b')?,
        local_head: sha('a')?,
    };
    assert_eq!(
        pass1,
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: id_high.clone(),
                command: WorkItemCommand::EscalateToHuman {
                    reason: expected_reason.clone(),
                    question: expected_question.clone(),
                },
            },
            WorkItemOutcome::Reconciled {
                work_item_id: id_low.clone(),
                command: WorkItemCommand::StartSession,
            },
        ]
    );

    high.escalate_to_human(expected_reason.clone(), expected_question.clone(), now);
    let pass2 = reconcile_batch(
        &[
            BatchWorkItem {
                lifecycle: &high,
                observations: Ok(&obs_stale),
            },
            BatchWorkItem {
                lifecycle: &low,
                observations: Ok(&obs_low),
            },
        ],
        &budget,
    );
    assert_eq!(
        pass2,
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: id_high,
                command: WorkItemCommand::AwaitHuman {
                    reason: expected_reason,
                    question: expected_question,
                },
            },
            WorkItemOutcome::Reconciled {
                work_item_id: id_low,
                command: WorkItemCommand::StartSession,
            },
        ]
    );
    Ok(())
}

#[test]
fn issue_323_worktree_conflict_and_item_error_are_isolated_to_that_work_item()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T12:00:00Z")?;
    let id_41 = work_item("acme/demo", "DEMO-41", 1)?;
    let id_42 = work_item("acme/demo", "DEMO-42", 1)?;
    let item_41 = WorkItemLifecycle::new(id_41.clone());
    let item_42 = WorkItemLifecycle::new(id_42.clone());

    let mut obs_41 = ready_observations(&now)?;
    obs_41.checkout = Observation::fresh(
        ObservedCheckout::BranchConflict {
            expected_branch: NonEmptyText::parse("DEMO-41-workflow")?,
            actual_branch: NonEmptyText::parse("fix/demo-41-follow-up")?,
        },
        now.clone(),
    );
    let obs_42 = ready_observations(&now)?;
    let budget = BatchBudget {
        active_limit: 2,
        now,
        completion_confirm_secs: 300,
    };

    let conflict_outcomes = reconcile_batch(
        &[
            BatchWorkItem {
                lifecycle: &item_41,
                observations: Ok(&obs_41),
            },
            BatchWorkItem {
                lifecycle: &item_42,
                observations: Ok(&obs_42),
            },
        ],
        &budget,
    );
    assert_eq!(
        conflict_outcomes,
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: id_41.clone(),
                command: WorkItemCommand::EscalateToHuman {
                    reason: EscalationReason::WorktreeBranchConflict {
                        expected_branch: NonEmptyText::parse("DEMO-41-workflow")?,
                        actual_branch: NonEmptyText::parse("fix/demo-41-follow-up")?,
                    },
                    question: EscalationQuestion::ResolveBranchConflict {
                        expected_branch: NonEmptyText::parse("DEMO-41-workflow")?,
                        actual_branch: NonEmptyText::parse("fix/demo-41-follow-up")?,
                    },
                },
            },
            WorkItemOutcome::Reconciled {
                work_item_id: id_42.clone(),
                command: WorkItemCommand::StartSession,
            },
        ]
    );

    let isolated_error = LifecycleError::RepositoryMismatch {
        expected: Repository::new(Forge::Github, RepositoryId::parse("acme/demo")?),
        observed: Repository::new(Forge::Github, RepositoryId::parse("other/demo")?),
    };
    let error_outcomes = reconcile_batch(
        &[
            BatchWorkItem {
                lifecycle: &item_41,
                observations: Err(isolated_error.clone()),
            },
            BatchWorkItem {
                lifecycle: &item_42,
                observations: Ok(&obs_42),
            },
        ],
        &budget,
    );
    assert_eq!(
        error_outcomes,
        vec![
            WorkItemOutcome::Failed {
                work_item_id: id_41,
                error: isolated_error,
            },
            WorkItemOutcome::Reconciled {
                work_item_id: id_42,
                command: WorkItemCommand::StartSession,
            },
        ]
    );
    Ok(())
}

#[test]
fn three_eligible_items_with_three_free_slots_start_in_one_pass_and_enforce_active_limit()
-> Result<(), Box<dyn Error>> {
    let now = ts("2026-12-28T13:00:00Z")?;
    let ids = [
        work_item("acme-corp/service", "1", 1)?,
        work_item("acme-corp/service", "2", 1)?,
        work_item("acme-corp/service", "3", 1)?,
        work_item("acme-corp/service", "4", 1)?,
    ];
    let lifecycles: Vec<_> = ids.iter().cloned().map(WorkItemLifecycle::new).collect();
    let obs = ready_observations(&now)?;
    let budget = BatchBudget {
        active_limit: 3,
        now,
        completion_confirm_secs: 300,
    };

    let three_items: Vec<_> = lifecycles
        .iter()
        .take(3)
        .map(|lifecycle| BatchWorkItem {
            lifecycle,
            observations: Ok(&obs),
        })
        .collect();
    assert_eq!(
        reconcile_batch(&three_items, &budget),
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: ids[0].clone(),
                command: WorkItemCommand::StartSession,
            },
            WorkItemOutcome::Reconciled {
                work_item_id: ids[1].clone(),
                command: WorkItemCommand::StartSession,
            },
            WorkItemOutcome::Reconciled {
                work_item_id: ids[2].clone(),
                command: WorkItemCommand::StartSession,
            },
        ]
    );

    let four_items: Vec<_> = lifecycles
        .iter()
        .map(|lifecycle| BatchWorkItem {
            lifecycle,
            observations: Ok(&obs),
        })
        .collect();
    assert_eq!(
        reconcile_batch(&four_items, &budget),
        vec![
            WorkItemOutcome::Reconciled {
                work_item_id: ids[0].clone(),
                command: WorkItemCommand::StartSession,
            },
            WorkItemOutcome::Reconciled {
                work_item_id: ids[1].clone(),
                command: WorkItemCommand::StartSession,
            },
            WorkItemOutcome::Reconciled {
                work_item_id: ids[2].clone(),
                command: WorkItemCommand::StartSession,
            },
            WorkItemOutcome::Reconciled {
                work_item_id: ids[3].clone(),
                command: WorkItemCommand::NoOp {
                    reason: NoOpReason::CapacityExhausted,
                },
            },
        ]
    );
    Ok(())
}
