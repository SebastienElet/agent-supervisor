use std::{fs, time::Duration};

use agent_supervisor_domain::{
    NonEmptyText,
    lifecycle::{EscalationReason, Observation, ObservedCheckout, WorkItemCommand},
};
use agent_supervisor_process::git::SystemGitAdapter;
use agent_supervisor_runtime::lifecycle::{
    BatchItemInput, CheckoutInspection, CheckoutInspector, ExecutedItemOutcome,
    GitCheckoutInspector, execute_github_lifecycle_batch, inspect_git_checkout,
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::{
    REPO, RecordingPort, TestResult, acquire_lock, init_git_repo_with_worktree, live_store,
    pass_config, ready_observations, sha, temp_root, ts, work_item,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises real git checkout pre-validation plus two-pass escalation without starvation"
)]
fn issue_321_prevalidates_stale_and_dirty_checkout_before_herdr_and_escalates_without_starvation()
-> TestResult {
    let dir = temp_root("issue-321")?;
    let repo_root = dir.join("repo");
    let wt_dir = dir.join("wt-41");
    let local_head = init_git_repo_with_worktree(&repo_root, "issue-41-workflow", &wt_dir)?;
    let expected_head = sha('b')?;

    let id_stale = work_item(REPO, "41", 1)?;
    let id_ready = work_item(REPO, "42", 1)?;
    let git = SystemGitAdapter {
        timeout: Duration::from_secs(5),
    };

    let inspected_stale = inspect_git_checkout(
        &git,
        &repo_root,
        &[],
        &id_stale,
        "issue-41-workflow",
        Some(&expected_head),
    );
    assert_eq!(
        inspected_stale,
        CheckoutInspection::Complete(ObservedCheckout::StaleHead {
            branch: NonEmptyText::parse("issue-41-workflow")?,
            expected_head: expected_head.clone(),
            local_head,
        })
    );

    fs::write(wt_dir.join("dirty.txt"), "uncommitted\n")?;
    let inspected_dirty = inspect_git_checkout(
        &git,
        &repo_root,
        &[],
        &id_stale,
        "issue-41-workflow",
        Some(&expected_head),
    );
    assert_eq!(
        inspected_dirty,
        CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-41-workflow")?,
        })
    );

    let store = live_store(&dir);
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T11:00:00Z")?;
    let t1 = ts("2026-12-28T11:05:00Z")?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let config = pass_config(2, 1)?;
    let port = RecordingPort::default();

    let mut obs_stale = ready_observations(&t0)?;
    obs_stale.checkout = Observation::fresh(
        ObservedCheckout::StaleHead {
            branch: NonEmptyText::parse("issue-41-workflow")?,
            expected_head,
            local_head: sha('a')?,
        },
        t0.clone(),
    );
    let obs_ready = ready_observations(&t0)?;

    let pass1 = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id_stale.clone(), Ok(obs_stale.clone())),
            BatchItemInput::new(id_ready.clone(), Ok(obs_ready)),
        ],
        &port,
        &config,
        &t0,
    )?;
    assert_eq!(port.launch_calls.borrow().len(), 1);
    assert_eq!(
        port.launch_calls
            .borrow()
            .first()
            .map(|call| &call.work_item_id),
        Some(&id_ready)
    );
    assert!(matches!(
        pass1.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::EscalateToHuman {
                reason: EscalationReason::StaleWorktreeCheckout { .. },
                ..
            },
            external_effect_attempted: false,
            ..
        }) if work_item_id == &id_stale
    ));
    assert!(matches!(
        pass1.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_ready
    ));

    let id_third = work_item(REPO, "43", 1)?;
    let pass2 = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(id_stale.clone(), Ok(obs_stale)),
            BatchItemInput::new(id_third.clone(), Ok(ready_observations(&t1)?)),
        ],
        &port,
        &config,
        &t1,
    )?;
    lock.release()?;
    assert!(matches!(
        pass2.outcomes.first(),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::AwaitHuman { .. },
            external_effect_attempted: false,
            ..
        }) if work_item_id == &id_stale
    ));
    assert!(matches!(
        pass2.outcomes.get(1),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_third
    ));

    let inspector = GitCheckoutInspector {
        git: &git,
        repo_root: &repo_root,
        active_worktrees: &[],
    };
    assert_eq!(
        inspector.inspect(&id_stale, "issue-41-workflow", Some(&sha('b')?)),
        CheckoutInspection::Complete(ObservedCheckout::DirtyUnpublishedWork {
            branch: NonEmptyText::parse("issue-41-workflow")?,
        })
    );
    Ok(())
}
