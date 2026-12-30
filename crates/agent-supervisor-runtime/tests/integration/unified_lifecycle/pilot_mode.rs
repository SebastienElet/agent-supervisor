use std::time::Duration;

use agent_supervisor_domain::lifecycle::{NoOpReason, WorkItemCommand};
use agent_supervisor_runtime::{
    observations::Observations,
    self_update::{SelfUpdateRunConfig, SelfUpdateStatus},
};

use super::{
    REPO, StaticHerdr, TestResult,
    pilot_fixtures::NoOpSelfUpdater,
    pilot_harness::{PilotHarness, has_command},
    sha, work_item,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises full reference GitHub ticket pilot path across restarts, PR publication, dirty protection, cleanup, and self_update"
)]
fn pilot_runs_one_agent_at_a_time_across_restart_pr_publication_cleanup_and_self_update()
-> TestResult {
    let mut h = PilotHarness::new("pilot-reference-path")?;
    let store = h.store();
    let id42 = work_item(REPO, "42", 1)?;
    let id43 = work_item(REPO, "43", 1)?;

    let gh0 = PilotHarness::issues_adapter(&[42, 43], "2026-12-28T10:00:00Z")?;
    let herdr_empty = StaticHerdr::ok()?;
    let pass1 = h
        .run_pass(&store, "2026-12-28T10:00:00Z", &herdr_empty, &gh0, None)?
        .result?;
    let pilot1 = pass1.github_lifecycle_pilot.as_ref().ok_or("pilot1")?;
    assert_eq!(pilot1.external_effects_attempted, 1);
    assert_eq!(h.port.launch_calls.borrow().len(), 1);
    assert_eq!(
        h.port
            .launch_calls
            .borrow()
            .first()
            .map(|c| &c.work_item_id),
        Some(&id42)
    );
    assert_eq!(
        h.port
            .launch_calls
            .borrow()
            .first()
            .map(|c| c.branch.as_str()),
        Some("issue-42-workflow")
    );
    assert!(h.legacy_dispatcher.batches().is_empty());
    assert!(pass1.created_decisions.is_empty());

    let restarted_store = h.store();
    let gh1 = PilotHarness::issues_adapter(&[42, 43], "2026-12-28T10:01:00Z")?;
    let herdr_working = PilotHarness::single_agent_herdr("term-42", 42, "working", Some(0))?;
    let head = sha('a')?;
    h.set_clean_checkout(id42.clone(), "issue-42-workflow", head.clone())?;
    let pass2 = h
        .run_pass(
            &restarted_store,
            "2026-12-28T10:01:00Z",
            &herdr_working,
            &gh1,
            None,
        )?
        .result?;
    let pilot2 = pass2.github_lifecycle_pilot.as_ref().ok_or("pilot2")?;
    assert_eq!(pilot2.external_effects_attempted, 0);
    assert_eq!(h.port.launch_calls.borrow().len(), 1);
    assert!(has_command(
        pilot2,
        42,
        &WorkItemCommand::NoOp {
            reason: NoOpReason::SessionActive,
        }
    ));
    assert!(has_command(
        pilot2,
        43,
        &WorkItemCommand::NoOp {
            reason: NoOpReason::CapacityExhausted,
        }
    ));

    let gh2 = PilotHarness::open_pr_adapter(&head, "2026-12-28T10:02:00Z")?;
    let herdr_idle = PilotHarness::single_agent_herdr("term-42", 42, "idle", Some(1))?;
    h.set_dirty_checkout(id42.clone(), "issue-42-workflow")?;
    let pass3 = h
        .run_pass(
            &restarted_store,
            "2026-12-28T10:02:00Z",
            &herdr_idle,
            &gh2,
            None,
        )?
        .result?;
    let pilot3 = pass3.github_lifecycle_pilot.as_ref().ok_or("pilot3")?;
    assert_eq!(pilot3.external_effects_attempted, 0);
    assert_eq!(h.port.launch_calls.borrow().len(), 1);
    assert!(h.port.cleanup_calls.borrow().is_empty());

    let gh3 = PilotHarness::open_pr_adapter(&head, "2026-12-28T10:08:00Z")?;
    let pass4 = h
        .run_pass(
            &restarted_store,
            "2026-12-28T10:08:00Z",
            &herdr_idle,
            &gh3,
            None,
        )?
        .result?;
    let pilot4 = pass4.github_lifecycle_pilot.as_ref().ok_or("pilot4")?;
    assert!(pilot4.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && matches!(
                o.command,
                Some(WorkItemCommand::ConfirmSessionCompletion {
                    completion_seq: 1,
                    ..
                })
            )
    }));
    assert!(h.port.cleanup_calls.borrow().is_empty());

    let gh4 = PilotHarness::open_pr_adapter(&head, "2026-12-28T10:09:00Z")?;
    let pass5 = h
        .run_pass(
            &restarted_store,
            "2026-12-28T10:09:00Z",
            &herdr_idle,
            &gh4,
            None,
        )?
        .result?;
    let pilot5 = pass5.github_lifecycle_pilot.as_ref().ok_or("pilot5")?;
    assert!(has_command(
        pilot5,
        42,
        &WorkItemCommand::NoOp {
            reason: NoOpReason::UnpublishedWorkPresent,
        }
    ));
    assert!(h.port.cleanup_calls.borrow().is_empty());
    assert_eq!(h.port.launch_calls.borrow().len(), 2);
    assert_eq!(
        h.port.launch_calls.borrow().get(1).map(|c| &c.work_item_id),
        Some(&id43)
    );

    h.set_clean_checkout(id42, "issue-42-workflow", head.clone())?;
    let gh5 = PilotHarness::open_pr_adapter(&head, "2026-12-28T10:10:00Z")?;
    let herdr_both = PilotHarness::multi_agent_herdr(&[
        ("term-42", 42, "idle", Some(1)),
        ("term-43", 43, "working", Some(0)),
    ])?;
    let pass6 = h
        .run_pass(
            &restarted_store,
            "2026-12-28T10:10:00Z",
            &herdr_both,
            &gh5,
            None,
        )?
        .result?;
    let pilot6 = pass6.github_lifecycle_pilot.as_ref().ok_or("pilot6")?;
    assert!(pilot6.outcomes.iter().any(|o| {
        o.work_key == format!("{REPO}#42")
            && matches!(o.command, Some(WorkItemCommand::CleanupWorkspace { .. }))
            && o.external_effect_attempted
    }));
    assert_eq!(h.port.cleanup_calls.borrow().len(), 1);

    let after_cleanup_store = h.store();
    let gh6 = PilotHarness::open_pr_adapter(&head, "2026-12-28T10:11:00Z")?;
    let herdr_43_only = PilotHarness::single_agent_herdr("term-43", 43, "working", Some(0))?;
    let update_cfg = SelfUpdateRunConfig {
        checkout: Some(h.dir.path().to_path_buf()),
        current_exe: None,
        config_dir: None,
        git_timeout: Duration::from_secs(5),
        build_timeout: Duration::from_secs(30),
    };
    let updater = NoOpSelfUpdater {
        root: h.dir.path().to_path_buf(),
    };
    let pass7_outcome = h.run_pass(
        &after_cleanup_store,
        "2026-12-28T10:11:00Z",
        &herdr_43_only,
        &gh6,
        Some((&update_cfg, &updater)),
    )?;
    assert_eq!(
        pass7_outcome.self_update.as_ref().map(|r| r.status),
        Some(SelfUpdateStatus::UpToDate)
    );
    let pass7 = pass7_outcome.result?;
    let pilot7 = pass7.github_lifecycle_pilot.as_ref().ok_or("pilot7")?;
    assert!(has_command(
        pilot7,
        42,
        &WorkItemCommand::NoOp {
            reason: NoOpReason::PullRequestAlreadyPublished,
        }
    ));
    assert_eq!(h.port.launch_calls.borrow().len(), 2);
    assert_eq!(h.port.cleanup_calls.borrow().len(), 1);
    assert!(h.legacy_dispatcher.batches().is_empty());

    let obs = Observations::load(after_cleanup_store.paths())?;
    let history = obs
        .github_lifecycle
        .and_then(|h| h.pilot)
        .ok_or("pilot history")?;
    assert_eq!(history.total_passes, 7);
    assert_eq!(history.total_external_effects, 3);
    Ok(())
}
