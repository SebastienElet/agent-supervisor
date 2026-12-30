use std::time::Duration;

use agent_supervisor_domain::{
    Forge, NonEmptyText, RepositoryId,
    lifecycle::{LifecycleError, Repository, WorkItemCommand},
};
use agent_supervisor_runtime::{
    lifecycle::{
        BatchItemInput, ExecutedItemOutcome, LaunchEffectOutcome, execute_github_lifecycle_batch,
        run_github_lifecycle_pass,
    },
    self_update::{SelfUpdateRunConfig, SelfUpdateStatus},
};
use agent_supervisor_store::store::{MachineState, RunMode};

use super::{
    MapCheckoutInspector, REPO, RecordingPort, StaticAdapter, StaticHerdr, TestResult,
    acquire_lock, github_issues_adapter, live_store, pass_config, pilot_fixtures::NoOpSelfUpdater,
    ready_observations, temp_root, trusted_policy, ts, work_item,
};

#[test]
fn issue_323_work_item_error_and_conflict_are_isolated_while_sibling_and_self_update_run()
-> TestResult {
    let dir = temp_root("issue-323")?;
    let store = live_store(&dir);
    let lock = acquire_lock(&store)?;
    let t0 = ts("2026-12-28T12:00:00Z")?;
    let t1 = ts("2026-12-28T12:05:00Z")?;
    let id_41 = work_item(REPO, "41", 1)?;
    let id_42 = work_item(REPO, "42", 1)?;
    let id_43 = work_item(REPO, "43", 1)?;
    let config = pass_config(3)?;
    let mut state = MachineState::empty(RunMode::Live, t0.clone());
    let port = RecordingPort::default();
    port.launch_results
        .borrow_mut()
        .push_back(LaunchEffectOutcome::FailedBeforeEffect {
            reason: NonEmptyText::parse("branch conflict on item 42")?,
        });

    let report = execute_github_lifecycle_batch(
        &lock,
        &mut state,
        &[
            BatchItemInput::new(
                id_41.clone(),
                Err(LifecycleError::RepositoryMismatch {
                    expected: Repository::new(Forge::Github, RepositoryId::parse(REPO)?),
                    observed: Repository::new(Forge::Github, RepositoryId::parse("other/repo")?),
                }),
            ),
            BatchItemInput::new(id_42.clone(), Ok(ready_observations(&t0)?)),
            BatchItemInput::new(id_43.clone(), Ok(ready_observations(&t0)?)),
        ],
        &port,
        &config,
        &t0,
    )?;
    lock.release()?;

    assert!(matches!(
        report.outcomes.first(),
        Some(ExecutedItemOutcome::Failed { work_item_id, .. }) if work_item_id == &id_41
    ));
    assert!(matches!(
        report.outcomes.get(1),
        Some(ExecutedItemOutcome::Failed { work_item_id, .. }) if work_item_id == &id_42
    ));
    assert!(matches!(
        report.outcomes.get(2),
        Some(ExecutedItemOutcome::Reconciled {
            work_item_id,
            command: WorkItemCommand::StartSession,
            external_effect_attempted: true,
            ..
        }) if work_item_id == &id_43
    ));
    assert_eq!(port.launch_calls.borrow().len(), 2);

    let update_cfg = SelfUpdateRunConfig {
        checkout: Some(dir.path().to_path_buf()),
        current_exe: None,
        config_dir: None,
        git_timeout: Duration::from_secs(5),
        build_timeout: Duration::from_secs(30),
    };
    let policy = trusted_policy(REPO)?;
    let github = StaticAdapter::ok(github_issues_adapter(REPO, &[44], t1.clone())?);
    let herdr = StaticHerdr::ok()?;
    let inspector = MapCheckoutInspector::absent();
    let updater = NoOpSelfUpdater {
        root: dir.path().to_path_buf(),
    };
    let pass_outcome = run_github_lifecycle_pass(
        &store,
        &t1,
        &herdr,
        &github,
        &inspector,
        &port,
        &policy,
        &config,
        Some((&update_cfg, Some(&updater))),
    )?;
    assert_eq!(
        pass_outcome.self_update.map(|r| r.status),
        Some(SelfUpdateStatus::UpToDate)
    );
    Ok(())
}
